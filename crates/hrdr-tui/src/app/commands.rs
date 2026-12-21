//! Slash-command dispatch and the individual command handlers.

use super::selector::{SelectorKey, selector_key};
use super::*;
use crate::theme::Theme;
use hrdr_app::{CommandHost, resolve_alias};

impl super::App {
    /// Dispatch a known slash command. Returns `true` if it was a recognized
    /// command (and thus shouldn't be sent to the model); unknown `/…` input
    /// returns `false` so it goes to the model (e.g. a literal path).
    pub(super) fn handle_slash(&mut self, input: &str) -> bool {
        self.handle_slash_origin(input, false).unwrap_or(true)
    }

    /// Dispatch a slash command from the authenticated hub. Returns an error for
    /// commands that would mutate the local composer or fail to launch/queue.
    pub(super) fn handle_hub_slash(&mut self, input: &str) -> Result<bool, String> {
        self.handle_slash_origin(input, true)
    }

    fn handle_slash_origin(&mut self, input: &str, from_hub: bool) -> Result<bool, String> {
        let Some(rest) = input.strip_prefix('/') else {
            return Ok(false);
        };
        let mut parts = rest.splitn(2, char::is_whitespace);
        // Canonical, case-folded name; the argument keeps its own case.
        let cmd = resolve_alias(parts.next().unwrap_or(""));
        let arg = parts.next().unwrap_or("").trim();
        if from_hub && cmd == "paste" {
            return Err(
                "`/paste` is not available from the remote hub: it edits the local composer"
                    .to_string(),
            );
        }
        // Commands with a richer TUI rendering or that touch terminal-only state
        // are handled here; everything else falls through to the shared
        // `hrdr_app` dispatcher (so every frontend runs one implementation).
        match cmd.as_str() {
            "reload" => self.reload_cmd(),
            "find" | "search" => self.find_cmd(arg),
            "next" => self.find_cycle(true),
            "prev" | "previous" => self.find_cycle(false),
            // The shared dispatcher knows nothing about the registry, and an
            // unknown name there returns `false` — which would turn the input into
            // a model turn. The background list is a frontend view of state the
            // frontend holds, so it is handled here.
            "background" => self.background_cmd_origin(arg, from_hub)?,
            // The diagnostics ring lives in `hrdr-app`, but the page it opens is
            // the TUI's notice popup, so the command is handled here like
            // `/background`.
            "errors" => self.errors_cmd(),
            "usage" => self.usage_cmd(),
            "mode" => self.mode_cmd_origin(arg, from_hub)?,
            "acp" => self.acp_cmd_origin(arg, from_hub)?,
            "remote-control" => self.remote_control_cmd_origin(arg, from_hub)?,
            // help, clear, model, tools, diff, rename, thinking,
            // sessions, resume, export → shared dispatcher (TuiHost overrides
            // route /diff to the colored EntryKind::Diff rendering).
            _ => {
                let mut host = TuiHost {
                    app: self,
                    from_hub,
                    hub_error: None,
                };
                let handled = hrdr_app::dispatch(&mut host, input);
                let error = host.hub_error.take();
                drop(host);
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(handled);
            }
        }
        Ok(true)
    }

    /// `/background`: bare opens the interactive list of detached commands across
    /// the session (main + sub-agents); an id opens that command's live detail
    /// popup (the same view a panel row click or `Enter` in the list opens). An
    /// id matching nothing — or a bare call with an empty session — says so in a
    /// toast rather than opening an empty popup.
    pub(super) fn background_cmd(&mut self, arg: &str) {
        let _ = self.background_cmd_origin(arg, false);
    }

    fn background_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        let sources = self.background_task_sources();
        if arg.is_empty() {
            let entries = hrdr_app::command_tasks_across(&sources);
            if entries.is_empty() {
                // `background_list_text_entries` owns the empty-list line, so
                // the toast and the popup cannot drift.
                self.toasts
                    .info(hrdr_app::background_list_text_entries(&entries));
            } else {
                let items = entries
                    .iter()
                    .map(|e| (e.task.id, e.owner.clone()))
                    .collect();
                self.popup = Some(NoticePopup::background_list(
                    hrdr_app::background_list_text_entries(&entries),
                    items,
                ));
            }
            return Ok(());
        }
        let trimmed = arg.trim();
        let (owner_filter, id_part) = match trimmed.rsplit_once('/') {
            Some((owner, id)) if !owner.trim().is_empty() => (Some(Some(owner.trim())), id.trim()),
            _ => (None, trimmed),
        };
        let id = id_part.trim_start_matches('#').parse::<u64>();
        match id
            .ok()
            .and_then(|id| hrdr_app::background_command_across(&sources, id, owner_filter))
        {
            Some(entry) => {
                let text = hrdr_app::background_detail_text_with_owner(
                    &entry.task,
                    entry.owner.as_deref(),
                );
                self.popup = Some(NoticePopup::background_detail(
                    text,
                    entry.task.id,
                    entry.owner,
                    false,
                ));
                Ok(())
            }
            None => {
                let message = format!("no background command '{arg}'");
                if from_hub {
                    return Err(message);
                }
                self.toasts.info(message);
                Ok(())
            }
        }
    }

    /// `/errors` (alias `/log`): the process's recent warnings and errors in the
    /// same notice page as the other data commands. Opening it acknowledges them,
    /// so the unseen-warning toast does not repeat — but only the records it
    /// lists: a record that arrives between the snapshot and here stays unseen
    /// for the next toast instead of being swallowed unshown.
    pub(super) fn errors_cmd(&mut self) {
        let records = hrdr_app::error_log::global().snapshot();
        self.errors_seen = records.last().map_or(self.errors_seen, |record| record.id);
        self.popup = Some(NoticePopup::new(hrdr_app::error_log::records_text(
            &records,
            hrdr_app::error_log::opened_log(),
        )));
    }

    /// `/usage` (alias `/cost`): open the unified usage page immediately with
    /// the current session summary and any cached provider snapshots, then kick
    /// off a non-blocking background refresh across all connected providers.
    pub(super) fn usage_cmd(&mut self) {
        self.provider_usage_loading = true;
        let text = self.render_usage_page();
        self.popup = Some(NoticePopup::usage(text));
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
            let text = self.render_usage_page();
            if let Some(popup) = &mut self.popup {
                popup.text = text;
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
    pub(super) fn apply_refusal_quotas(&mut self) {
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

    /// A refused call just reported its limits (`AgentEvent::Quota`): put them
    /// on the cached cards, and redraw an open `/usage` page so it shows the
    /// refusal as it arrives rather than at the next refresh.
    pub(super) fn on_refusal_quota(&mut self) {
        self.apply_refusal_quotas();
        if self
            .popup
            .as_ref()
            .is_some_and(|p| p.kind == PopupKind::Usage)
        {
            let text = self.render_usage_page();
            if let Some(popup) = &mut self.popup {
                popup.text = text;
            }
        }
    }

    /// Every idle pane's live ACP session, by canonical provider name (the
    /// first pane on a provider keeps it): the source `/usage` asks for a fresh
    /// quota snapshot and falls back to the tier from.
    fn collect_live_acp_quota(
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

    /// `pane`'s live ACP session, read from its agent when idle: a running
    /// turn holds the lock, and its quota shows once the turn ends.
    fn live_acp_quota(&self, pane: &hrdr_app::Pane) -> Option<hrdr_agent::acp::AcpQuota> {
        let agent = self.agent_for(pane.id)?;
        let guard = agent.try_lock().ok()?;
        guard.acp_quota()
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
    /// pools from [`Self::focused_quota_billing`] (the idle agent's live ACP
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
    /// heading read by `popup_title_and_body`).
    pub(crate) fn render_usage_page(&self) -> String {
        let ascii = self.glyphs.is_ascii();
        let now = now_unix_secs();
        let mut lines = vec!["Usage".to_string()];

        // ── Current session summary ──────────────────────────────────────────
        lines.push("Session".to_string());
        // The session's spend is every agent's, whichever pane is focused: the
        // main entry carries the live total (`AgentRegistry::record`). The rows
        // below each show one agent's own.
        let session_usage = &self.panes.main().state().usage;
        if session_usage.cost_usd > 0.0 {
            lines.push(format!(
                "  cost (every agent): est. {}",
                hrdr_app::fmt_cost_maybe_partial(
                    session_usage.cost_usd,
                    session_usage.cost_partial
                )
            ));
        }
        // The main agent's own figures head the page whichever pane is focused,
        // and every sub-agent has a row below: each agent appears exactly once.
        let main = self.panes.main();
        lines.push(format!("  main: {}://{}", main.provider(), main.model()));
        lines.push(format!("  {}", format_tokens_line(session_usage)));
        lines.push(format!("  {}", format_context_line(session_usage)));

        let subs = self.panes.subs();
        if !subs.is_empty() {
            lines.push(format!("  sub-agents ({}):", subs.len()));
            for sub in subs {
                let u = &sub.state().usage;
                let mut row = format!(
                    "    {} ({}://{}) · ↑{} ↓{}",
                    sub.title(),
                    sub.provider(),
                    sub.model(),
                    hrdr_app::fmt_count(u.tokens_in),
                    hrdr_app::fmt_count(u.tokens_out),
                );
                if let Some(w) = u.context_window.filter(|&w| w > 0) {
                    let pct = ((u.ctx_used() as f64 / w as f64) * 100.0).clamp(0.0, 100.0);
                    row.push_str(&format!(
                        " · ctx {}/{} ({:.0}%)",
                        hrdr_app::fmt_count(u.ctx_used()),
                        hrdr_app::fmt_count(w as usize),
                        pct
                    ));
                }
                if let Some(cost) = fmt_own_cost(u) {
                    row.push_str(&format!(" · {cost}"));
                }
                lines.push(row);
            }
        }

        // ── Connected providers ──────────────────────────────────────────────
        lines.push(String::new());
        if self.provider_usage_loading {
            lines.push("Connected providers  (refreshing provider usage…)".to_string());
        } else {
            lines.push("Connected providers".to_string());
        }

        if self.provider_usage.is_empty() {
            if !self.provider_usage_loading {
                lines.push("  (no connected providers reported)".to_string());
            }
        } else {
            for snap in &self.provider_usage {
                let auth_label = match snap.auth_kind {
                    hrdr_app::ProviderAuthKind::OAuth => "oauth",
                    hrdr_app::ProviderAuthKind::ApiKey => "api-key",
                    hrdr_app::ProviderAuthKind::Acp => "acp",
                    hrdr_app::ProviderAuthKind::Local => "local",
                };
                let tier_badge = match &snap.billing {
                    hrdr_app::ProviderBilling::Subscription { tier, .. }
                    | hrdr_app::ProviderBilling::Acp { tier, .. } => {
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
                if let Some(hrdr_app::UsageRoute::Unread { url, note }) = &snap.usage_route {
                    lines.push(format!("    usage route (not read yet): {url}"));
                    if let Some(note) = note {
                        lines.push(format!("      {note}"));
                    }
                }
                if let Some(url) = snap.console_url.as_deref() {
                    lines.push(format!("    console: {url}"));
                }

                match &snap.billing {
                    hrdr_app::ProviderBilling::Subscription { pools, .. } => {
                        if pools.is_empty() && snap.error.is_none() && snap.fetched_at.is_some() {
                            lines.push("    no quota pools reported".to_string());
                        }
                        push_quota_pools(&mut lines, pools, ascii, now);
                        if has_period_activity(&snap.weekly) || has_period_activity(&snap.monthly) {
                            lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                            lines.push(format!(
                                "    {}",
                                format_period_totals("30d", &snap.monthly)
                            ));
                        }
                    }
                    hrdr_app::ProviderBilling::Prepaid { balances } => {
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
                    hrdr_app::ProviderBilling::Acp {
                        pools,
                        billing,
                        session_cost,
                        ..
                    } => {
                        lines.extend(format_acp_cost_lines(*billing, session_cost));
                        if pools.is_empty()
                            && snap.error.is_none()
                            && snap.source == hrdr_app::UsageSource::Acp
                        {
                            lines.push("    no quota pools reported".to_string());
                        }
                        push_quota_pools(&mut lines, pools, ascii, now);
                        lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                        lines.push(format!(
                            "    {}",
                            format_period_totals("30d", &snap.monthly)
                        ));
                    }
                    hrdr_app::ProviderBilling::Metered => {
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

        lines.join("\n")
    }

    /// `/mode [mode_id]`: list available ACP modes (marking the active one) or
    /// switch the active ACP session mode via `session/set_mode`.
    pub(super) fn mode_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        if !self.panes.active().is_main() {
            let message = "switch to the main pane to use /mode".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if self.running() {
            let message =
                "wait for the current turn to finish before switching ACP mode".to_string();
            if from_hub {
                return Err(message);
            }
            self.toasts.warn(message);
            return Ok(());
        }
        let Ok(agent_guard) = self.agent.try_lock() else {
            let message = "agent is busy — try again in a moment".to_string();
            if from_hub {
                return Err(message);
            }
            self.toasts.warn(message);
            return Ok(());
        };
        if !agent_guard.is_acp() {
            drop(agent_guard);
            let message = "`/mode` is only available when using an ACP provider".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if arg.is_empty() {
            let modes = agent_guard.acp_modes();
            drop(agent_guard);
            match modes {
                None => {
                    self.system(
                        "no ACP modes advertised yet (send a message first to start the ACP session)"
                            .to_string(),
                    );
                }
                Some(state) if state.available_modes.is_empty() => {
                    if let Some(cur) = state.current_mode_id {
                        self.system(format!("ACP mode: {cur} (no other modes advertised)"));
                    } else {
                        self.system("no ACP modes advertised by this provider".to_string());
                    }
                }
                Some(state) => {
                    let mut lines = vec!["ACP modes (switch with /mode <id>):".to_string()];
                    for mode in &state.available_modes {
                        let active = state.current_mode_id.as_deref() == Some(mode.id.as_str());
                        let marker = if active { "*" } else { " " };
                        let mut line = format!("{marker} {}", mode.id);
                        if !mode.name.is_empty() && mode.name != mode.id {
                            line.push_str(&format!(" — {}", mode.name));
                        }
                        if let Some(desc) =
                            mode.description.as_deref().filter(|d| !d.trim().is_empty())
                        {
                            line.push_str(&format!(": {}", desc.trim()));
                        }
                        lines.push(line);
                    }
                    self.system(lines.join("\n"));
                }
            }
            return Ok(());
        }
        // Validate against the advertised modes before spawning the switch so
        // invalid modes fail the command result (and the hub ack) immediately.
        let mode_id = arg.trim();
        let validation = match agent_guard.acp_modes() {
            None => Err(
                "no active ACP session yet (send a message first to start the session)".to_string(),
            ),
            Some(state) => {
                if !state.available_modes.is_empty()
                    && !state.available_modes.iter().any(|mode| mode.id == mode_id)
                {
                    let available: Vec<&str> = state
                        .available_modes
                        .iter()
                        .map(|mode| mode.id.as_str())
                        .collect();
                    Err(format!(
                        "unknown ACP mode `{mode_id}` (available: {})",
                        available.join(", ")
                    ))
                } else {
                    Ok(())
                }
            }
        };
        if let Err(error) = validation {
            drop(agent_guard);
            if from_hub {
                return Err(error);
            }
            self.system(format!("failed to set ACP mode `{mode_id}`: {error}"));
            return Ok(());
        }
        drop(agent_guard);
        let mode_id = mode_id.to_string();
        let agent = std::sync::Arc::clone(&self.agent);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = agent.lock().await.set_acp_mode(&mode_id).await;
            let msg = match result {
                Ok(()) => format!("ACP mode set to `{mode_id}`"),
                Err(err) => format!("failed to set ACP mode `{mode_id}`: {err}"),
            };
            let _ = tx.send(TurnMsg::System(msg)).await;
        });
        Ok(())
    }

    /// `/acp <command...>`: explicitly forward an ACP-native slash command as a
    /// turn prompt (or list advertised ACP commands when invoked bare).
    fn acp_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        if !self.panes.active().is_main() {
            let message = "switch to the main pane to use /acp".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        let (is_acp, available) = match self.agent.try_lock() {
            Ok(agent) => (agent.is_acp(), agent.acp_available_commands()),
            Err(_) => {
                // While a turn is running the agent lock is held; allow queuing
                // an explicit `/acp <cmd>` only when non-empty.
                if arg.is_empty() {
                    let message = "agent is busy — try again in a moment".to_string();
                    if from_hub {
                        return Err(message);
                    }
                    self.toasts.warn(message);
                    return Ok(());
                }
                (true, Vec::new())
            }
        };
        if !is_acp {
            let message = "`/acp` is only available when using an ACP provider".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if arg.is_empty() {
            if available.is_empty() {
                self.system(
                    "usage: /acp <command>  (forwards a slash command to the active ACP provider)"
                        .to_string(),
                );
            } else {
                let mut lines =
                    vec!["ACP commands (forward with /acp <cmd> or /<cmd>):".to_string()];
                for cmd in &available {
                    let name = cmd.name.trim_start_matches('/');
                    if cmd.description.trim().is_empty() {
                        lines.push(format!("  /{name}"));
                    } else {
                        lines.push(format!("  /{name} — {}", cmd.description.trim()));
                    }
                }
                self.system(lines.join("\n"));
            }
            return Ok(());
        }
        let forwarded = if arg.starts_with('/') {
            arg.to_string()
        } else {
            format!("/{arg}")
        };
        if self.running() || self.compacting() {
            if from_hub {
                let (steer, inlined) = self.prepare_main_steer(&forwarded, false);
                self.queue_main_ex(steer, &inlined, false)
            } else {
                let (steer, inlined) = self.steer_for_main(forwarded);
                let _ = self.queue_main(steer, &inlined);
                Ok(())
            }
        } else if from_hub {
            self.spawn_turn_ex(forwarded, false)
        } else {
            self.spawn_turn(forwarded);
            Ok(())
        }
    }

    /// Whether `first_token` (e.g. `"/plan"`) matches a slash command advertised
    /// by the active ACP session via `available_commands_update`.
    pub(super) fn is_acp_available_command(&self, first_token: &str) -> bool {
        let needle = first_token.trim_start_matches('/');
        if needle.is_empty() {
            return false;
        }
        let Ok(agent) = self.agent.try_lock() else {
            return false;
        };
        if !agent.is_acp() {
            return false;
        }
        agent.acp_available_commands().iter().any(|cmd| {
            cmd.name
                .trim_start_matches('/')
                .eq_ignore_ascii_case(needle)
        })
    }

    /// Open background command `(id, owner)`'s live detail view, recording
    /// whether `Esc` should return to the `/background` list. The entry may
    /// have finished, delivered and been pruned since the frame that drew the
    /// row; that says so instead of opening an empty popup.
    pub(super) fn open_background_detail_for(
        &mut self,
        id: u64,
        owner: Option<String>,
        from_list: bool,
    ) {
        let sources = self.background_task_sources();
        match hrdr_app::background_command_across(&sources, id, Some(owner.as_deref())) {
            Some(entry) => {
                let text = hrdr_app::background_detail_text_with_owner(
                    &entry.task,
                    entry.owner.as_deref(),
                );
                self.popup = Some(NoticePopup::background_detail(
                    text,
                    entry.task.id,
                    entry.owner,
                    from_list,
                ));
            }
            None => {
                self.toasts
                    .info(format!("background command #{id} is gone"));
            }
        }
    }
    /// Full reset — as if a fresh session just opened. `Agent::clear` drops
    /// history and re-reads `AGENTS.md`; this resets the view + interaction
    /// state. The shared `/clear` command emits the confirmation line.
    pub(super) fn clear_all(&mut self) {
        self.clear_all_with(true);
    }

    pub(super) fn clear_all_with(&mut self, restore_queued: bool) {
        self.cancel_pending_auto_resume();
        self.transcript_backfill_generation = self.transcript_backfill_generation.wrapping_add(1);
        // A `/clear` replaces the conversation, so a peer message accepted for
        // it has nowhere to go — and its sender was told `Accepted`. Count the
        // exact peer envelopes drained here and report them after the
        // transcript reset, which wipes the cancel path's own notice.
        //
        // A running turn holds the agent mutex for its whole duration, so a
        // try_lock clear would silently no-op — and the turn's autosave would
        // then write the old history into a brand-new session. Cancel the turn
        // first, then clear through an awaited lock (the abort releases it at
        // the task's next yield).
        let mut discarded_peers = if restore_queued {
            if self.running() || self.turn_handle.is_some() {
                self.cancel_turn()
            } else {
                0
            }
        } else if self.running() || self.turn_handle.is_some() {
            self.cancel_model_turn(false).peer_count
        } else {
            0
        };
        // `Agent::clear` re-reads `AGENTS.md` from disk: a *new* conversation starts
        // from what the project says now. (A *running* one is not re-seeded by a
        // turn's own bookkeeping — the agent that edited the file already has the
        // change in its context; compaction, which can fire before any request, and
        // a `/cwd` switch are what re-seed it.) Say so when it actually changed.
        // The cell reset a `/clear` performs must not undo a name the user (or
        // an adopted session) sets before a deferred reset lands: capture the
        // generation and reset only if it is unchanged.
        let generation = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        let reloaded = if let Ok(mut a) = self.agent.try_lock() {
            a.clear();
            // Reset the rename tool's cell here without the generation guard:
            // this branch runs on the UI thread with no await between capturing
            // the generation and this reset, so nothing can pin the name in
            // between. The spawned branch below is where the guard matters.
            let mut cell = self
                .session_name
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cell.named_by_user = false;
            cell.pending = None;
            a.project_docs_changed()
        } else {
            // The just-aborted turn still holds the lock until its task drops;
            // clear through an awaited lock.
            let agent = self.agent.clone();
            let tx = self.tx.clone();
            let session_name = self.session_name.clone();
            tokio::spawn(async move {
                let mut a = agent.lock().await;
                a.clear();
                {
                    let mut cell = session_name
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cell.generation == generation {
                        cell.named_by_user = false;
                        cell.pending = None;
                    }
                }
                if a.project_docs_changed() {
                    let _ = tx
                        .send(TurnMsg::System(
                            hrdr_app::PROJECT_DOCS_RELOADED_MSG.to_string(),
                        ))
                        .await;
                }
            });
            false
        };
        self.clear_transcript();
        // `/clear` starts a new session, so it opens with the banner again.
        self.push_entry(Entry::header());
        if reloaded {
            self.push_entry(Entry::notice(hrdr_app::PROJECT_DOCS_RELOADED_MSG));
        }
        discarded_peers += self
            .registry
            .drain_pending(hrdr_agent::MAIN_KEY)
            .into_iter()
            .filter(|envelope| envelope.from.is_peer())
            .count();
        // The same mailbox the registry's entry drains, emptied here too so a
        // `/clear` before that entry exists still leaves nothing queued.
        while let Some(envelope) = self.mailbox.try_recv() {
            if envelope.from.is_peer() {
                discarded_peers += 1;
            }
        }
        if discarded_peers > 0 {
            self.system(format!(
                "Discarded {discarded_peers} queued peer message(s) whose senders were told they were accepted"
            ));
        }
        if let Ok(mut todos) = self.todos.lock() {
            todos.clear();
        }
        self.todo_turn = 0;
        self.todo_completed_at.clear();
        self.scroll_offset = 0;
        self.max_scroll = 0;
        // Reset the counters, but keep the probed context window: it describes
        // the model/endpoint, not the conversation.
        let window = self.state().usage.context_window;
        self.state_mut().usage = hrdr_app::SessionUsage {
            context_window: window,
            ..Default::default()
        };
        // The registry is what the main pane is rebuilt from, so the reset has to
        // land there too (`Agent::clear` zeroes the agent's own cost counter).
        self.publish_main_agent();
        self.state_mut().id = None; // detach; next message starts a new session
        // A fresh session mints a fresh sub-agent dir, whose runs number from
        // `000-` again. The pointers of the session we just left (and the
        // registry's copies of them) must not survive into it, or an old run's
        // stem would be read as the new session's own.
        self.registry.clear_subagent_runs();
        self.state_mut().subagent_runs.clear();
        // The rows those pointers restored are the same session's history: a new
        // session must not show them beside its own runs.
        self.registry.clear_restored();
        // Release the current session's open-lock: we no longer own it. The next
        // message mints a fresh session and takes a new open-lock with it.
        self.active_lock = None;
        // Drop any pending first-save reservation with the session it belonged
        // to: its write is discarded (`promote_pending_save`'s id guard drops
        // the pending snapshot), so the `.id.lock` must go too or it lingers
        // until it ages out as stale.
        self.pending_reservation = None;
        // Drop any armed fork offer — it referred to the session we're leaving.
        self.pending_fork = None;
        // Detach the sub-agent transcript dir with it — otherwise a `task`
        // spawned early in the next session (before its first autosave assigns
        // an id) would resolve this now-abandoned session's dir and misfile its
        // transcript there. Cleared to `None` = not persisted until the new id
        // lands, matching the documented pre-first-save behavior.
        if let Ok(mut cell) = self.subagent_dir.lock() {
            *cell = None;
        }
        // Detach the main agent's transcript writer for the same reason: the next
        // session mints a fresh id and `refresh_subagent_dir` opens its own jsonl.
        // Without this the new conversation would append onto the one we just left.
        self.registry.detach_transcript(hrdr_agent::MAIN_KEY);
        self.state_mut().name.clear();
        // A fresh session's name is auto-derived again: the user's pin belonged
        // to the session we just left, and the `rename_session` tool must be
        // able to rename the new one.
        self.state_mut().named_by_user = false;
        self.find = hrdr_app::FindState::default();
        self.pending_goto = None;
        self.login_modal = None;
        self.command_selector = None;
        self.verbose = false;
        self.sync_hub_registration();
        self.run_deferred_startup_work();
    }
    /// Route one key to the open notice popup (a slash command's data output):
    /// Esc or Ctrl+C dismisses it, Up/Down and PgUp/PgDn scroll when the text
    /// overflows, never past the last page. For `BackgroundList`, Up/Down/j/k
    /// move selection and Enter opens the selected command's live detail view.
    /// Caller checks `self.popup.is_some()` first.
    pub(super) fn popup_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.code == KeyCode::F(3) && !ctrl && !alt {
            if matches!(
                self.popup.as_ref().map(|p| &p.kind),
                Some(PopupKind::BackgroundList { .. })
            ) {
                self.popup = None;
            } else {
                self.background_cmd("");
            }
            return;
        }

        if let Some(PopupKind::BackgroundList { .. }) = self.popup.as_ref().map(|p| &p.kind) {
            match key.code {
                KeyCode::Esc => self.popup = None,
                KeyCode::Char('c') if ctrl => self.popup = None,
                KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, .. } = &mut p.kind
                    {
                        *selected = selected.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, items } = &mut p.kind
                        && !items.is_empty()
                    {
                        *selected = (*selected + 1).min(items.len() - 1);
                    }
                }
                KeyCode::PageUp => {
                    if let Some(p) = &mut self.popup {
                        let step = p.page.max(1) as usize;
                        if let PopupKind::BackgroundList { selected, .. } = &mut p.kind {
                            *selected = selected.saturating_sub(step);
                        }
                    }
                }
                KeyCode::PageDown => {
                    if let Some(p) = &mut self.popup {
                        let step = p.page.max(1) as usize;
                        if let PopupKind::BackgroundList { selected, items } = &mut p.kind
                            && !items.is_empty()
                        {
                            *selected = (*selected + step).min(items.len() - 1);
                        }
                    }
                }
                KeyCode::Home => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, .. } = &mut p.kind
                    {
                        *selected = 0;
                    }
                }
                KeyCode::End => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, items } = &mut p.kind
                        && !items.is_empty()
                    {
                        *selected = items.len() - 1;
                    }
                }
                KeyCode::Enter if !ctrl && !alt => {
                    let target = self.popup.as_ref().and_then(|p| {
                        if let PopupKind::BackgroundList { selected, items } = &p.kind {
                            items.get(*selected).cloned()
                        } else {
                            None
                        }
                    });
                    if let Some((id, owner)) = target {
                        self.open_background_detail_for(id, owner, true);
                    }
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                let return_to_list = matches!(
                    self.popup.as_ref().map(|p| &p.kind),
                    Some(PopupKind::BackgroundDetail {
                        from_list: true,
                        ..
                    })
                );
                self.popup = None;
                if return_to_list {
                    let sources = self.background_task_sources();
                    let entries = hrdr_app::command_tasks_across(&sources);
                    if !entries.is_empty() {
                        let items = entries
                            .iter()
                            .map(|e| (e.task.id, e.owner.clone()))
                            .collect();
                        self.popup = Some(NoticePopup::background_list(
                            hrdr_app::background_list_text_entries(&entries),
                            items,
                        ));
                    }
                }
            }
            KeyCode::Char('c') if ctrl => self.popup = None,
            KeyCode::Char('r')
                if !ctrl
                    && !alt
                    && self
                        .popup
                        .as_ref()
                        .is_some_and(|p| p.kind == PopupKind::Usage) =>
            {
                self.refresh_provider_usage();
            }
            KeyCode::Up => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_add(1).min(p.max_scroll);
                }
            }
            KeyCode::PageUp => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_sub(p.page.max(1));
                }
            }
            KeyCode::PageDown => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_add(p.page.max(1)).min(p.max_scroll);
                }
            }
            _ => {}
        }
    }

    /// Apply a `/verbose` mode (shared dispatch parses the arg), returning the
    /// status line. `verbose` is the sticky all-on flag for tool results;
    /// per-entry expansion lives on the tool groups. Off folds every per-entry
    /// tool expansion back behind its summary (reasoning blocks are controlled
    /// separately by `/thinking`).
    pub(super) fn apply_tool_expansion(&mut self, mode: hrdr_app::ExpandMode) -> String {
        match mode {
            hrdr_app::ExpandMode::All => {
                self.verbose = true;
                hrdr_app::expand_msg::ALL.to_string()
            }
            hrdr_app::ExpandMode::Off => {
                self.verbose = false;
                self.tool_groups.clear();
                hrdr_app::expand_msg::OFF.to_string()
            }
        }
    }
    /// Apply a `/thinking` toggle (shared dispatch parses the arg), returning
    /// the status line. `thinking` is the sticky all-on flag for reasoning
    /// blocks; off folds every individually opened thought (`thinking_open`)
    /// back behind its summary.
    pub(super) fn apply_thinking(&mut self, on: bool) -> String {
        self.thinking = on;
        if on {
            hrdr_app::thinking_msg::ON.to_string()
        } else {
            self.thinking_open.clear();
            hrdr_app::thinking_msg::OFF.to_string()
        }
    }
    /// `/reload` — re-read config (and rediscover commands), applying the runtime bits
    /// that can change live; keeps the current settings if the config is invalid.
    ///
    /// It does **not** re-seed `AGENTS.md` into a running conversation. Project docs
    /// are part of the system prompt this conversation was started with; replacing
    /// them underneath it means the model has been told two different things about
    /// the project in one context. A changed `AGENTS.md` is picked up by the next
    /// conversation (`/new`) or by the next compaction, which rebuilds the prompt
    /// like a fresh session.
    fn reload_cmd(&mut self) {
        self.apply_config_reload(true);
        let cwd = std::path::PathBuf::from(self.current_cwd());
        self.rediscover(&cwd);
    }
    /// `/find <text>` — search the transcript and jump to the next match
    /// (case-insensitive). No arg cycles to the next match of the current query;
    /// `/find clear` (or `off`/`discard`) drops the search + highlight.
    fn find_cmd(&mut self, arg: &str) {
        let mut st = std::mem::take(&mut self.find);
        let act = st.find(arg, |q| {
            hrdr_app::find_hits(self.panes.active_transcript(), q)
        });
        self.find = st;
        self.apply_find_action(act);
    }
    /// Cycle to the next (`forward`) or previous match of the active query,
    /// wrapping around; used by `/next` and `/prev`.
    fn find_cycle(&mut self, forward: bool) {
        let mut st = std::mem::take(&mut self.find);
        let act = st.cycle(forward, |q| {
            hrdr_app::find_hits(self.panes.active_transcript(), q)
        });
        self.find = st;
        self.apply_find_action(act);
    }
    /// Route a resolved find action to the TUI's scroll primitives.
    fn apply_find_action(&mut self, act: hrdr_app::FindAction) {
        match act {
            hrdr_app::FindAction::Info(line) => self.system(line),
            hrdr_app::FindAction::Jump { msg, line } => {
                self.pending_goto = Some(msg);
                self.system(line);
            }
        }
    }
    // These read *the conversation on screen*, like every other command.
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_tokens_line(u: &hrdr_app::SessionUsage) -> String {
    let mut line = format!("tokens: ↑{} input · ↓{} output", u.tokens_in, u.tokens_out);
    if let Some(rate) = u.cache_hit_rate() {
        line.push_str(&format!(
            " · prompt cache: {:.0}% read ({}), {} written",
            rate * 100.0,
            hrdr_app::fmt_count(u.cache_read_tokens),
            hrdr_app::fmt_count(u.cache_write_tokens)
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
fn fmt_own_cost(u: &hrdr_app::SessionUsage) -> Option<String> {
    if u.own_cost_usd > 0.0 {
        let s = hrdr_app::fmt_cost_maybe_partial(u.own_cost_usd, u.own_cost_partial);
        Some(format!("est. {s}"))
    } else if u.own_cost_partial {
        Some("cost unknown".to_string())
    } else {
        None
    }
}

fn format_context_line(u: &hrdr_app::SessionUsage) -> String {
    match u.context_window {
        Some(w) if w > 0 => {
            let pct = ((u.ctx_used() as f64 / w as f64) * 100.0).clamp(0.0, 100.0);
            format!(
                "context: {} / {} ({:.0}%)",
                hrdr_app::fmt_count(u.ctx_used()),
                hrdr_app::fmt_count(w as usize),
                pct
            )
        }
        _ => format!("context: {}", hrdr_app::fmt_count(u.ctx_used())),
    }
}

/// The `/usage` card line saying where a provider's remote figures come from,
/// or that hrdr reads none for it, so no card is a bare ledger.
fn usage_source_line(snap: &hrdr_app::ProviderUsageSnapshot) -> &'static str {
    use hrdr_app::UsageSource;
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
            hrdr_app::ProviderBilling::Acp { session_cost, .. } if session_cost.is_empty() => {
                "remote usage: none; tier and ledger only (the agent reports no quota)"
            }
            hrdr_app::ProviderBilling::Acp { .. } => {
                "remote usage: the agent's reported cost; tier and ledger otherwise (the agent reports no quota)"
            }
            _ => match snap.usage_route {
                Some(hrdr_app::UsageRoute::Unread { .. }) => {
                    "remote usage: not read yet; local ledger only"
                }
                Some(hrdr_app::UsageRoute::NoneDocumented) => {
                    "remote usage: none documented; local ledger only"
                }
                None => "remote usage: none read by hrdr; local ledger only",
            },
        },
    }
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

/// Append every pool and its meters to the `/usage` page: a heading per pool
/// (its state when exhausted or unavailable — an unknown state, like an
/// available one, adds nothing — its description and URL when given), then
/// one row per meter with a bar when a share used is known. A lapsed pool
/// (exhausted, and reset since) is left out.
fn push_quota_pools(lines: &mut Vec<String>, pools: &[hrdr_app::QuotaPool], ascii: bool, now: u64) {
    for pool in pools.iter().filter(|p| !p.lapsed(now)) {
        let mut heading = format!("    {}", pool.display_label());
        match pool.state {
            None | Some(hrdr_app::QuotaPoolState::Available) => {}
            Some(hrdr_app::QuotaPoolState::Exhausted) => heading.push_str(" · exhausted"),
            Some(hrdr_app::QuotaPoolState::Unavailable) => heading.push_str(" · unavailable"),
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

fn format_quota_meter(meter: &hrdr_app::QuotaMeter, ascii: bool, now: u64) -> String {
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
        Some(hrdr_app::QuotaMeterStatus::Warning) => row.push_str(" · warning"),
        Some(hrdr_app::QuotaMeterStatus::Exceeded) => row.push_str(" · exceeded"),
        Some(hrdr_app::QuotaMeterStatus::Ok | hrdr_app::QuotaMeterStatus::Unknown) | None => {}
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
        hrdr_app::fmt_count(value as usize)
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
    billing: Option<hrdr_agent::acp::AcpBilling>,
    session_cost: &std::collections::BTreeMap<String, f64>,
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
        Some(hrdr_agent::acp::AcpBilling::Subscription) => {
            "API-equivalent, not counted as spend".to_string()
        }
        Some(hrdr_agent::acp::AcpBilling::Metered) => {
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

fn format_prepaid_balance(b: &hrdr_app::PrepaidBalance) -> String {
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

fn has_period_activity(p: &hrdr_app::PeriodTotals) -> bool {
    p.requests > 0
        || p.cost_usd > 0.0
        || p.input_tokens > 0
        || p.output_tokens > 0
        || p.cache_read_tokens > 0
        || p.cache_write_tokens > 0
        || p.reasoning_tokens > 0
}

fn format_period_totals(label: &str, p: &hrdr_app::PeriodTotals) -> String {
    let cost = if p.cost_usd.is_finite() && p.cost_usd > 0.0 {
        format!("${:.2}", p.cost_usd)
    } else {
        "$0.00".to_string()
    };
    let mut out = format!(
        "{label}: {cost} · ↑{} ↓{}",
        hrdr_app::fmt_count(p.input_tokens as usize),
        hrdr_app::fmt_count(p.output_tokens as usize),
    );
    if p.cache_read_tokens > 0 {
        out.push_str(&format!(
            " · cache {}",
            hrdr_app::fmt_count(p.cache_read_tokens as usize)
        ));
    }
    if p.requests > 0 {
        let noun = if p.requests == 1 { "req" } else { "reqs" };
        out.push_str(&format!(" ({} {noun})", p.requests));
    }
    out
}

/// Tips appended to the shared `/help` body (TUI-specific). The input
/// discipline's own keys are added ahead of these, from
/// [`hrdr_editor::EditorEngine::keybind_hint`], so vim and plain mode each
/// advertise their own.
const HELP_TIPS: &str = "  @path attaches a file · Up/Down recalls history\n       Ctrl+L redraws · Ctrl+C twice quits · click a tool block to expand it\n       click a sub-agent to jump to its agent call\n       PgUp/PgDn scrolls · Home/End jumps · END follows new output";

/// The TUI's [`hrdr_app::CommandHost`] — a thin adapter over `App` so the shared
/// slash-command dispatcher can drive it. Commands with a richer TUI rendering
/// stay in [`App::handle_slash`] and never reach here.
pub(super) struct TuiHost<'a> {
    pub(super) app: &'a mut super::App,
    /// True while a remote hub command drives the shared slash dispatcher:
    /// composer/attachment-mutating commands are refused instead of touching
    /// the local draft.
    pub(super) from_hub: bool,
    /// Error captured by a hub-originated command for the hub acknowledgement.
    pub(super) hub_error: Option<String>,
}

impl TuiHost<'_> {
    /// Refuse a composer-editing command that came from the remote hub, recording
    /// the error for the command acknowledgement.
    fn refuse_hub_input(&mut self) -> bool {
        if !self.from_hub {
            return false;
        }
        self.hub_error.get_or_insert_with(|| {
            "this command is not available from the remote hub: it edits the local composer"
                .to_string()
        });
        true
    }

    /// Mutate the visible pane's goal list under its own mutex, then autosave
    /// when the main pane's copy changed. Only the main agent's goals are session
    /// state; the save `try_lock`s the agent and is skipped mid-turn, which is
    /// fine because the turn-end autosave persists the already-mutated list.
    fn edit_goals(&mut self, edit: impl FnOnce(&mut Vec<hrdr_agent::Goal>) -> usize) -> usize {
        let goals = self.app.panes.active_pane().goals.clone();
        let mut list = goals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = edit(&mut list);
        drop(list);
        if changed > 0 && self.app.panes.active() == hrdr_app::PaneId::MAIN {
            self.autosave();
        }
        changed
    }

    /// Open the unfiltered `/model` picker for `choices`, queueing a background
    /// provider-list refresh first — even when the sync list is empty, which is
    /// exactly the cold-cache case the refresh is meant to fill. `chatgpt_ready`
    /// and `acp_ready` let the picker open with an empty sync list because those
    /// rows arrive asynchronously.
    fn open_model_selector(
        &mut self,
        choices: Vec<hrdr_agent::ModelChoice>,
        chatgpt_ready: bool,
        acp_ready: bool,
    ) {
        self.app.spawn_provider_models_refresh();
        if choices.is_empty() && !chatgpt_ready && !acp_ready {
            self.error(
                "no models to choose from yet — refreshing provider model lists; configure a \
                 provider (or run a turn so the models.dev catalog is cached), then try /model \
                 again"
                    .to_string(),
            );
            return;
        }
        // A fresh generation for this picker session; a prior load's late result
        // is then rejected.
        self.app.model_gen = self.app.model_gen.wrapping_add(1);
        self.app.model_source = None;
        self.app.model_selector = Some(super::model_selector(choices));
        self.app.spawn_model_catalog_load(false);
        self.app.spawn_acp_model_probe();
    }

    /// The agent behind the pane on screen, refusing with the reason when there is
    /// none — a run **restored** from a saved session is view-only history, and a
    /// live agent can be released while it is being read.
    ///
    /// Every conversation-scoped command a frontend can reach from a focused pane
    /// goes through this: the agent you are looking at is the only one it may act
    /// on, so there is no fallback to substitute.
    fn agent_or_refuse(&mut self) -> Option<std::sync::Arc<tokio::sync::Mutex<hrdr_agent::Agent>>> {
        let agent = self.app.active_agent();
        if agent.is_none() {
            let notice = self.app.no_agent_notice();
            self.error(notice);
        }
        agent
    }
}

impl hrdr_app::CommandHost for TuiHost<'_> {
    fn info(&mut self, line: String) {
        // A command's status line (a setting change, a toggle, a usage hint)
        // is transient session chrome: it goes to the toast stack, not the
        // transcript — the transcript belongs to the conversation.
        self.app.toasts.info(line);
    }
    fn error(&mut self, line: String) {
        if self.from_hub {
            self.hub_error.get_or_insert(line.clone());
        }
        self.app.toasts.info(line);
    }
    fn is_hub_origin(&self) -> bool {
        self.from_hub
    }
    fn popup(&mut self, text: String) {
        // A slash command's data output (`/status`, `/cost`, `/help`, …)
        // renders in an Esc-dismissible popup instead of the transcript.
        self.app.popup = Some(crate::app::NoticePopup::new(text));
    }
    fn line_poster(&self) -> Box<dyn Fn(hrdr_app::LineKind, String) + Send> {
        let tx = self.app.tx.clone();
        Box::new(move |kind, line| {
            let msg = match kind {
                hrdr_app::LineKind::Diff => TurnMsg::Diff(line),
                hrdr_app::LineKind::System => TurnMsg::System(line),
                hrdr_app::LineKind::Popup => TurnMsg::Popup(line),
            };
            // Sync poster callback — can't await; these are one-shot command
            // results into an otherwise-idle channel, so `try_send` is enough.
            let _ = tx.try_send(msg);
        })
    }
    fn identity_poster(
        &self,
    ) -> Box<
        dyn Fn(
                hrdr_agent::ModelRef,
                Option<String>,
                Option<u32>,
                Option<hrdr_agent::CompactionReport>,
            ) + Send,
    > {
        let tx = self.app.tx.clone();
        // Bind the pane *now*, when the command is issued: the switch lands
        // later, and the identity belongs to the agent that was switched, not to
        // whatever the reader happens to be looking at when it arrives.
        let id = self.app.panes.active();
        Box::new(move |reference, base_url, window, report| {
            let _ = tx.try_send(TurnMsg::Identity(id, reference, base_url, window, report));
        })
    }
    fn agent_event_poster(&self) -> Box<dyn Fn(hrdr_agent::AgentEvent) + Send + Sync> {
        let tx = self.app.tx.clone();
        let id = self.app.panes.active();
        Box::new(move |event| {
            let _ = tx.try_send(TurnMsg::SwitchEvent(id, event));
        })
    }
    fn switch_completion_poster(&self) -> Box<dyn Fn(hrdr_app::SwitchCompletion) + Send + Sync> {
        let tx = self.app.tx.clone();
        let id = self.app.panes.active();
        let token = self.app.switch_tokens.fetch_add(1, Ordering::Relaxed) + 1;
        Box::new(move |completion| {
            let msg = TurnMsg::SwitchComplete(id, token, completion);
            // Fast path: the queue usually has room. A full queue must DELAY the
            // completion, never lose it — `SwitchComplete` is the only thing that
            // releases a launch message held behind the picker, so dropping it
            // leaves the user's words waiting behind a switch that already landed.
            let msg = match tx.try_send(msg) {
                Ok(()) => return,
                Err(err) => err.into_inner(),
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let tx = tx.clone();
                handle.spawn(async move {
                    let _ = tx.send(msg).await;
                });
            }
        })
    }
    fn agent(&self) -> Option<std::sync::Arc<tokio::sync::Mutex<hrdr_agent::Agent>>> {
        // Commands act on the agent you are looking at — the same rule as the
        // input box. A sub-agent is an agent: `/compact`, `/tools`, `/prompt`,
        // `/status`, `/doctor` and friends all mean *this conversation*.
        //
        // `None` is a pane with nothing behind it — a run restored from a saved
        // session. The shared dispatcher refuses a conversation-scoped command
        // there, because the session's own agent is a different conversation.
        self.app.active_agent()
    }

    fn no_agent_notice(&self) -> String {
        // A restored (view-only) pane and one whose agent was released are
        // different reasons for the same absence; the app knows which it is.
        self.app.no_agent_notice()
    }

    fn cwd(&self) -> std::path::PathBuf {
        self.app.tools_cwd()
    }
    fn viewing_sub_agent(&self) -> bool {
        self.app.panes.active() != hrdr_app::PaneId::MAIN
    }
    fn unix_style_paths(&self) -> bool {
        self.app.unix_style_paths()
    }
    fn project_instructions(&self) -> hrdr_agent::ProjectInstructions {
        self.app.project_instructions
    }
    // Chrome — model, provider, endpoint, context window — belongs to whichever
    // agent is on screen, and is read back from it. `/model` on a sub-agent's view
    // switches *that* agent's model, and the status bar (which reads the active
    // pane) shows it, because they are the same piece of state.
    fn base_url(&self) -> String {
        self.app.panes.active_pane().state().base_url.clone()
    }
    fn model_ref(&self) -> hrdr_agent::ModelRef {
        self.app.active_model_ref()
    }
    fn set_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
        // Chrome describes the agent on screen. A pane with no agent behind it —
        // a run restored from a saved session — shows the identity its record
        // carries, which nothing here may overwrite.
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.set_active_model_ref(reference);
        self.app.sync_hub_registration();
    }
    fn tool_expansion_on(&self) -> bool {
        self.app.verbose
    }
    fn thinking(&self) -> bool {
        self.app.thinking
    }
    fn clear_conversation(&mut self) {
        if self.from_hub {
            self.app.clear_all_with(false);
        } else {
            self.app.clear_all();
        }
    }
    fn session_id(&self) -> Option<String> {
        self.app.state().id.clone()
    }
    fn set_session_label(&mut self, name: String) {
        {
            let st = self.app.state_mut();
            st.name = name;
            // The user named this session explicitly (`/rename` or `/new <name>`), so
            // retention must never purge it. The auto-name path does not come through
            // here, so it stays `named_by_user == false`.
            st.named_by_user = true;
        }
        let mut cell = self
            .app
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cell.named_by_user = true;
        // A rename the model asked for is moot once the user names the session.
        cell.pending = None;
        // A deferred `/clear` reset that captured the old generation must not
        // undo this pin.
        cell.generation = cell.generation.wrapping_add(1);
        drop(cell);
        self.app.sync_hub_registration();
    }
    fn autosave(&mut self) {
        self.app.autosave();
    }
    fn resume(&mut self, id: String, session: hrdr_app::Session) {
        // `resolve_session` already located + loaded the file (unlocked); take
        // its open-lock now via the same locked path the picker uses. The loaded
        // copy is discarded — `resume_locked_path` re-loads under the lock so we
        // never adopt a session we couldn't own.
        let path = hrdr_app::session_file_path(&session.state.cwd, &id);
        if self.from_hub {
            if let Err(error) = self.app.resume_locked_path_origin(id, &path, true) {
                self.hub_error.get_or_insert(error);
            }
        } else {
            self.app.resume_locked_path(id, &path);
        }
    }
    fn supports_command(&self, _cmd: &str) -> bool {
        true // the TUI implements the full registry
    }
    fn is_busy(&self) -> bool {
        self.app.running() || self.app.compacting()
    }
    fn send_prompt(&mut self, prompt: String, show_as_user: bool) {
        if show_as_user {
            if self.from_hub {
                if let Err(error) = self.app.spawn_turn_ex(prompt, false) {
                    self.hub_error.get_or_insert(error);
                }
            } else {
                self.app.spawn_turn(prompt);
            }
        } else {
            self.app.scroll_offset = 0;
            self.app.launch_hidden(prompt);
        }
    }
    fn send_goal_prompt(&mut self, prompt: String) {
        self.app.scroll_offset = 0;
        self.app.launch_hidden_without_goal_nudge(prompt);
    }
    /// The frontend-local goal commands act on the *visible* pane's list, while
    /// `/goal <text>` launches a turn on the main agent — the asymmetry is
    /// deliberate: reading and clearing are views of what is on screen, while
    /// setting a goal is a conversation with the session's agent.
    ///
    /// Both read and mutate the goal list under its own mutex, and neither blocks
    /// on the agent lock, so they work while a turn runs.
    fn goals(&self) -> Vec<hrdr_agent::Goal> {
        let goals = self.app.panes.active_pane().goals.clone();
        let list = goals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        list.clone()
    }
    fn prune_goals(&mut self) -> usize {
        self.edit_goals(hrdr_app::keep_only_current_goal)
    }
    fn clear_goals(&mut self) -> usize {
        self.edit_goals(hrdr_app::clear_all_goals)
    }
    fn pause_goals(&mut self) -> usize {
        self.edit_goals(|goals| hrdr_app::pause_goals(goals))
    }
    fn resume_goals(&mut self) -> usize {
        self.edit_goals(|goals| hrdr_app::resume_goals(goals))
    }
    fn set_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        self.app.editor.set_content(&text);
    }
    fn prepend_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        let existing = self.app.editor.content();
        self.app.editor.set_content(&format!("{text}{existing}"));
    }
    fn insert_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        self.app.editor.paste(&text);
    }
    fn read_clipboard(&self) -> Option<String> {
        hrdr_app::clipboard_read_text(&self.app.clipboard)
    }
    fn set_tool_expansion(&mut self, mode: hrdr_app::ExpandMode) -> String {
        self.app.apply_tool_expansion(mode)
    }
    fn set_thinking(&mut self, on: bool) -> String {
        self.app.apply_thinking(on)
    }
    fn start_compaction(&mut self, instructions: Option<String>) {
        self.app.spawn_compaction(instructions);
    }
    fn queue_compaction(&mut self, instructions: Option<String>) {
        self.app.queue_compaction(instructions);
    }
    fn persist_setting(&mut self, key: &str, value: hrdr_agent::ConfigValue) {
        // The TUI version also suppresses the config hot-reload it would cause.
        self.app.persist_setting(key, value);
    }
    fn effort(&self) -> Option<String> {
        self.app.panes.active_pane().effort.clone()
    }
    fn session_label(&self) -> Option<String> {
        Some(self.app.state().name.clone()).filter(|n| !n.is_empty())
    }
    // Usage reads the conversation on screen too: `/status` in a sub-agent's
    // view reports what *that* agent has used. Its tokens, cache and context
    // are its own; there is no session-wide token total to show instead, since
    // a delivered run's entry is pruned and a restored run's saved counts
    // would add twice.
    fn context_usage(&self) -> Option<(u32, u32)> {
        self.app.panes.active_pane().state().usage.last()
    }
    fn context_window(&self) -> Option<u32> {
        self.app.panes.active_pane().state().usage.context_window
    }
    fn session_tokens(&self) -> (usize, usize) {
        let u = &self.app.panes.active_pane().state().usage;
        (u.tokens_in, u.tokens_out)
    }
    fn session_cache(&self) -> Option<(f64, usize, usize)> {
        let u = &self.app.panes.active_pane().state().usage;
        Some((
            u.cache_hit_rate()?,
            u.cache_read_tokens,
            u.cache_write_tokens,
        ))
    }
    // The cost is the session's, whichever pane is focused: the main entry
    // carries the live total every agent adds to (`AgentRegistry::record`).
    fn session_cost(&self) -> f64 {
        self.app.panes.main().state().usage.cost_usd
    }
    fn session_cost_partial(&self) -> bool {
        self.app.panes.main().state().usage.cost_partial
    }
    fn set_effort(&mut self, label: Option<String>) {
        // Effort is the agent's; it publishes the change back into the chrome. A
        // pane with no agent behind it — a run restored from a saved session —
        // has no conversation to set it on.
        let Some(agent) = self.agent_or_refuse() else {
            return;
        };
        tokio::spawn(async move {
            agent.lock().await.set_effort(label);
        });
    }
    fn cwd_changed(&mut self, new: &std::path::Path) {
        self.app.apply_cwd_view(new);
    }
    fn todo_ttl(&self) -> u64 {
        self.app.todo_ttl
    }
    fn statusbar_mode(&self) -> hrdr_app::StatusBarMode {
        self.app.statusbar_mode
    }
    fn set_statusbar_mode(&mut self, mode: hrdr_app::StatusBarMode) {
        self.app.statusbar_mode = mode;
    }
    fn set_theme(&mut self, path: Option<String>) {
        self.app.theme = Theme::load(path.as_deref());
        crate::ui::clear_transcript_cache();
    }
    fn unpersist_setting(&mut self, key: &str) {
        // The TUI version also suppresses the config hot-reload it would cause.
        self.app.unpersist_setting(key);
    }
    fn set_todo_ttl(&mut self, turns: u64) {
        self.app.todo_ttl = turns;
    }
    fn resolve_provider(&self, name: &str) -> Option<hrdr_agent::ResolvedProvider> {
        self.app.cfg.resolve_provider(name)
    }
    fn set_base_url(&mut self, url: String) {
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.set_active_base_url(url);
    }
    fn set_context_window(&mut self, tokens: Option<u32>) {
        if tokens.is_some() {
            // The window describes the conversation on screen; a restored pane has
            // none, and its chrome is the saved record's.
            if self.agent_or_refuse().is_none() {
                return;
            }
            self.app.set_active_context_window(tokens);
        }
    }
    fn begin_login(&mut self) {
        self.app.login_modal = Some(super::LoginModal::Providers(
            super::login_provider_selector(hrdr_app::login_provider_choices()),
        ));
    }
    fn refresh_provider_models(&mut self, provider: &str) {
        self.app.spawn_provider_models_refresh_for(provider);
    }
    fn begin_command_selector(&mut self) {
        // `discover_commands` always returns hrdr's built-ins (`:commit`,
        // `:release`, `:review`) even in a cwd with no command files of its own,
        // so the list is never empty — no "no commands yet" fallback needed here.
        // Skills join them: one `:name` namespace, one picker.
        let cwd = std::path::PathBuf::from(self.app.current_cwd());
        let project = self.app.project_instructions;
        let entries = hrdr_app::prompt_entries(
            &hrdr_app::discover_commands(&cwd, project),
            &hrdr_app::discover_skills(&cwd, project),
            self.app.unix_style_paths(),
        );
        self.app.command_selector = Some(super::command_selector(entries));
    }
    fn begin_model_selector(&mut self) {
        // `/model` switches the conversation on screen, and a run restored from a
        // saved session has none: refuse before opening a picker whose pick would
        // have to be thrown away.
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.model_chatgpt.clear();
        self.app.model_filter_provider = None;
        let choices = self.app.build_model_choices();
        // A ChatGPT (Codex) OAuth login or an ACP provider contributes rows
        // asynchronously (their models aren't in the sync catalog), so the
        // picker may open even when the sync list is empty — the async load
        // fills it.
        let chatgpt_ready = self.app.on_chatgpt_oauth();
        let acp_ready = !self.app.cfg.acp_server_specs().is_empty();
        self.open_model_selector(choices, chatgpt_ready, acp_ready);
    }
    /// The picker, restricted to one provider's models — what `/login <provider>`
    /// opens when the provider declares no model and none was ever used on it.
    /// Naming a provider is a question ("which of its models?"), and this is the
    /// UI asking it, rather than reporting an error the user can't act on.
    fn begin_model_selector_for(&mut self, provider: &str) {
        // Same rule as `begin_model_selector`: no agent on screen, no picker.
        if self.agent_or_refuse().is_none() {
            return;
        }
        let name = hrdr_agent::ProviderName::new(provider);
        self.app.model_chatgpt.clear();
        self.app.model_filter_provider = Some(name.clone());
        let choices = self.app.build_model_choices();
        let acp_provider = self.app.cfg.resolve_acp_provider(name.as_str()).is_some();
        // No rows for it (a provider the catalog doesn't cover, before its first
        // turn caches one) → the unfiltered picker is still better than nothing.
        if choices.is_empty() && !acp_provider {
            self.begin_model_selector();
            return;
        }
        // Queue the refresh before opening the picker; the empty-choice fallback
        // above delegates to `begin_model_selector`, which queues it too.
        self.app.spawn_provider_models_refresh();
        self.app.model_gen = self.app.model_gen.wrapping_add(1);
        self.app.model_source = None;
        self.app.model_selector = Some(super::model_selector(choices));
        self.app.spawn_model_catalog_load(true);
        self.app.spawn_acp_model_probe();
    }
    fn begin_session_selector(&mut self) {
        // Every directory's sessions, newest first — the cwd column tells them
        // apart, and the fuzzy filter narrows by it too.
        let sessions = hrdr_app::list_sessions(self.app.unix_style_paths());
        if sessions.is_empty() {
            self.error(format!(
                "no saved sessions yet in {}",
                hrdr_tools::display_path(&hrdr_app::sessions_dir(), self.app.unix_style_paths())
            ));
            return;
        }
        self.app.session_selector = Some(super::session_selector(sessions));
        // A fresh listing must never be hidden behind the previous open's
        // cached rows (the memo is keyed by filter + width only).
        self.app.session_rows = None;
    }
    fn begin_effort_selector(&mut self) {
        // Effort belongs to the conversation on screen; a restored transcript has
        // none to set it on.
        if self.agent_or_refuse().is_none() {
            return;
        }
        let reference = self.app.state().model.clone();
        let choices =
            hrdr_app::effort_choices(Some(reference.provider().as_str()), reference.model());
        self.app.effort_selector = Some(super::effort_selector(choices));
    }
    fn begin_theme_selector(&mut self) {
        // Remember the theme in force for Esc / a filter that matches nothing
        // (the picker live-previews the highlighted row).
        self.app.theme_original = Some(self.app.theme.clone());
        self.app.theme_selector = Some(super::theme_selector(hrdr_app::theme_choices(
            self.app.unix_style_paths(),
        )));
    }
    fn help_tips(&self) -> Option<String> {
        // The footer no longer repeats these, so `/help` is where they live.
        Some(format!(
            "Keys:\n  {}\n{HELP_TIPS}",
            self.app.editor.keybind_hint()
        ))
    }
}

impl super::App {
    /// A refused startup default: say why in the transcript, then open the model
    /// picker on that provider's usable models. `hrdr_tui::run` calls this once,
    /// before the first frame, when `main` recovered an access refusal instead
    /// of exiting. It never picks a model — a person is at the keyboard.
    ///
    /// Only the identity that was actually refused is answered: `App::new` may
    /// have auto-resumed a session, and that session's own model (and provider) is
    /// what the launch default no longer describes — nothing is shown or opened for
    /// a model this session is not on.
    pub(crate) fn recover_refused_default(&mut self, refusal: crate::RefusedDefault) {
        if self.state().model != refusal.refused {
            return;
        }
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for(refusal.refused.provider().as_str());
        }
        if self.model_selector.is_some() {
            self.push_entry(Entry::notice(refusal.notice));
        } else {
            // The picker could not open (no choices for the provider yet), so do
            // not promise one: say what to run instead, and hold no launch line
            // behind a selector that is not on screen.
            self.push_entry(Entry::notice(format!(
                "{}\nrun /model to pick one, or edit `model` in the config file",
                refusal.notice
            )));
        }
    }

    /// Put a launch message held behind the refused-default picker back in the
    /// input box: the pick was cancelled (or refused), so the words are the user's
    /// again — unsent, and never on an identity the account rejected.
    pub(super) fn restore_held_startup_input(&mut self) {
        if let Some(input) = self.held_startup_input.take() {
            let typed = self.editor.content();
            if typed.trim().is_empty() {
                self.editor.set_content(&input);
            } else {
                // The user has typed while the picker was open: put the held line
                // above it instead of over it. One undoable edit, so undo brings
                // the typed text back.
                self.editor.replace_content(&format!("{input}\n{typed}"));
            }
        }
    }

    /// Route one key to the open `/model` selector: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter applies the highlighted model (switching
    /// provider + model), and any other character edits the fuzzy filter. Caller
    /// checks `self.model_selector.is_some()` first.
    pub(super) fn model_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        match selector_key(&mut self.model_selector, key) {
            SelectorKey::Close => {
                self.close_model_selector();
                // Esc/Ctrl+C is the user declining to pick: a launch message held
                // for that pick belongs back in the input box, unsent.
                self.restore_held_startup_input();
            }
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    // Enter switches for this session; Ctrl+D also persists the pick as
                    // the config default (provider + model), so it sticks next launch.
                    KeyCode::Enter => self.apply_selected_model(false),
                    KeyCode::Char('d') if ctrl => self.apply_selected_model(true),
                    _ => {}
                }
            }
        }
    }

    /// Apply the highlighted model from the `/model` selector and close it. When
    /// `set_default` is true, also persist the pick as the config default
    /// (top-level `provider` + `model`), so it survives a restart.
    fn apply_selected_model(&mut self, set_default: bool) {
        let Some(c) = self
            .model_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            // Nothing under the filter: no switch will come, so a held launch
            // message must not keep waiting for one.
            self.close_model_selector();
            self.restore_held_startup_input();
            return;
        };
        self.close_model_selector();
        if set_default {
            // One `provider://model` value — never a separate `provider` key, and
            // never a bare model that loses which provider it's on.
            self.persist_setting(
                "model",
                hrdr_agent::ConfigValue::Str(&format!("{}://{}", c.provider, c.model)),
            );
        }
        // Scope the host borrow so the confirmation line can be pushed after.
        let (line, switching) = {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            match hrdr_app::apply_choice(&mut host, &c.provider, c.model.clone(), c.context_window)
            {
                Ok(()) => {
                    // Bump the selection count (selector ordering).
                    hrdr_agent::record_model_use(&c.provider, &c.model);
                    let what = if set_default {
                        "default set"
                    } else {
                        "model →"
                    };
                    (
                        format!("{what} {} · {}", c.model_label, c.provider_label),
                        true,
                    )
                }
                // A turn is running: the live switch is rejected, but a default
                // written to config still took effect for next launch.
                Err(e) if set_default => (
                    format!(
                        "default set: {} · {} — {e}",
                        c.model_label, c.provider_label
                    ),
                    false,
                ),
                Err(e) => (e, false),
            }
        };
        if !switching {
            // Nothing was switched, so no completion will arrive to release a
            // launch message the picker was holding.
            self.restore_held_startup_input();
        }
        self.system(line);
    }

    /// Route one key to the open `/resume` session picker: Esc/Ctrl+C closes
    /// it, Up/Down move the highlight, Enter resumes the highlighted session,
    /// and any other character edits the fuzzy filter. Caller checks
    /// `self.session_selector.is_some()` first.
    pub(super) fn session_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.session_selector, key) {
            SelectorKey::Close => self.session_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_session();
                }
            }
        }
    }

    /// Resume the highlighted session from the `/resume` picker and close it.
    /// `apply_session` re-checks the busy guard, so a mid-turn Enter is
    /// rejected with the shared message rather than corrupting the swap.
    fn apply_selected_session(&mut self) {
        let Some(m) = self
            .session_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            self.session_selector = None;
            return;
        };
        self.session_selector = None;
        // Take the session's open-lock before loading and before releasing the
        // current one: a session held open in another window is refused, and the
        // current session is left untouched.
        self.resume_locked_path(m.id, &m.path);
    }

    /// Route one key to the open `/theme` picker: Esc/Ctrl+C closes it and
    /// restores the original theme, Up/Down move the highlight (live-previewing
    /// the highlighted theme), Enter applies + persists it, and any other
    /// character edits the fuzzy filter. Caller checks
    /// `self.theme_selector.is_some()` first.
    pub(super) fn theme_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.theme_selector, key) {
            SelectorKey::Close => self.close_theme_selector(),
            SelectorKey::Handled => self.preview_selected_theme(),
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_theme();
                }
            }
        }
    }

    /// Route one key to the open `/commands` picker: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter inserts `:name ` into the input, and
    /// any other character edits the fuzzy filter. Caller checks
    /// `self.command_selector.is_some()` first.
    pub(super) fn command_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.command_selector, key) {
            SelectorKey::Close => self.command_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                // Enter inserts the invocation and hands the cursor back — the
                // user finishes the arguments and submits like any message.
                if key.code == KeyCode::Enter {
                    let chosen = self
                        .command_selector
                        .as_ref()
                        .and_then(|s| s.current())
                        .map(|sk| sk.name.clone());
                    self.command_selector = None;
                    if let Some(name) = chosen {
                        self.editor.set_content(&format!(":{name} "));
                    }
                }
            }
        }
    }

    /// Route one key to the open `/login` modal. Provider phase: a picker
    /// (Esc cancels, Enter picks — OAuth/keyless finish immediately, a
    /// key-based provider advances to the key phase). Key phase: a masked
    /// input (chars/paste append, Enter saves + switches, Esc cancels).
    /// Caller checks `self.login_modal.is_some()` first.
    pub(super) fn login_modal_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.login_modal {
            Some(super::LoginModal::Providers(sel)) => match key.code {
                KeyCode::Esc => self.login_modal = None,
                KeyCode::Char('c') if ctrl => self.login_modal = None,
                KeyCode::Up => sel.up(),
                KeyCode::Down => sel.down(),
                KeyCode::Backspace => sel.backspace(),
                KeyCode::Enter => {
                    let chosen = sel.current().cloned();
                    let Some(c) = chosen else {
                        self.login_modal = None;
                        return;
                    };
                    // Dispatch on the CHOSEN row's explicit route (not re-derived
                    // from the shared name — `openai`/`openrouter` each have a key
                    // row and a browser row): a browser login enters the TUI's
                    // typed pending state; keyless/key go through the shared pick.
                    if c.route == hrdr_app::LoginRoute::Browser {
                        self.start_browser_login(&c.name, c.label.clone());
                        return;
                    }
                    let pick = {
                        let mut host = TuiHost {
                            app: self,
                            from_hub: false,
                            hub_error: None,
                        };
                        hrdr_app::login_pick_choice(&c, &mut host)
                    };
                    self.login_modal = match pick {
                        hrdr_app::LoginPick::Done => None,
                        hrdr_app::LoginPick::NeedsKey { name } => {
                            let warning =
                                hrdr_app::login_key_warning(&name, self.unix_style_paths());
                            Some(super::LoginModal::Key {
                                name,
                                label: c.label,
                                warning,
                                input: String::new(),
                            })
                        }
                    };
                }
                KeyCode::Char(ch) if !ctrl => sel.push_char(ch),
                _ => {}
            },
            // Browser login in flight: Esc / Ctrl+C abandons it (the in-flight
            // task's late result is rejected by login-id mismatch).
            Some(super::LoginModal::Authorizing { .. }) => match key.code {
                KeyCode::Esc => self.cancel_authorizing(),
                KeyCode::Char('c') if ctrl => self.cancel_authorizing(),
                _ => {}
            },
            // The final provider-switch transaction — not interruptible.
            Some(super::LoginModal::Switching { .. }) => {}
            Some(super::LoginModal::Key { name, input, .. }) => match key.code {
                KeyCode::Esc => {
                    self.login_modal = None;
                    self.system("login cancelled.".to_string());
                }
                KeyCode::Char('c') if ctrl => {
                    self.login_modal = None;
                    self.system("login cancelled.".to_string());
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Enter => {
                    if input.is_empty() {
                        return;
                    }
                    let (name, key_text) = (name.clone(), input.clone());
                    self.login_modal = None;
                    let mut host = TuiHost {
                        app: self,
                        from_hub: false,
                        hub_error: None,
                    };
                    hrdr_app::login_enter_key(&name, &key_text, &mut host);
                }
                KeyCode::Char(ch) if !ctrl => input.push(ch),
                _ => {}
            },
            None => {}
        }
    }

    /// Launch a browser OAuth login into the typed `Authorizing` pending state.
    /// Bumps `login_id` so any prior in-flight login's late result is ignored,
    /// opens the browser via the shared worker, and spawns the exchange/save
    /// future — its outcome arrives as [`TurnMsg::BrowserLogin`].
    fn start_browser_login(&mut self, name: &str, label: String) {
        // One browser login at a time — reject a duplicate defensively (the
        // login-id mechanism is the real guard for a late result).
        if matches!(
            self.login_modal,
            Some(super::LoginModal::Authorizing { .. }) | Some(super::LoginModal::Switching { .. })
        ) {
            self.system("a login is already in progress.".to_string());
            return;
        }
        self.next_login_id += 1;
        let id = self.next_login_id;
        let start = {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            hrdr_app::browser_login_start(name, id, &mut host)
        };
        let start = match start {
            Ok(Some(start)) => start,
            // Not a browser provider — nothing to launch.
            Ok(None) => return,
            // The callback listener could not be bound (e.g. a pre-squatted
            // port): surface it and abort — the browser must not open.
            Err(msg) => {
                self.system(format!("login failed: {msg}"));
                return;
            }
        };
        let provider = start.provider.clone();
        let tx = self.tx.clone();
        let fut = start.future;
        self.browser_login_task = Some(tokio::spawn(async move {
            let outcome = fut.await;
            let _ = tx.send(super::TurnMsg::BrowserLogin(outcome)).await;
        }));
        self.login_modal = Some(super::LoginModal::Authorizing {
            login_id: id,
            provider,
            label,
        });
    }

    /// Abandon an in-flight browser login. The spawned task keeps running but its
    /// [`TurnMsg::BrowserLogin`] will mismatch (no `Authorizing` modal) and be
    /// dropped.
    fn cancel_authorizing(&mut self) {
        // Abort the in-flight task: dropping its future closes the callback
        // listener (freeing the localhost port immediately for a retry) and
        // stops the flow before it can save tokens for an abandoned login.
        if let Some(task) = self.browser_login_task.take() {
            task.abort();
        }
        self.login_modal = None;
        self.system("login cancelled.".to_string());
    }

    /// Handle a finished browser login. Ignores a stale/duplicate result (no
    /// matching `Authorizing` login_id). On success, runs the non-cancellable
    /// switch transaction: persist the default provider, live-switch, report.
    pub(super) fn on_browser_login(&mut self, outcome: hrdr_app::BrowserLoginOutcome) {
        let label = match &self.login_modal {
            Some(super::LoginModal::Authorizing {
                login_id,
                provider,
                label,
            }) if *login_id == outcome.login_id && *provider == outcome.provider => label.clone(),
            // No matching pending login — a stale or cancelled login's late
            // result. Drop it silently.
            _ => return,
        };
        // This login's task has resolved.
        self.browser_login_task = None;
        if !outcome.token_saved {
            self.login_modal = None;
            self.system(format!(
                "{} login failed: {}",
                outcome.provider,
                outcome.error.as_deref().unwrap_or("unknown error")
            ));
            return;
        }
        // Enter the non-interruptible switch transaction.
        self.login_modal = Some(super::LoginModal::Switching { label });
        // A ChatGPT OAuth login lands in the merged `openai` provider, which
        // declares no default model; seed the subscription default so the switch
        // below resolves a talkable model instead of stalling on `NeedsModel`
        // (OpenRouter is a no-op here — it minted a key and keeps the picker).
        hrdr_app::record_oauth_default_model(&outcome.provider);
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            match hrdr_app::apply_provider_or_pick(&mut host, &outcome.provider) {
                Ok((p, reference)) => {
                    // Persist the resolved identity as one `provider://model` value
                    // (never a separate `provider` key the config loader rejects).
                    host.persist_setting(
                        "model",
                        hrdr_agent::ConfigValue::Str(&reference.to_string()),
                    );
                    host.info(format!(
                        "✓ signed in to {} ({}). Switched — loading models…",
                        outcome.provider, p.base_url
                    ))
                }
                // `NeedsModel` opened the picker on this provider's models: the sign-in
                // worked, and picking a model is the next step, not an error.
                Err(hrdr_app::ProviderSwitchError::NeedsModel { .. }) => host.info(format!(
                    "✓ signed in to {} — pick a model to use it.",
                    outcome.provider
                )),
                Err(e) => host.info(format!(
                    "signed in to {}, but the switch failed: {e}",
                    outcome.provider
                )),
            }
        }
        // Trigger a forced ChatGPT catalog refresh + open the picker (Task 5).
        self.refresh_models_after_login(&outcome.provider);
        self.login_modal = None;
    }

    /// After a successful login, force-refresh the catalog and open the model
    /// picker so the entitled models appear without a restart. Login-forced, so
    /// it may open a closed picker (a plain `/model` load never reopens one).
    fn refresh_models_after_login(&mut self, provider: &str) {
        // The credential just changed, so refetch this provider's real model list
        // regardless of which provider it is; the ChatGPT branch below adds the
        // account-catalog load on top. If the switch above already opened the
        // picker, its queued stale pass can overlap this forced single-provider
        // fetch: the overlap is intentional and safe (idempotent GETs, atomic
        // cache writes with the same credential).
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            host.refresh_provider_models(provider);
        }
        // The ChatGPT OAuth login now targets the merged `openai` provider.
        if provider != "openai" {
            return;
        }
        self.model_chatgpt.clear();
        self.model_filter_provider = None;
        let choices = self.build_model_choices();
        self.model_gen = self.model_gen.wrapping_add(1);
        self.model_source = None;
        self.model_selector = Some(super::model_selector(choices));
        // For `openai`, the forced provider refresh above already hit the Codex
        // account catalog (writing the provider listing cache), and this load
        // hits it again to surface the account rows/source/warning in the picker.
        // The duplicate fetch is intentional: the picker needs the catalog
        // result, while the provider refresh is the shared retry/cache path;
        // both are idempotent and cache writes are atomic.
        self.spawn_model_catalog_load(true);
        self.spawn_acp_model_probe();
    }

    /// Spawn an authenticated ChatGPT catalog load without blocking the UI. Only
    /// runs when a built-in ChatGPT login is set up. Captures the current
    /// generation; the result ([`TurnMsg::ModelCatalog`]) is applied only if the
    /// generation still matches when it lands.
    /// Whether the session is authenticated via ChatGPT/Codex OAuth: the
    /// built-in `openai` provider resolves to the `OAuth` auth-state (no
    /// resolvable key, an OpenAI OAuth credential in the store). This is what
    /// gates loading the ChatGPT account-model catalog. A custom
    /// `[providers.openai]` shadow is `Custom` and never reports `OAuth`.
    pub(super) fn on_chatgpt_oauth(&self) -> bool {
        self.cfg.resolve_provider("openai").is_some_and(|p| {
            hrdr_agent::provider_auth_state("openai", &p, None, None)
                == hrdr_agent::ProviderAuthState::OAuth
        })
    }

    pub(super) fn spawn_model_catalog_load(&mut self, force: bool) {
        use hrdr_agent::{CHATGPT_CODEX_BASE_URL, CatalogSource, ResolvedProviderKind};
        // Only when the session is on ChatGPT/Codex OAuth. Post-merge that is the
        // built-in `openai` provider resolving to the OAuth auth-state — no key,
        // an OpenAI OAuth credential present. `resolve_provider` is the pure
        // preset (never `ChatGptOAuth` now the two are one provider), so ask
        // `provider_auth_state`, which reads the OAuth store; a custom
        // `[providers.openai]` shadow is `Custom` and never reports `OAuth`.
        if !self.on_chatgpt_oauth() {
            return;
        }
        self.model_loading = true;
        let generation = self.model_gen;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let access = hrdr_agent::coordinated_oauth_access(
                ResolvedProviderKind::ChatGptOAuth,
                CHATGPT_CODEX_BASE_URL,
            )
            .await;
            let msg = match access {
                Ok(access) => {
                    let r = hrdr_agent::chatgpt_model_catalog(&access, force).await;
                    TurnMsg::ModelCatalog {
                        generation,
                        models: r.models,
                        source: r.source,
                        warning: r.warning,
                    }
                }
                // Couldn't obtain a token (revoked/expired refresh, no creds):
                // leave the cached rows in place, but SAY so. The picker opened
                // because credentials looked present, so a silent empty result
                // reads as "you have no models" instead of "you are signed out".
                // The error itself is not shown — it can name the token store.
                Err(_) => TurnMsg::ModelCatalog {
                    generation,
                    models: Vec::new(),
                    source: CatalogSource::BuiltInFallback,
                    warning: Some(
                        "⚠ ChatGPT credentials could not be refreshed — run /login. \
                         Showing built-in ChatGPT models."
                            .to_string(),
                    ),
                },
            };
            let _ = tx.send(msg).await;
        });
    }

    /// Apply a finished catalog load. Drops a stale generation (picker closed /
    /// reopened / provider changed since the load began); otherwise merges the
    /// entitled rows into the open picker, preserving the filter + selection.
    pub(super) fn apply_catalog_result(
        &mut self,
        generation: u64,
        models: Vec<hrdr_agent::ChatGptModel>,
        source: hrdr_agent::CatalogSource,
        warning: Option<String>,
    ) {
        if generation != self.model_gen {
            return; // stale — a newer picker/provider superseded this load.
        }
        self.model_loading = false;
        // Surface the warning BEFORE the empty-rows check: a failed token refresh
        // returns no rows, and that is precisely the case the user needs told
        // about — the picker only opened because credentials looked present, so
        // silence reads as "you have no models" rather than "you are signed out".
        if let Some(w) = warning {
            self.system(w);
        }
        if models.is_empty() {
            return; // token/refresh failed — keep the cached rows.
        }
        self.model_source = Some(source);
        self.model_chatgpt = models;
        self.rebuild_model_selector_choices();
    }

    /// Collect all ACP server specs relevant to the open `/model` picker: when
    /// filtered to a single provider, return ONLY that provider's ACP spec (if
    /// it is an ACP provider); otherwise return every configured or installed
    /// ACP preset.
    fn picker_acp_specs(&self) -> Vec<hrdr_agent::acp::AcpServerSpec> {
        if let Some(filter) = &self.model_filter_provider {
            return self
                .cfg
                .resolve_acp_provider(filter.as_str())
                .into_iter()
                .collect();
        }
        self.cfg.acp_server_specs()
    }

    /// Build the `/model` selector's choice list from the sync catalog, any
    /// loaded ChatGPT models, and any cached ACP models, applying the optional
    /// single-provider filter.
    pub(super) fn build_model_choices(&self) -> Vec<hrdr_agent::ModelChoice> {
        let active = self
            .model_filter_provider
            .as_ref()
            .map(hrdr_agent::ProviderName::as_str)
            .unwrap_or_else(|| self.state().model.provider().as_str());
        let usage = hrdr_agent::load_model_usage();
        let mut choices = hrdr_agent::model_choices(&self.cfg, Some(active));
        if !self.model_chatgpt.is_empty() {
            choices = hrdr_agent::merge_chatgpt_choices(choices, &self.model_chatgpt, &usage);
        }
        let discovered: Vec<(String, Vec<hrdr_agent::acp::AcpModelInfo>)> = self
            .picker_acp_specs()
            .into_iter()
            .filter_map(|spec| {
                self.acp_model_cache
                    .get(&spec)
                    .filter(|models| !models.is_empty())
                    .map(|models| (spec.name, models.clone()))
            })
            .collect();
        if !discovered.is_empty() {
            choices = hrdr_agent::merge_acp_choices(choices, &discovered, &usage);
        }
        if let Some(filter) = &self.model_filter_provider {
            choices.retain(|c| hrdr_agent::ProviderName::new(&c.provider) == *filter);
        }
        choices
    }

    /// Refresh stale or missing provider model lists in the background without
    /// re-reading the models.dev catalog; the open picker rebuilds when it lands.
    pub(super) fn spawn_provider_models_refresh(&self) {
        let cfg = self.cfg.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            hrdr_agent::refresh_providers(&cfg).await;
            let _ = tx.send(TurnMsg::ProviderModelsRefreshed).await;
        });
    }

    /// Force-refresh one provider's model list in the background (login / key
    /// replacement), signalling the open picker to rebuild when it lands. A
    /// login that also opens the picker may briefly overlap the picker's stale
    /// refresh pass; both are idempotent and write the cache atomically.
    pub(super) fn spawn_provider_models_refresh_for(&self, provider: &str) {
        let cfg = self.cfg.clone();
        let provider = provider.to_string();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            hrdr_agent::refresh_provider(&cfg, &provider).await;
            let _ = tx.send(TurnMsg::ProviderModelsRefreshed).await;
        });
    }

    /// Refresh the open `/model` selector's rows from the current caches,
    /// preserving the filter and highlighted row.
    pub(super) fn rebuild_model_selector_choices(&mut self) {
        if self.model_selector.is_none() {
            return;
        }
        let merged = self.build_model_choices();
        if let Some(sel) = &mut self.model_selector {
            sel.replace_model_choices(merged);
        }
    }

    /// Probe any uncached ACP providers asynchronously without blocking the UI.
    /// Discovered models are cached in memory per [`hrdr_agent::acp::AcpServerSpec`]
    /// for the session so reopening `/model` is instant. Concurrent probe
    /// subprocesses are bounded to avoid spawning too many ACP binaries at once.
    pub(super) fn spawn_acp_model_probe(&mut self) {
        const ACP_PROBE_CONCURRENCY: usize = 4;

        let specs: Vec<hrdr_agent::acp::AcpServerSpec> = self
            .picker_acp_specs()
            .into_iter()
            .filter(|spec| !self.acp_model_cache.contains_key(spec))
            .collect();
        if specs.is_empty() {
            self.acp_model_loading = false;
            return;
        }
        self.acp_model_loading = true;
        let generation = self.model_gen;
        let cwd = self.tools_cwd();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(ACP_PROBE_CONCURRENCY));
            let mut set = tokio::task::JoinSet::new();
            for spec in specs {
                let cwd = cwd.clone();
                let semaphore = std::sync::Arc::clone(&semaphore);
                set.spawn(async move {
                    let _permit = semaphore.acquire_owned().await.ok();
                    let models = match hrdr_agent::acp::probe_acp_models(
                        &spec,
                        &cwd,
                        hrdr_agent::acp::DEFAULT_ACP_PROBE_TIMEOUT,
                    )
                    .await
                    {
                        Ok(result) => result.available_models,
                        Err(_) => Vec::new(),
                    };
                    (spec, models)
                });
            }
            let mut discovered = Vec::new();
            while let Some(joined) = set.join_next().await {
                if let Ok(entry) = joined {
                    discovered.push(entry);
                }
            }
            let _ = tx
                .send(TurnMsg::AcpModelCatalog {
                    generation,
                    discovered,
                })
                .await;
        });
    }

    /// Apply a finished ACP model probe: cache all results per spec for the
    /// session, and if the picker generation still matches, merge the
    /// discovered rows into the open selector.
    pub(super) fn apply_acp_catalog_result(
        &mut self,
        generation: u64,
        discovered: Vec<(
            hrdr_agent::acp::AcpServerSpec,
            Vec<hrdr_agent::acp::AcpModelInfo>,
        )>,
    ) {
        for (spec, models) in discovered {
            self.acp_model_cache.insert(spec, models);
        }
        if generation != self.model_gen {
            return;
        }
        self.acp_model_loading = false;
        self.rebuild_model_selector_choices();
    }

    /// Close the `/model` picker and bump the generation so any in-flight catalog
    /// load is ignored when it lands.
    pub(super) fn close_model_selector(&mut self) {
        self.model_selector = None;
        self.model_loading = false;
        self.acp_model_loading = false;
        self.model_source = None;
        self.model_chatgpt.clear();
        self.model_filter_provider = None;
        self.model_gen = self.model_gen.wrapping_add(1);
    }

    /// Cancel the `/theme` picker, restoring the theme in force when it opened.
    fn close_theme_selector(&mut self) {
        if self.theme_selector.take().is_some()
            && let Some(orig) = self.theme_original.take()
        {
            self.theme = orig;
            crate::ui::clear_transcript_cache();
        }
    }

    /// Live preview: paint the highlighted theme (the whole UI redraws with it
    /// next frame). No row under the filter → show the original again.
    pub(super) fn preview_selected_theme(&mut self) {
        let Some(sel) = &self.theme_selector else {
            return;
        };
        self.theme = match sel.current() {
            Some(c) => crate::theme::Theme::load(Some(&c.spec)),
            None => self.theme_original.clone().unwrap_or_default(),
        };
        crate::ui::clear_transcript_cache();
    }

    /// Apply the highlighted theme from the `/theme` picker, persist it as the
    /// config default, and close the picker.
    fn apply_selected_theme(&mut self) {
        let Some(sel) = self.theme_selector.take() else {
            return;
        };
        let original = self.theme_original.take();
        let Some(c) = sel.current().cloned() else {
            if let Some(orig) = original {
                self.theme = orig;
                crate::ui::clear_transcript_cache();
            }
            return;
        };
        self.theme = crate::theme::Theme::load(Some(&c.spec));
        crate::ui::clear_transcript_cache();
        self.persist_setting("theme", hrdr_agent::ConfigValue::Str(&c.spec));
        self.system(format!("theme → {} ({})", c.name, c.source));
    }

    /// Route one key to the open `/effort` picker: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter applies the highlighted level, and
    /// any other character edits the fuzzy filter. Caller checks
    /// `self.effort_selector.is_some()` first.
    pub(super) fn effort_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.effort_selector, key) {
            SelectorKey::Close => self.effort_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_effort();
                }
            }
        }
    }

    /// Apply the highlighted effort from the `/effort` picker and close it:
    /// set (or, for "Default", clear) the status-bar label, persist the pick
    /// as the config default, and push it to the model client so it's sent as
    /// `reasoning_effort` (or an Anthropic thinking budget) on the next call.
    fn apply_selected_effort(&mut self) {
        let Some(c) = self
            .effort_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            self.effort_selector = None;
            return;
        };
        self.effort_selector = None;
        match &c.value {
            Some(v) => self.persist_setting("effort", hrdr_agent::ConfigValue::Str(v)),
            None => self.unpersist_setting("effort"),
        }
        // The agent you are looking at, like every other command — and the agent
        // publishes the new effort itself, so the chrome follows without a copy.
        // A restored (view-only) pane has no agent to set it on; the picker was
        // already refused at open, so this is the belt to that brace.
        let Some(agent) = self.active_agent() else {
            let notice = self.no_agent_notice();
            self.system(notice);
            return;
        };
        let value = c.value.clone();
        tokio::spawn(async move {
            agent.lock().await.set_effort(value);
        });
        self.system(match &c.value {
            Some(v) => format!("effort → {} ({v})", c.label),
            None => "effort → default (the model/provider default)".to_string(),
        });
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
        use hrdr_app::QuotaMeterStatus::{Exceeded, Ok, Unknown, Warning};
        use hrdr_app::QuotaPoolState::{Available, Exhausted};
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
    /// disabled: its meters count on the bar and the page names no state.
    #[test]
    fn a_pool_of_unknown_state_is_neutral_on_the_bar_and_the_page() {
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
        let mut lines = Vec::new();
        push_quota_pools(&mut lines, std::slice::from_ref(&unknown), true, 0);
        assert_eq!(lines[0], "    plan", "no state word for an unknown state");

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

    /// An exhausted pool shows on the bar, the badge and the page until its
    /// reset time, and on none of them from then on.
    #[test]
    fn an_exhausted_pool_leaves_the_bar_and_the_page_once_it_resets() {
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
        let mut lines = Vec::new();
        push_quota_pools(&mut lines, pools, true, 999);
        assert_eq!(lines[0], "    5 hour · exhausted");

        assert_eq!(
            hrdr_app::quota_from_pools(pools, 1_000),
            None,
            "reset at 1000"
        );
        assert_eq!(pools_badge(None, pools, 1_000), None);
        let mut lines = Vec::new();
        push_quota_pools(&mut lines, pools, true, 1_000);
        assert!(lines.is_empty(), "{lines:?}");
    }
}

#[cfg(test)]
mod acp_picker_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    /// Dynamic ACP model discovery populates the `/model` picker from a fake
    /// in-memory ACP server (`probe_acp_client` over `tokio::io::duplex`, no
    /// real external binary spawned) and caches the discovered models per
    /// `AcpServerSpec` so reopening `/model` is instant.
    #[tokio::test]
    async fn acp_model_discovery_populates_model_picker_and_caches_per_spec() {
        // 1. Run a real ACP `initialize` + `session/new` probe against an
        //    in-memory fake server to produce authentic `AcpModelInfo` rows.
        let (c2s_client, c2s_server) = duplex(16 * 1024);
        let (s2c_server, s2c_client) = duplex(16 * 1024);
        let client = hrdr_agent::acp::AcpClient::from_io(BufReader::new(s2c_client), c2s_client);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(c2s_server);
            let mut writer = s2c_server;
            let mut line = String::new();

            // initialize
            reader.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": { "name": "fake-agy", "version": "1.0.0" }
                }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            // session/new
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "sessionId": "sess-1",
                    "models": {
                        "currentModelId": "gemini-4-neon-high",
                        "availableModels": [
                            {
                                "modelId": "gemini-4-neon-high",
                                "name": "Gemini 4 Neon (High)"
                            },
                            {
                                "modelId": "claude-sonnet-4",
                                "name": "Claude Sonnet 4"
                            }
                        ]
                    }
                }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        });

        let cwd = tempfile::tempdir().unwrap();
        let probe = hrdr_agent::acp::probe_acp_client(&client, cwd.path(), Duration::from_secs(5))
            .await
            .expect("fake ACP probe succeeds");
        server.await.unwrap();
        client.shutdown().await;

        // 2. Configure an ACP provider on `App` (using a non-existent command
        //    so even if anything ever spawned it, it would fail harmlessly).
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let spec = config
            .resolve_acp_provider("agy")
            .expect("configured agy ACP spec resolves");

        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(config, ui, "").expect("App::new succeeds");

        // Open the `/model` selector directly (bump generation without spawning
        // the nonexistent binary, then deliver the probed models).
        app.model_gen = app.model_gen.wrapping_add(1);
        let generation = app.model_gen;
        app.model_selector = Some(super::model_selector(app.build_model_choices()));
        app.acp_model_loading = true;

        app.apply_acp_catalog_result(generation, vec![(spec.clone(), probe.available_models)]);
        assert!(!app.acp_model_loading);

        let sel = app.model_selector.as_ref().expect("model selector open");
        let labels: Vec<&str> = sel.rows().map(|c| c.model_label.as_str()).collect();
        assert!(
            labels.contains(&"agy://gemini-4-neon-high — Gemini 4 Neon (High)"),
            "expected formatted ACP model label, got {labels:?}"
        );
        assert!(
            labels.contains(&"agy://claude-sonnet-4 — Claude Sonnet 4"),
            "expected second ACP model label, got {labels:?}"
        );

        // 3. Reopening `/model` uses the session cache immediately without
        //    re-probing (`acp_model_loading` stays false).
        app.close_model_selector();
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector();
        }
        assert!(
            !app.acp_model_loading,
            "cached ACP spec must not re-spawn a probe on reopen"
        );
        let sel = app
            .model_selector
            .as_ref()
            .expect("model selector reopened from cache");
        let cached_labels: Vec<&str> = sel.rows().map(|c| c.model_label.as_str()).collect();
        assert!(
            cached_labels.contains(&"agy://gemini-4-neon-high — Gemini 4 Neon (High)"),
            "cached ACP models appear immediately on reopen: {cached_labels:?}"
        );
        assert!(app.acp_model_cache.contains_key(&spec));
    }

    /// Concurrent ChatGPT and ACP async catalog loads compose cleanly in BOTH
    /// arrival orders without clobbering each other's rows.
    #[tokio::test]
    async fn chatgpt_and_acp_catalog_results_compose_in_both_orders() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let spec = config.resolve_acp_provider("agy").unwrap();
        let acp_models = vec![hrdr_agent::acp::AcpModelInfo {
            model_id: "gemini-4-neon-high".to_string(),
            name: "Gemini 4 Neon (High)".to_string(),
            description: None,
        }];
        let chatgpt_models = vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(272_000),
            picker_visible: true,
            ..Default::default()
        }];

        for acp_first in [true, false] {
            let ui = hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            };
            let mut app = App::new(config.clone(), ui, "").expect("App::new succeeds");
            app.model_gen = app.model_gen.wrapping_add(1);
            let generation = app.model_gen;
            app.model_selector = Some(super::model_selector(app.build_model_choices()));

            if acp_first {
                app.apply_acp_catalog_result(generation, vec![(spec.clone(), acp_models.clone())]);
                app.apply_catalog_result(
                    generation,
                    chatgpt_models.clone(),
                    hrdr_agent::CatalogSource::Fresh,
                    None,
                );
            } else {
                app.apply_catalog_result(
                    generation,
                    chatgpt_models.clone(),
                    hrdr_agent::CatalogSource::Fresh,
                    None,
                );
                app.apply_acp_catalog_result(generation, vec![(spec.clone(), acp_models.clone())]);
            }

            let sel = app.model_selector.as_ref().expect("selector stays open");
            let pairs: Vec<(&str, &str)> = sel
                .rows()
                .map(|c| (c.provider.as_str(), c.model.as_str()))
                .collect();
            assert!(
                pairs.contains(&("agy", "gemini-4-neon-high")),
                "acp_first={acp_first}: ACP model must survive, got {pairs:?}"
            );
            assert!(
                pairs.contains(&("openai", "gpt-5.5")),
                "acp_first={acp_first}: ChatGPT model must survive, got {pairs:?}"
            );
        }
    }

    /// Opening the single-provider picker for a non-ACP provider (e.g. `local`)
    /// must NOT probe unrelated configured ACP providers or set
    /// `acp_model_loading`.
    #[tokio::test]
    async fn single_provider_picker_for_non_acp_does_not_probe_acp() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            "agy".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some("nonexistent-fake-agy-binary".to_string()),
                args: vec!["acp".to_string()],
                ..Default::default()
            },
        );
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(config, ui, "").expect("App::new succeeds");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("local");
        }
        assert!(app.model_selector.is_some(), "local picker opened");
        assert!(
            !app.acp_model_loading,
            "filtering to non-ACP provider `local` must not trigger ACP probing"
        );
        assert!(
            app.picker_acp_specs().is_empty(),
            "picker_acp_specs returns nothing when filtered to a non-ACP provider"
        );
    }
}

#[cfg(test)]
mod provider_refresh_tests {
    use super::*;
    use std::time::Duration;

    const PICKER_PROVIDER: &str = "pickerrefresh";

    fn provider_cache_file(provider: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(
            std::env::var_os("XDG_CACHE_HOME").expect("the test sandbox sets XDG_CACHE_HOME"),
        )
        .join("hrdr")
        .join("providers")
        .join(format!("{provider}.json"))
    }

    fn write_provider_cache(provider: &str, ids: &[&str]) {
        let path = provider_cache_file(provider);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(ids).unwrap()).unwrap();
    }

    fn app_with_provider(provider: &str) -> (App, tempfile::TempDir) {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = hrdr_agent::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            ..Default::default()
        };
        config.providers.insert(
            provider.to_string(),
            hrdr_agent::ProviderConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                ..Default::default()
            },
        );
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        (App::new(config, ui, "").expect("App::new succeeds"), cwd)
    }

    async fn await_provider_refresh(app: &mut App) {
        let rx = app
            .rx
            .as_mut()
            .expect("the test app owns the event receiver");
        let refreshed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Some(TurnMsg::ProviderModelsRefreshed) => return true,
                    Some(_) => continue,
                    None => return false,
                }
            }
        })
        .await
        .expect("the refreshed message arrives");
        assert!(refreshed, "the event channel stayed open");
    }

    fn selector_rows(app: &App) -> Vec<(String, String)> {
        app.model_selector
            .as_ref()
            .expect("the model picker is open")
            .rows()
            .map(|c| (c.provider.clone(), c.model.clone()))
            .collect()
    }

    /// Opening `/model` queues a background provider-list refresh, and applying
    /// the landed message rebuilds the open picker's rows from the updated
    /// provider cache — for both the unfiltered and the provider-filtered entry
    /// points.
    #[tokio::test]
    async fn opening_the_model_picker_queues_a_refresh_and_rebuilds_its_rows() {
        let cache = provider_cache_file(PICKER_PROVIDER);
        for filtered in [false, true] {
            let _ = std::fs::remove_file(&cache);
            let (mut app, _cwd) = app_with_provider(PICKER_PROVIDER);
            {
                let mut host = TuiHost {
                    app: &mut app,
                    from_hub: false,
                    hub_error: None,
                };
                if filtered {
                    host.begin_model_selector_for(PICKER_PROVIDER);
                } else {
                    host.begin_model_selector();
                }
            }
            assert!(app.model_selector.is_some(), "the picker opened");
            assert!(
                !selector_rows(&app)
                    .iter()
                    .any(|(_, model)| model == "fresh-a"),
                "the new cache row is not visible before the refresh lands"
            );
            await_provider_refresh(&mut app).await;

            write_provider_cache(PICKER_PROVIDER, &["fresh-a", "fresh-b"]);
            app.on_turn_msg(TurnMsg::ProviderModelsRefreshed);

            let rows = selector_rows(&app);
            assert!(
                rows.contains(&(PICKER_PROVIDER.to_string(), "fresh-a".to_string())),
                "filtered={filtered}: refreshed row appears: {rows:?}"
            );
            assert!(
                rows.contains(&(PICKER_PROVIDER.to_string(), "fresh-b".to_string())),
                "filtered={filtered}: second refreshed row appears: {rows:?}"
            );
            if filtered {
                assert!(
                    rows.iter().all(|(provider, _)| provider == PICKER_PROVIDER),
                    "the provider filter is preserved on rebuild: {rows:?}"
                );
                assert_eq!(
                    app.model_filter_provider,
                    Some(hrdr_agent::ProviderName::new(PICKER_PROVIDER))
                );
            }
        }
        let _ = std::fs::remove_file(&cache);
    }

    /// A cold picker with no sync rows still queues the provider refresh before
    /// its early return; `begin_model_selector_for`'s empty-choice fallback does
    /// too.
    #[tokio::test]
    async fn empty_model_choices_still_queue_a_provider_refresh() {
        let (mut app, _cwd) = app_with_provider("pickerrefreshcold");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.open_model_selector(Vec::new(), false, false);
        }
        assert!(
            app.model_selector.is_none(),
            "the picker stays closed without sync rows"
        );
        let toast = app.toasts.last_body().unwrap_or_default();
        assert!(
            toast.contains("refreshing provider model lists"),
            "the empty-list message says the refresh is queued: {toast}"
        );
        await_provider_refresh(&mut app).await;

        let (mut app, _cwd) = app_with_provider("pickerrefreshcold");
        {
            let mut host = TuiHost {
                app: &mut app,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for("no-such-provider");
        }
        assert!(
            app.model_selector.is_some(),
            "the filtered empty choice falls back to the unfiltered picker"
        );
        await_provider_refresh(&mut app).await;
    }
}
