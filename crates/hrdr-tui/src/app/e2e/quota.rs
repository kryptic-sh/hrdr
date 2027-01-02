//! Opening and refreshing the `/usage` page, and the status-bar quota.

use super::*;

#[tokio::test]
async fn usage_command_and_cost_alias_open_unified_usage_page_and_refresh_providers() {
    let mut h = Harness::new(vec![]).await;

    // 1. Primary `/usage` command opens the unified page immediately with
    //    session summary and loading indicator.
    h.type_str("/usage");
    h.press(KeyCode::Enter);
    let open = h.app.popup.as_ref().expect("usage popup is open");
    assert_eq!(open.kind, crate::app::PopupKind::Usage);
    assert!(open.text.starts_with("Usage\n"), "{}", open.text);
    assert!(open.text.contains("tokens: ↑"), "{}", open.text);
    assert!(
        open.text.contains("refreshing provider usage…"),
        "{}",
        open.text
    );

    // 2. Deliver refreshed provider snapshots covering Subscription, Prepaid,
    //    Metered, ACP, and an inline fetch error.
    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 7_500;
    let snapshots = vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "chatgpt".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::OAuth,
            billing: hrdr_app::ProviderBilling::Subscription {
                tier: Some("Plus".to_string()),
                pools: vec![hrdr_app::QuotaPool {
                    id: "codex".to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Available),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: "5h".to_string(),
                        used_pct: Some(40.0),
                        resets_at: Some(future_reset),
                        ..Default::default()
                    }],
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::ResponseHeaders,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "deepseek".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: vec![hrdr_app::PrepaidBalance {
                    currency: "USD".to_string(),
                    total: 12.34,
                    granted: Some(2.0),
                    topped_up: Some(10.34),
                    is_available: true,
                }],
            },
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 1.25,
                input_tokens: 12_000,
                output_tokens: 3_000,
                requests: 4,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 4.50,
                input_tokens: 40_000,
                output_tokens: 10_000,
                requests: 12,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::HttpFetch,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "openai".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Metered,
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 3.50,
                input_tokens: 25_000,
                output_tokens: 5_000,
                requests: 7,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 14.25,
                input_tokens: 100_000,
                output_tokens: 20_000,
                requests: 28,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "agy".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Ultra".to_string()),
                pools: Vec::new(),
                billing: Some(hrdr_agent::acp::AcpBilling::Subscription),
                billing_source: None,
                session_cost: std::collections::BTreeMap::from([("USD".to_string(), 1.5)]),
            },
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 0.0,
                input_tokens: 8_000,
                output_tokens: 2_000,
                requests: 3,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 0.0,
                input_tokens: 16_000,
                output_tokens: 4_000,
                requests: 6,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "openrouter".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: Vec::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: Some("OpenRouter key request failed with HTTP 503".to_string()),
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ];
    h.app
        .on_turn_msg(TurnMsg::ProviderUsageRefreshed(snapshots.clone()));
    let popup_text = h
        .app
        .popup
        .as_ref()
        .expect("usage popup stays open")
        .text
        .clone();
    assert!(
        !popup_text.contains("refreshing provider usage…"),
        "loading indicator clears after refresh:\n{popup_text}"
    );
    assert!(
        popup_text.contains("chatgpt (oauth) · Plus"),
        "{popup_text}"
    );
    assert!(popup_text.contains("[████░░░░░░]"), "{popup_text}");
    assert!(popup_text.contains("40%"), "{popup_text}");
    assert!(popup_text.contains("resets in"), "{popup_text}");
    assert!(
        popup_text.contains("$12.34 USD (granted $2.00 · topped-up $10.34)"),
        "{popup_text}"
    );
    assert!(popup_text.contains("7d: $3.50"), "{popup_text}");
    assert!(popup_text.contains("30d: $14.25"), "{popup_text}");
    assert!(popup_text.contains("agy (acp) · Ultra"), "{popup_text}");
    // A subscription agent's reported cost is labelled, not spend.
    assert!(popup_text.contains("billing: subscription"), "{popup_text}");
    assert!(
        popup_text.contains("agent session cost: $1.50 (API-equivalent, not counted as spend)"),
        "{popup_text}"
    );
    assert!(
        popup_text.contains("error: OpenRouter key request failed with HTTP 503"),
        "{popup_text}"
    );

    let unicode_screen = h.render();
    assert!(
        unicode_screen.contains("[████░░░░░░]"),
        "unicode bar renders:\n{unicode_screen}"
    );
    // Scroll down to the popup footer and verify the manual refresh hint.
    h.press(KeyCode::PageDown);
    let scrolled_screen = h.render();
    assert!(
        scrolled_screen.contains("r to refresh"),
        "usage popup advertises manual refresh:\n{scrolled_screen}"
    );
    h.press(KeyCode::PageUp);

    // 3. Pressing `r` triggers a manual refresh and ASCII mode renders ASCII
    //    progress bar glyphs (`[####......]`).
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.press(KeyCode::Char('r'));
    assert!(
        h.app.provider_usage_loading,
        "pressing r starts a background refresh"
    );
    let ascii_text = h.app.popup.as_ref().unwrap().text.clone();
    assert!(
        ascii_text.contains("[####......]"),
        "ASCII mode uses ASCII bar glyphs:\n{ascii_text}"
    );
    assert!(
        !ascii_text.contains('█') && !ascii_text.contains('░'),
        "no Unicode bar blocks in ASCII mode:\n{ascii_text}"
    );
    let ascii_screen = h.render();
    assert!(
        ascii_screen.contains("[####......]"),
        "ASCII screen renders ASCII bar:\n{ascii_screen}"
    );

    // 4. Esc closes the page, and `/cost` alias opens the exact same Usage page.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none());

    h.type_str("/cost");
    h.press(KeyCode::Enter);
    let alias_popup = h.app.popup.as_ref().expect("/cost opens the usage popup");
    assert_eq!(alias_popup.kind, crate::app::PopupKind::Usage);
    assert!(
        alias_popup.text.starts_with("Usage\n"),
        "{}",
        alias_popup.text
    );
    assert!(
        alias_popup.text.contains("chatgpt (oauth) · Plus"),
        "{}",
        alias_popup.text
    );
}

#[tokio::test]
async fn status_bar_switches_provider_quota_when_focusing_a_subagent_on_another_provider() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.statusbar_renderer = Some("native".to_string());
        },
    )
    .await;

    // Configure main pane on `chatgpt://gpt-5` with live OAuth quota.
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("chatgpt".to_string());
        entry.model = "gpt-5".to_string();
        entry.usage.context_window = Some(200_000);
        entry.usage.tokens_in = 1_500;
        entry.usage.tokens_out = 250;
        entry.usage.cost_usd = 0.4;
        entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
            requests: Some(hrdr_agent::RateLimitBucket {
                limit: 100,
                remaining: 60,
                reset_in_seconds: Some(3600),
            }),
            ..Default::default()
        });
    });

    // Register a sub-agent running `deepseek://deepseek-chat` and one running `agy://gemini-4-neon`.
    let deepseek_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: deepseek_key,
        bg_id: None,
        tool_id: None,
        label: "researcher".to_string(),
        profile: None,
        model: "deepseek-chat".to_string(),
        provider: Some("deepseek".to_string()),
        base_url: "https://api.deepseek.com/v1".to_string(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_app::SessionUsage {
            tokens_in: 4_000,
            tokens_out: 900,
            context_window: Some(64_000),
            cost_usd: 0.15,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Unloaded,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });

    let agy_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: agy_key,
        bg_id: None,
        tool_id: None,
        label: "planner".to_string(),
        profile: None,
        model: "gemini-4-neon".to_string(),
        provider: Some("agy".to_string()),
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_app::SessionUsage {
            tokens_in: 2_000,
            tokens_out: 500,
            context_window: Some(512_000),
            cost_usd: 0.0,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Unloaded,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });

    // Before any `/usage` snapshot arrives, the live `rate_limits` fallback
    // badge reports used % consistently (`remaining: 60 / limit: 100` -> 40%).
    h.app.sync_panes();
    let live_fallback_screen = h.render();
    assert!(
        live_fallback_screen.contains("requests 40%"),
        "live rate_limits fallback badge must report used %:\n{live_fallback_screen}"
    );

    // Populate cached connected-provider usage snapshots for all three providers.
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "chatgpt".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::OAuth,
            billing: hrdr_app::ProviderBilling::Subscription {
                tier: Some("Plus".to_string()),
                pools: vec![hrdr_app::QuotaPool {
                    id: "codex".to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Available),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: "5h".to_string(),
                        used_pct: Some(40.0),
                        resets_at: None,
                        ..Default::default()
                    }],
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "deepseek".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: vec![hrdr_app::PrepaidBalance {
                    currency: "USD".to_string(),
                    total: 12.34,
                    granted: None,
                    topped_up: None,
                    is_available: true,
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "agy".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Ultra".to_string()),
                pools: Vec::new(),
                billing: None,
                billing_source: None,
                session_cost: std::collections::BTreeMap::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ]));
    h.app.sync_panes();

    // 1. Main pane focused: statusline payload carries openai/chatgpt's quota, and
    //    native bar displays openai://gpt-5 + chatgpt's subscription badge.
    let main_payload: serde_json::Value =
        serde_json::from_str(&super::super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(main_payload["provider"], "openai");
    assert_eq!(main_payload["model"], "gpt-5");
    assert_eq!(main_payload["context_window"], 200_000);
    assert!(
        main_payload.get("quota").is_some(),
        "main chatgpt/openai pane carries its quota: {main_payload}"
    );
    let main_screen = h.render();
    assert!(main_screen.contains("openai://gpt-5"), "{main_screen}");
    assert!(main_screen.contains("Plus · 5h 40%"), "{main_screen}");

    // 2. Focus deepseek sub-agent: statusline payload switches to deepseek and
    //    its own context window, keeps the session's cost, and OMITS chatgpt's
    //    OAuth quota; native bar shows deepseek's prepaid balance instead of
    //    chatgpt's quota.
    h.app.panes.focus(hrdr_app::PaneId(deepseek_key));
    let ds_payload: serde_json::Value =
        serde_json::from_str(&super::super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(ds_payload["provider"], "deepseek");
    assert_eq!(ds_payload["model"], "deepseek-chat");
    assert_eq!(ds_payload["context_window"], 64_000);
    assert_eq!(
        ds_payload["cost_usd"], 0.4,
        "the session's cost, not the sub-agent's"
    );
    assert!(
        ds_payload.get("quota").is_none(),
        "deepseek sub-agent must NOT leak chatgpt's OAuth quota: {ds_payload}"
    );
    let ds_screen = h.render();
    assert!(
        ds_screen.contains("deepseek://deepseek-chat"),
        "{ds_screen}"
    );
    assert!(ds_screen.contains("bal $12.34"), "{ds_screen}");
    assert!(
        !ds_screen.contains("5h 40%"),
        "chatgpt quota must not appear on deepseek sub-agent bar:\n{ds_screen}"
    );

    // 3. Focus agy ACP sub-agent: switches to agy's tier & context window,
    //    omitting both chatgpt's quota and deepseek's balance.
    h.app.panes.focus(hrdr_app::PaneId(agy_key));
    let agy_payload: serde_json::Value =
        serde_json::from_str(&super::super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(agy_payload["provider"], "agy");
    assert_eq!(agy_payload["model"], "gemini-4-neon");
    assert_eq!(agy_payload["context_window"], 512_000);
    assert!(
        agy_payload.get("quota").is_none(),
        "agy sub-agent must NOT leak chatgpt's OAuth quota: {agy_payload}"
    );
    let agy_screen = h.render();
    assert!(agy_screen.contains("agy://gemini-4-neon"), "{agy_screen}");
    assert!(agy_screen.contains("Ultra"), "{agy_screen}");
    assert!(
        !agy_screen.contains("5h 40%") && !agy_screen.contains("bal $12.34"),
        "unrelated provider quota/balance must not appear on agy bar:\n{agy_screen}"
    );
}

/// `/usage` lists every pool and meter a provider reports, in Unicode and ASCII
/// bars; an exhausted pool and a warning or exceeded meter are named, a status
/// this build does not know stays neutral, and the status bar shows the first
/// two meters with the worst trouble.
#[tokio::test]
async fn usage_page_and_status_bar_show_every_quota_pool_and_meter() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.statusbar_renderer = Some("native".to_string());
        },
    )
    .await;
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("claude-acp".to_string());
        entry.model = "opus".to_string();
    });
    h.app.sync_panes();

    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 7_500;
    let unknown_status: hrdr_app::QuotaMeterStatus =
        serde_json::from_value(serde_json::json!("throttled")).expect("an unknown status decodes");
    assert_eq!(unknown_status, hrdr_app::QuotaMeterStatus::Unknown);
    let pools = vec![
        hrdr_app::QuotaPool {
            id: "beta".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Unavailable),
            meters: vec![hrdr_app::QuotaMeter {
                id: "beta_requests".to_string(),
                used_pct: Some(10.0),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "plan".to_string(),
            label: Some("Plan".to_string()),
            description: Some("Claude Max plan".to_string()),
            url: Some("https://claude.ai/settings/usage".to_string()),
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![
                hrdr_app::QuotaMeter {
                    id: "five_hour".to_string(),
                    label: Some("5h".to_string()),
                    used_pct: Some(40.0),
                    window_secs: Some(18_000),
                    resets_at: Some(future_reset),
                    status: Some(hrdr_app::QuotaMeterStatus::Ok),
                    ..Default::default()
                },
                hrdr_app::QuotaMeter {
                    id: "seven_day".to_string(),
                    label: Some("7d".to_string()),
                    used_pct: Some(85.0),
                    window_secs: Some(604_800),
                    status: Some(hrdr_app::QuotaMeterStatus::Warning),
                    ..Default::default()
                },
            ],
        },
        hrdr_app::QuotaPool {
            id: "opus_weekly".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Exhausted),
            meters: vec![hrdr_app::QuotaMeter {
                id: "weekly".to_string(),
                used: Some(100.0),
                limit: Some(100.0),
                unit: Some("requests".to_string()),
                status: Some(hrdr_app::QuotaMeterStatus::Exceeded),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "extra_usage".to_string(),
            label: Some("Extra usage".to_string()),
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![hrdr_app::QuotaMeter {
                id: "credits".to_string(),
                used: Some(12.5),
                limit: Some(50.0),
                unit: Some("USD".to_string()),
                status: Some(unknown_status),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "opus_plan".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![hrdr_app::QuotaMeter {
                id: "five_hour".to_string(),
                label: Some("5h opus".to_string()),
                used_pct: Some(90.0),
                ..Default::default()
            }],
        },
    ];

    h.type_str("/usage");
    h.press(KeyCode::Enter);
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "claude-acp".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Max".to_string()),
                pools,
                billing: None,
                billing_source: None,
                session_cost: std::collections::BTreeMap::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::Acp,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ]));
    let page = h.app.popup.as_ref().expect("usage popup").text.clone();
    let row = |start: &str| {
        page.lines()
            .find(|l| l.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("a row starting {start:?}:\n{page}"))
            .to_string()
    };
    assert!(page.contains("claude-acp (acp) · Max"), "{page}");
    assert_eq!(row("Plan"), "    Plan — Claude Max plan", "{page}");
    assert_eq!(row("https://"), "      https://claude.ai/settings/usage");
    let five_hour = row("5h");
    assert!(five_hour.contains("[████░░░░░░]  40%"), "{five_hour}");
    assert!(five_hour.contains("(resets in"), "{five_hour}");
    assert!(
        !five_hour.contains("· ok"),
        "ok is not called out: {five_hour}"
    );
    assert!(row("7d").ends_with("[█████████░]  85% · warning"), "{page}");
    assert_eq!(row("opus_weekly"), "    opus_weekly · exhausted", "{page}");
    assert!(
        row("weekly").ends_with("[██████████] 100% · 100/100 requests · exceeded"),
        "{page}"
    );
    let credits = row("credits");
    assert!(
        credits.ends_with("[███░░░░░░░]  25% · 12.50/50.00 USD"),
        "an unknown status is neutral: {credits}"
    );
    assert!(
        row("5h opus").ends_with("[█████████░]  90%"),
        "a meter whose id another pool already used is still listed:\n{page}"
    );
    assert_eq!(row("beta"), "    beta · unavailable", "{page}");
    assert!(page.contains("7d: $0.00"), "the ledger totals stay: {page}");

    let unicode_screen = h.render();
    assert!(
        unicode_screen.contains("[████░░░░░░]"),
        "unicode bars render:\n{unicode_screen}"
    );

    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.press(KeyCode::Char('r'));
    let ascii_page = h.app.popup.as_ref().expect("usage popup").text.clone();
    assert!(ascii_page.contains("[####......]  40%"), "{ascii_page}");
    assert!(ascii_page.contains("[##########] 100%"), "{ascii_page}");
    assert!(
        !ascii_page.contains('█') && !ascii_page.contains('░'),
        "no Unicode bar blocks in ASCII mode:\n{ascii_page}"
    );
    let ascii_screen = h.render();
    assert!(
        ascii_screen.contains("[####......]"),
        "ASCII bars render:\n{ascii_screen}"
    );

    // The status bar shows the first two meters and the worst trouble of all,
    // leaving off the unavailable pool as hudr does.
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("Max · 5h 40% 7d 85% · exhausted")
    );

    // The status-line `quota` map carries every meter with a share used, keyed
    // by meter id, or by `pool/meter` where an earlier pool took the id.
    let payload: serde_json::Value =
        serde_json::from_str(&super::super::statusline::payload_for(&h.app)).expect("valid JSON");
    let quota = payload["quota"].as_object().expect("a quota map");
    let keys: Vec<&str> = quota.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "beta_requests",
            "credits",
            "five_hour",
            "opus_plan/five_hour",
            "seven_day",
            "weekly"
        ]
    );
    assert_eq!(
        quota["five_hour"]["remaining_fraction"], 0.6,
        "the first pool to use a meter id keeps it bare"
    );
    let opus = quota["opus_plan/five_hour"]["remaining_fraction"]
        .as_f64()
        .expect("a fraction");
    assert!(
        (opus - 0.1).abs() < 1e-9,
        "the later pool's meter has a bucket of its own: {opus}"
    );
    assert_eq!(quota["weekly"]["remaining_fraction"], 0.0);
    assert_eq!(quota["credits"]["disabled"], false);
    assert_eq!(
        quota["beta_requests"]["disabled"], true,
        "a meter of an unavailable pool is disabled"
    );
}
