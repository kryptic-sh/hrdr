//! The `/usage` page's provider cards: each says where its remote figures come
//! from, or that hrdr reads none, and what the provider reports beyond them.

use super::*;

/// A card with the ledger only, as the collector builds it for a provider hrdr
/// reads no remote usage from.
fn card(provider: &str, auth_kind: hrdr_app::ProviderAuthKind) -> hrdr_app::ProviderUsageSnapshot {
    hrdr_app::ProviderUsageSnapshot {
        provider: provider.to_string(),
        auth_kind,
        billing: hrdr_app::ProviderBilling::Metered,
        weekly: hrdr_app::PeriodTotals::default(),
        monthly: hrdr_app::PeriodTotals::default(),
        source: hrdr_app::UsageSource::None,
        fetched_at: None,
        error: None,
        today_cost_usd: None,
        console_url: None,
        usage_route: None,
    }
}

/// The page's rows for `provider`'s card: its header up to the next card.
fn card_rows(page: &str, provider: &str) -> Vec<String> {
    let header = format!("  {provider} (");
    let mut rows = page
        .lines()
        .skip_while(|line| !line.starts_with(&header))
        .map(str::to_string);
    let first = rows
        .next()
        .unwrap_or_else(|| panic!("a card for {provider}:\n{page}"));
    std::iter::once(first)
        .chain(rows.take_while(|line| line.starts_with("    ")))
        .collect()
}

async fn page_with(cards: Vec<hrdr_app::ProviderUsageSnapshot>) -> String {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.provider_usage = cards;
    h.app.render_usage_page()
}

/// A card hrdr knows nothing about beyond the ledger (`openai`, `claude`, any
/// `[providers.<name>]` entry) claims nothing either way about a remote source.
#[tokio::test]
async fn a_provider_hrdr_knows_no_route_for_says_only_that_it_reads_none() {
    let page = page_with(vec![card("openai", hrdr_app::ProviderAuthKind::ApiKey)]).await;
    let rows = card_rows(&page, "openai");
    assert_eq!(
        rows[1], "    remote usage: none read by hrdr; local ledger only",
        "{page}"
    );
    assert!(
        rows[2].starts_with("    7d: "),
        "no route or console row: {page}"
    );
}

/// `command-code` documents no usage route: its card says so and links the
/// console where the account's usage is.
#[tokio::test]
async fn a_provider_documenting_no_route_says_so_and_links_its_console() {
    let page = page_with(vec![hrdr_app::ProviderUsageSnapshot {
        console_url: Some("https://commandcode.ai/settings/usage".to_string()),
        usage_route: Some(hrdr_app::UsageRoute::NoneDocumented),
        ..card("command-code", hrdr_app::ProviderAuthKind::ApiKey)
    }])
    .await;
    let rows = card_rows(&page, "command-code");
    assert_eq!(
        rows[1..3],
        [
            "    remote usage: none documented; local ledger only",
            "    console: https://commandcode.ai/settings/usage",
        ],
        "{page}"
    );
}

/// `go` and `zen` document usage routes hrdr does not read yet: their cards
/// say the remote usage is not read, name the route with what it needs, and
/// link the console, rather than claiming no source exists.
#[tokio::test]
async fn a_provider_with_an_unread_usage_route_says_it_is_not_read() {
    let page = page_with(vec![
        hrdr_app::ProviderUsageSnapshot {
            console_url: Some("https://opencode.ai/console".to_string()),
            usage_route: Some(hrdr_app::UsageRoute::Unread {
                url: "https://opencode.ai/inference/go/v1/usage".into(),
                note: None,
            }),
            ..card("go", hrdr_app::ProviderAuthKind::ApiKey)
        },
        hrdr_app::ProviderUsageSnapshot {
            console_url: Some("https://opencode.ai/console".to_string()),
            usage_route: Some(hrdr_app::UsageRoute::Unread {
                url: "https://opencode.ai/console/api/v2/usage/export".into(),
                note: Some(
                    "needs a key with Usage › Read (owner, admin or service account)".into(),
                ),
            }),
            ..card("zen", hrdr_app::ProviderAuthKind::ApiKey)
        },
    ])
    .await;
    assert_eq!(
        card_rows(&page, "go")[1..4],
        [
            "    remote usage: not read yet; local ledger only",
            "    usage route (not read yet): https://opencode.ai/inference/go/v1/usage",
            "    console: https://opencode.ai/console",
        ],
        "{page}"
    );
    assert_eq!(
        card_rows(&page, "zen")[1..5],
        [
            "    remote usage: not read yet; local ledger only",
            "    usage route (not read yet): https://opencode.ai/console/api/v2/usage/export",
            "      needs a key with Usage › Read (owner, admin or service account)",
            "    console: https://opencode.ai/console",
        ],
        "{page}"
    );
}

/// An ACP agent that does not report quota shows its tier and the ledger, and
/// says that is all there is.
#[tokio::test]
async fn an_acp_agent_without_quota_says_tier_and_ledger_only() {
    let page = page_with(vec![hrdr_app::ProviderUsageSnapshot {
        billing: hrdr_app::ProviderBilling::Acp {
            tier: Some("Ultra".to_string()),
            pools: Vec::new(),
            billing: None,
            billing_source: None,
            session_cost: std::collections::BTreeMap::new(),
        },
        ..card("agy", hrdr_app::ProviderAuthKind::Acp)
    }])
    .await;
    let rows = card_rows(&page, "agy");
    assert_eq!(rows[0], "  agy (acp) · Ultra", "{page}");
    assert_eq!(
        rows[1], "    remote usage: none; tier and ledger only (the agent reports no quota)",
        "{page}"
    );
    assert!(
        !rows.iter().any(|r| r.contains("no quota pools reported")),
        "an agent that reports no quota is not one that reported none: {page}"
    );
}

/// An ACP agent that reports no quota but does report its cost says so on its
/// source row, and its cost row is labelled by its billing.
#[tokio::test]
async fn an_acp_agent_reporting_cost_but_no_quota_says_both() {
    let page = page_with(vec![hrdr_app::ProviderUsageSnapshot {
        billing: hrdr_app::ProviderBilling::Acp {
            tier: None,
            pools: Vec::new(),
            billing: Some(hrdr_agent::acp::AcpBilling::Subscription),
            billing_source: None,
            session_cost: std::collections::BTreeMap::from([("USD".to_string(), 2.0)]),
        },
        ..card("claude-acp", hrdr_app::ProviderAuthKind::Acp)
    }])
    .await;
    let rows = card_rows(&page, "claude-acp");
    assert_eq!(
        rows[1],
        "    remote usage: the agent's reported cost; tier and ledger otherwise (the agent reports no quota)",
        "{page}"
    );
    assert!(
        rows.iter().any(|r| r == "    billing: subscription"),
        "{page}"
    );
    assert!(
        rows.iter()
            .any(|r| r == "    agent session cost: $2.00 (API-equivalent, not counted as spend)"),
        "{page}"
    );
}

/// OpenRouter's `usage_daily` shows as today's spend on its card.
#[tokio::test]
async fn openrouters_daily_spend_shows_on_its_card() {
    let page = page_with(vec![hrdr_app::ProviderUsageSnapshot {
        source: hrdr_app::UsageSource::HttpFetch,
        fetched_at: Some(1_800_000_000),
        today_cost_usd: Some(0.5),
        ..card("openrouter", hrdr_app::ProviderAuthKind::ApiKey)
    }])
    .await;
    let rows = card_rows(&page, "openrouter");
    assert_eq!(
        rows[1], "    remote usage: the provider's usage API",
        "{page}"
    );
    assert!(rows.iter().any(|r| r == "    today (UTC): $0.50"), "{page}");
}

/// Whatever its billing and source, every card has exactly one row saying
/// where its remote figures come from, so none is a bare ledger that leaves
/// the reader to guess whether a remote source exists.
#[tokio::test]
async fn every_card_says_where_its_remote_usage_comes_from() {
    let billings = [
        hrdr_app::ProviderBilling::Metered,
        hrdr_app::ProviderBilling::Prepaid {
            balances: Vec::new(),
        },
        hrdr_app::ProviderBilling::Subscription {
            tier: None,
            pools: Vec::new(),
        },
        hrdr_app::ProviderBilling::Acp {
            tier: None,
            pools: Vec::new(),
            billing: None,
            billing_source: None,
            session_cost: std::collections::BTreeMap::new(),
        },
        hrdr_app::ProviderBilling::Acp {
            tier: None,
            pools: Vec::new(),
            billing: Some(hrdr_agent::acp::AcpBilling::Metered),
            billing_source: None,
            session_cost: std::collections::BTreeMap::from([("USD".to_string(), 0.5)]),
        },
    ];
    let sources = [
        hrdr_app::UsageSource::ResponseHeaders,
        hrdr_app::UsageSource::StreamEvent,
        hrdr_app::UsageSource::Acp,
        hrdr_app::UsageSource::TooManyRequests,
        hrdr_app::UsageSource::HttpFetch,
        hrdr_app::UsageSource::None,
    ];
    let mut cards = Vec::new();
    for (b, billing) in billings.iter().enumerate() {
        for (s, source) in sources.iter().enumerate() {
            for fetched_at in [None, Some(1_800_000_000)] {
                cards.push(hrdr_app::ProviderUsageSnapshot {
                    billing: billing.clone(),
                    source: *source,
                    fetched_at,
                    ..card(
                        &format!("p{b}{s}{}", u8::from(fetched_at.is_some())),
                        hrdr_app::ProviderAuthKind::ApiKey,
                    )
                });
            }
        }
    }
    // Sources are listed by hand, so a variant added later is not exercised
    // here; `usage_source_line` matches `UsageSource` exhaustively, so the
    // compiler makes the renderer give it a row.
    let page = page_with(cards.clone()).await;
    for snap in &cards {
        let rows = card_rows(&page, &snap.provider);
        let sourced = rows
            .iter()
            .filter(|r| r.starts_with("    remote usage: "))
            .count();
        assert_eq!(sourced, 1, "{snap:?}:\n{}", rows.join("\n"));
    }

    // A ChatGPT login before its first response names the headers it will read.
    let codex = cards
        .iter()
        .find(|c| {
            c.source == hrdr_app::UsageSource::ResponseHeaders
                && c.fetched_at.is_none()
                && matches!(c.billing, hrdr_app::ProviderBilling::Subscription { .. })
        })
        .expect("the case is built");
    let rows = card_rows(&page, &codex.provider);
    assert_eq!(
        rows[1], "    remote usage: read off model responses; none has arrived yet",
        "{page}"
    );
    assert!(
        !rows.iter().any(|r| r.contains("no quota pools reported")),
        "nothing has been reported yet: {page}"
    );
}

/// The main agent's `agent_usage` call answers with the cards the `/usage`
/// page shows, row for row: the page and the tool render one report.
#[tokio::test]
async fn agent_usage_answers_with_the_cards_the_usage_page_shows() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "agent_usage".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("Read the usage.".to_string()),
    ])
    .await;
    // The tool draws its bars in ASCII; the page does too in this mode.
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock past the epoch")
        .as_secs();
    let subscription = hrdr_app::ProviderUsageSnapshot {
        billing: hrdr_app::ProviderBilling::Subscription {
            tier: Some("plus".to_string()),
            pools: vec![hrdr_app::QuotaPool {
                id: "codex".to_string(),
                label: None,
                description: None,
                url: None,
                state: Some(hrdr_app::QuotaPoolState::Available),
                meters: vec![hrdr_app::QuotaMeter {
                    id: "primary".to_string(),
                    label: Some("5h".to_string()),
                    used_pct: Some(40.0),
                    // Half a minute past the hour, so the page and the call a
                    // moment later both read "2h".
                    resets_at: Some(now + 2 * 3600 + 30),
                    ..Default::default()
                }],
            }],
        },
        source: hrdr_app::UsageSource::ResponseHeaders,
        fetched_at: Some(now - 600),
        ..card("openai", hrdr_app::ProviderAuthKind::OAuth)
    };
    // A refresh lands the way the TUI's own does, so the cache the agent
    // reads is filled by the app's handling of it.
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        subscription,
        card("command-code", hrdr_app::ProviderAuthKind::ApiKey),
    ]));
    let page = h.app.render_usage_page();

    h.submit("how much quota is left?").await;
    let result = h
        .app
        .transcript()
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Tool { name, result, .. } if name == "agent_usage" => Some(result.clone()),
            _ => None,
        })
        .expect("the agent called agent_usage");
    assert!(result.starts_with("<untrusted-content-"), "{result}");
    let (_, after_open) = result.split_once(">\n").expect("envelope header");
    let (body, _) = after_open
        .split_once("\n</untrusted-content-")
        .expect("envelope footer");
    let (heading, cards) = body
        .split_once("\n\n")
        .unwrap_or_else(|| panic!("a heading, then the cards:\n{result}"));
    assert!(heading.contains("collected it"), "{result}");
    assert!(cards.contains("[####......]  40%"), "{result}");
    assert!(
        page.ends_with(&format!("\n\n{cards}")),
        "page:\n{page}\n\nagent_usage:\n{result}"
    );
}
