//! The cost an ACP agent reports in `usage_update`, turned into per-turn
//! deltas.
//!
//! `usage_update.cost` is the session's cumulative spend (ACP Session Context
//! Size and Cost RFD), so a turn's own cost is how far each currency's total
//! moved. Where that cost goes depends on the provider's
//! [`AcpBilling`](super::AcpBilling); see `docs/usage.md`.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    SystemTime,
    UNIX_EPOCH,
};

use super::{
    AcpBilling,
    AcpClient,
    AcpCost,
    AcpServerSpec,
};

/// The billing in effect for one ACP connection, read live so an auth-status
/// change mid-turn applies to the very next reported cost.
#[derive(Clone)]
pub(crate) struct AcpBillingResolver {
    client: Arc<AcpClient>,
    default_billing: AcpBilling,
    configured_billing: Option<AcpBilling>,
}

impl AcpBillingResolver {
    pub(crate) fn new(client: Arc<AcpClient>, spec: &AcpServerSpec) -> Self {
        Self {
            client,
            default_billing: spec.billing,
            configured_billing: spec.billing_configured.then_some(spec.billing),
        }
    }

    /// The billing in effect now: configured wins, else the agent's detected
    /// auth kind, else the preset default.
    pub(crate) fn effective(&self) -> AcpBilling {
        AcpBilling::resolve(
            self.configured_billing,
            self.default_billing,
            self.client.detected_billing(),
        )
        .0
    }
}

/// One ACP session's last reported cumulative cost per currency.
///
/// Lives on the session: a new session starts from nothing, and a loaded or
/// resumed one from the totals saved with its binding
/// ([`crate::PersistedAcpSession::reported_cost`]), since an agent may report
/// the whole stored session's cost again after a reattach.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AcpCostTracker {
    totals: BTreeMap<String, f64>,
}

impl AcpCostTracker {
    /// A tracker that has already seen `totals`. A negative or non-finite
    /// saved total is ignored and reads as 0.
    pub(crate) fn seeded(totals: BTreeMap<String, f64>) -> Self {
        Self {
            totals: totals
                .into_iter()
                .map(|(currency, amount)| (currency, crate::trusted_spend(amount, false).0))
                .collect(),
        }
    }

    /// Fold the costs one turn reported, in the order they arrived, and return
    /// how far each currency's total moved: the turn's cost per currency.
    ///
    /// Currencies are kept apart, never converted or summed. A total below the
    /// last one means the agent started counting again, so the new total is
    /// all new cost.
    pub(crate) fn record(&mut self, reported: &[AcpCost]) -> BTreeMap<String, f64> {
        let mut deltas: BTreeMap<String, f64> = BTreeMap::new();
        for cost in reported {
            let currency = cost.currency.trim().to_ascii_uppercase();
            let last = self.totals.insert(currency.clone(), cost.amount);
            let delta = match last {
                Some(last) if cost.amount >= last => cost.amount - last,
                _ => cost.amount,
            };
            *deltas.entry(currency).or_default() += delta;
        }
        deltas
    }

    /// The session's cumulative cost per currency, as last reported.
    pub(crate) fn totals(&self) -> &BTreeMap<String, f64> {
        &self.totals
    }
}

/// One ACP turn's reported cost, charged the moment each report arrives, so a
/// turn that fails, or is dropped mid-prompt (a cancel, `/clear`, a model
/// switch, exit), keeps what it spent.
///
/// On [`AcpBilling::Metered`] a USD delta joins the shared session counter at
/// once (so the session cost and `max_cost` see it); another currency, and
/// every cost on a subscription, is kept apart and charged nowhere. The turn
/// reads its USD cost with [`settle`](Self::settle) for its `Usage` event and
/// ledger entry; one dropped before settling writes that ledger entry itself.
pub(crate) struct AcpTurnCost {
    tracker: Arc<Mutex<AcpCostTracker>>,
    cost_total: Arc<Mutex<f64>>,
    billing: AcpBillingResolver,
    usd: Option<f64>,
    provider: String,
    model: String,
    settled: bool,
}

impl AcpTurnCost {
    pub(crate) fn new(
        tracker: Arc<Mutex<AcpCostTracker>>,
        cost_total: Arc<Mutex<f64>>,
        billing: AcpBillingResolver,
        provider: String,
        model: String,
    ) -> Self {
        Self {
            tracker,
            cost_total,
            billing,
            usd: None,
            provider,
            model,
            settled: false,
        }
    }

    /// Fold one reported cost and charge the USD it adds, on metered billing.
    /// Returns the charged USD delta; `None` when nothing was charged (another
    /// currency, or subscription billing).
    pub(crate) fn report(&mut self, cost: &AcpCost) -> Option<f64> {
        let deltas = self
            .tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record(std::slice::from_ref(cost));
        if self.billing.effective() != AcpBilling::Metered {
            return None;
        }
        let delta = *deltas.get("USD")?;
        *self.cost_total.lock().unwrap_or_else(|p| p.into_inner()) += delta;
        *self.usd.get_or_insert(0.0) += delta;
        Some(delta)
    }

    /// The turn's charged USD cost: `None` on a subscription, and on metered
    /// billing when the agent reported no USD cost this turn. The caller now
    /// owns recording it.
    pub(crate) fn settle(&mut self) -> Option<f64> {
        self.settled = true;
        if self.billing.effective() == AcpBilling::Metered {
            self.usd
        } else {
            None
        }
    }
}

impl Drop for AcpTurnCost {
    fn drop(&mut self) {
        let Some(usd) = self.usd.filter(|usd| !self.settled && *usd > 0.0) else {
            return;
        };
        crate::record_usage_ledger_entry(&crate::UsageLedgerEntry {
            ts: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            provider: std::mem::take(&mut self.provider),
            model: std::mem::take(&mut self.model),
            cost_usd: usd,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cost(amount: f64, currency: &str) -> AcpCost {
        AcpCost {
            amount,
            currency: currency.to_string(),
        }
    }

    #[test]
    fn a_cumulative_cost_becomes_the_turns_own_delta() {
        let mut tracker = AcpCostTracker::default();
        let first = tracker.record(&[cost(0.25, "USD"), cost(0.75, "USD")]);
        assert_eq!(first, BTreeMap::from([("USD".to_string(), 0.75)]));
        let second = tracker.record(&[cost(1.25, "USD")]);
        assert_eq!(
            second,
            BTreeMap::from([("USD".to_string(), 0.5)]),
            "only what the total moved since the last turn"
        );
        assert_eq!(tracker.totals().get("USD"), Some(&1.25));
    }

    #[test]
    fn a_turn_that_reports_no_cost_costs_nothing() {
        let mut tracker = AcpCostTracker::default();
        tracker.record(&[cost(1.0, "USD")]);
        assert!(tracker.record(&[]).is_empty());
        assert_eq!(
            tracker.record(&[cost(1.0, "USD")]),
            BTreeMap::from([("USD".to_string(), 0.0)]),
            "an unchanged total is a free turn"
        );
    }

    #[test]
    fn a_currency_change_keeps_each_currency_apart() {
        let mut tracker = AcpCostTracker::default();
        tracker.record(&[cost(1.0, "USD")]);
        let switched = tracker.record(&[cost(0.5, "eur")]);
        assert_eq!(
            switched,
            BTreeMap::from([("EUR".to_string(), 0.5)]),
            "the new currency's total is new cost, and none of it is USD"
        );
        let back = tracker.record(&[cost(1.5, "USD")]);
        assert_eq!(
            back,
            BTreeMap::from([("USD".to_string(), 0.5)]),
            "the USD baseline survived the EUR report"
        );
    }

    #[test]
    fn a_seeded_total_that_is_corrupt_reads_as_zero() {
        for bad in [-5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut tracker = AcpCostTracker::seeded(BTreeMap::from([("USD".to_string(), bad)]));
            let delta = tracker.record(&[cost(1.0, "USD")]);
            assert_eq!(
                delta,
                BTreeMap::from([("USD".to_string(), 1.0)]),
                "{bad}: a corrupt saved total is not a baseline"
            );
        }
        let mut tracker = AcpCostTracker::seeded(BTreeMap::from([("USD".to_string(), 2.0)]));
        assert_eq!(
            tracker.record(&[cost(3.0, "USD")]),
            BTreeMap::from([("USD".to_string(), 1.0)]),
            "a valid saved total is the baseline"
        );
    }

    #[test]
    fn a_total_that_falls_is_a_restarted_count() {
        let mut tracker = AcpCostTracker::default();
        tracker.record(&[cost(2.0, "USD")]);
        assert_eq!(
            tracker.record(&[cost(0.25, "USD")]),
            BTreeMap::from([("USD".to_string(), 0.25)])
        );
    }

    fn probe_spec(billing: AcpBilling, billing_configured: bool) -> AcpServerSpec {
        AcpServerSpec {
            name: "probe".to_string(),
            command: "probe".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            billing,
            billing_configured,
            reports_cost: true,
            auth_methods: Vec::new(),
        }
    }

    fn test_client() -> Arc<AcpClient> {
        let (c2s_client, _c2s_server) = tokio::io::duplex(1024);
        let (_s2c_server, s2c_client) = tokio::io::duplex(1024);
        Arc::new(AcpClient::from_io(
            tokio::io::BufReader::new(s2c_client),
            c2s_client,
        ))
    }

    #[tokio::test]
    async fn a_metered_report_charges_the_session_and_returns_the_usd_delta() {
        let spec = probe_spec(AcpBilling::Metered, true);
        let billing = AcpBillingResolver::new(test_client(), &spec);
        let cost_total = Arc::new(Mutex::new(0.0));
        let mut turn = AcpTurnCost::new(
            Arc::new(Mutex::new(AcpCostTracker::default())),
            Arc::clone(&cost_total),
            billing,
            "probe".to_string(),
            "model".to_string(),
        );
        assert_eq!(turn.report(&cost(0.4, "USD")), Some(0.4));
        assert_eq!(turn.report(&cost(0.9, "USD")), Some(0.5));
        assert_eq!(turn.report(&cost(0.5, "EUR")), None);
        assert_eq!(*cost_total.lock().unwrap(), 0.9);
        assert_eq!(turn.settle(), Some(0.9));
    }

    #[tokio::test]
    async fn a_subscription_report_charges_nothing() {
        let spec = probe_spec(AcpBilling::Subscription, true);
        let billing = AcpBillingResolver::new(test_client(), &spec);
        let cost_total = Arc::new(Mutex::new(0.0));
        let mut turn = AcpTurnCost::new(
            Arc::new(Mutex::new(AcpCostTracker::default())),
            Arc::clone(&cost_total),
            billing,
            "probe".to_string(),
            "model".to_string(),
        );
        assert_eq!(turn.report(&cost(1.0, "USD")), None);
        assert_eq!(*cost_total.lock().unwrap(), 0.0);
        assert_eq!(turn.settle(), None);
    }
}
