//! What a launch does when the account refuses the model it settled on.
//!
//! The refusal itself is [`NotEntitled`], produced by [`hrdr_agent::confirm_identity`]
//! when the fresh ChatGPT entitlement list does not carry the session's model. That
//! error's `entitled` list is the authority on what this account MAY run, so it — and
//! nothing else — is where a recovery picks from: the discovery catalogs
//! ([`hrdr_agent::available_models`], models.dev) are incomplete, lag releases, and
//! carry ids the account is not entitled to (an image model is an ordinary models.dev
//! row), so a pick from one is either refused in turn or can never run.
//!
//! Lives here rather than in the binary because `main` and the TUI's tests both need
//! the same decision: an e2e test can only reach what this crate exports, and a
//! second copy of the notice would be a second copy to drift.

use hrdr_agent::{
    ModelRef,
    NotEntitled,
    ProviderName,
};

/// The two ways a launch continues past a refused identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// Someone is at the keyboard: say why, then let them choose. A person picks;
    /// hrdr never substitutes a model under their fingers. `refused` is the identity
    /// that failed — the picker opens on its provider, and a frontend only acts while
    /// the session still runs it.
    Ask { refused: ModelRef, notice: String },
    /// Nobody can answer: continue deterministically on `reference`, and say so.
    Headless { reference: ModelRef, notice: String },
}

/// Turn an access refusal into a recovery, or `None` to keep the fatal error.
///
/// The candidates are the refusal's own `entitled` list, minus the model it names,
/// ordered by model id — so the same account picks the same model on every machine,
/// whatever order the catalog answered in. A refusal that names its own
/// [`fallback`](NotEntitled::fallback) is taken at its word.
///
/// `deliberate` is an identity the user NAMED — `--model`, or an `--agent` profile
/// carrying its own model. A refused instruction is still the user's choice, so it is
/// never second-guessed.
///
/// `None` means there is no recovery the caller may take: a deliberate identity is
/// never second-guessed; a list carrying nothing but the refused model (an empty
/// list is treated as unconfirmable and warns instead of refusing) offers nothing
/// to pick; and a headless launch whose every entitled row is malformed has no
/// identity to run. The fatal error is then the honest answer.
pub fn recover_refused(
    denied: &NotEntitled,
    interactive: bool,
    deliberate: bool,
) -> Option<Recovery> {
    if deliberate {
        return None;
    }
    let provider = ProviderName::new(&denied.provider);
    // A refusal means the refused model was ABSENT from this list, so a list with
    // nothing besides it is not one a refusal can produce.
    if !denied.entitled.iter().any(|m| m.as_str() != denied.model) {
        return None;
    }
    // Name the identity that actually failed: it may have come from `--model`,
    // `$HRDR_MODEL`, or the last-used store, and "the configured default" would be a
    // guess about which of them.
    let named = format!("{}://{}", provider.as_str(), denied.model);
    let why = format!("the launch model '{named}' cannot run here — {denied}");
    if interactive {
        return Some(Recovery::Ask {
            // The refused half of the message was a real identity the server named,
            // never a value this side sent (a refusal arrives before any turn), so
            // this parse cannot fail in practice; a malformed one is still not
            // something to open a picker over.
            refused: ModelRef::new(provider.clone(), &denied.model).ok()?,
            notice: format!("⚠ {why} — pick a model for '{}' below", provider.as_str()),
        });
    }
    // A login with a rule of its own already has the answer.
    // `ModelRef::new` trims and refuses an empty id, so a malformed catalog row is
    // skipped rather than becoming an identity nothing can run — or a panic.
    let named_pick = denied
        .fallback
        .as_deref()
        .and_then(|model| ModelRef::new(provider.clone(), model).ok());
    let why_this = match named_pick {
        Some(_) => "the default",
        None => "the first entitled model",
    };
    let pick = named_pick.or_else(|| {
        denied
            .entitled
            .iter()
            .filter(|model| model.as_str() != denied.model)
            .filter_map(|model| ModelRef::new(provider.clone(), model).ok())
            .min_by(|a, b| a.model().cmp(b.model()))
    })?;
    Some(Recovery::Headless {
        notice: format!(
            "⚠ {why} — continuing on '{pick}' ({why_this} on '{}')",
            provider.as_str()
        ),
        reference: pick,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use hrdr_agent::{
        AgentConfig,
        ProviderConfig,
    };

    use super::*;

    #[test]
    fn a_headless_launch_takes_the_fallback_the_refusal_names() {
        let refusal = NotEntitled {
            fallback: Some("zeta".to_string()),
            ..denied(&["zeta", "alpha"])
        };
        let Some(Recovery::Headless { reference, .. }) = recover_refused(&refusal, false, false)
        else {
            panic!("a headless launch picks");
        };
        assert_eq!(reference.model(), "zeta", "not the first by name");
    }

    fn denied(entitled: &[&str]) -> NotEntitled {
        NotEntitled {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            entitled: entitled.iter().map(|m| (*m).to_string()).collect(),
            fallback: None,
        }
    }

    fn headless(refusal: &NotEntitled) -> (ModelRef, String) {
        match recover_refused(refusal, false, false) {
            Some(Recovery::Headless { reference, notice }) => (reference, notice),
            other => panic!("expected a headless recovery, got {other:?}"),
        }
    }

    /// The regression this whole item exists for: recovery used to pick from
    /// `available_models`, and with a cold cache (no models.dev index, no provider
    /// listing) that source knows only the session's own model — the refused one —
    /// so a real headless launch still exited 2. The entitled list recovers.
    #[test]
    fn a_cold_catalog_still_recovers() {
        let config = AgentConfig {
            model: "openai://gpt-4o".parse().unwrap(),
            ..Default::default()
        };
        let discovered = hrdr_agent::available_models(&config, Some("openai"));
        assert!(
            discovered
                .iter()
                .all(|r| r.provider == "openai" && r.model == "gpt-4o"),
            "the discovery source has nothing but the refused model: {discovered:?}"
        );

        let (pick, notice) = headless(&denied(&["gpt-5.5"]));
        assert_eq!(pick.to_string(), "openai://gpt-5.5");
        assert!(notice.contains("openai://gpt-5.5"), "{notice}");
    }

    /// The discovery catalog is at most enrichment: a model it lists — an image id,
    /// say, which the account is not entitled to run — is never the answer, even
    /// when it sorts first and the session is configured on it.
    #[test]
    fn a_discoverable_model_the_account_lacks_is_never_picked() {
        let mut providers = HashMap::new();
        providers.insert(
            "openai".to_string(),
            ProviderConfig {
                base_url: "https://api.openai.com/v1".to_string(),
                model: Some("dall-e-3".to_string()),
                ..Default::default()
            },
        );
        let config = AgentConfig {
            model: "openai://gpt-4o".parse().unwrap(),
            providers,
            ..Default::default()
        };
        let discovered = hrdr_agent::available_models(&config, Some("openai"));
        assert!(
            discovered.iter().any(|r| r.model == "dall-e-3"),
            "the discovery source offers the image model: {discovered:?}"
        );

        let (pick, _) = headless(&denied(&["gpt-5.5"]));
        assert_eq!(
            pick.to_string(),
            "openai://gpt-5.5",
            "the entitled list decides, not the catalog"
        );
    }

    /// Same account, same answer, whatever order the catalog answered in — and
    /// never the model that was just refused, even if the list names it.
    #[test]
    fn the_pick_is_deterministic_and_never_the_refused_model() {
        let (first, first_notice) = headless(&denied(&["gpt-5.5-codex", "gpt-5.5"]));
        let (second, second_notice) = headless(&denied(&["gpt-5.5", "gpt-5.5-codex"]));
        assert_eq!(first.to_string(), "openai://gpt-5.5");
        assert_eq!(first, second, "the same list in any order picks the same");
        assert!(first_notice.contains("openai://gpt-5.5"), "{first_notice}");
        assert!(
            second_notice.contains("openai://gpt-5.5"),
            "{second_notice}"
        );

        let (skips_refused, _) = headless(&denied(&["gpt-4o", "gpt-5.5"]));
        assert_eq!(
            skips_refused.to_string(),
            "openai://gpt-5.5",
            "a list naming the refused model still is not a candidate for it"
        );
    }

    /// An empty or whitespace slug cannot name a model. It is skipped, not turned
    /// into an identity by a panic; with nothing usable left there is no headless
    /// pick, while a person can still be asked (the picker's own rows are the
    /// catalog's, and the switch re-checks entitlement).
    #[test]
    fn a_malformed_entitlement_row_is_not_an_identity() {
        let (pick, _) = headless(&denied(&["", "   ", "gpt-5.5"]));
        assert_eq!(pick.to_string(), "openai://gpt-5.5");

        assert!(recover_refused(&denied(&["", " "]), false, false).is_none());
        assert!(matches!(
            recover_refused(&denied(&["", " "]), true, false),
            Some(Recovery::Ask { .. })
        ));
        // Only the refused model itself, or nothing at all: no recovery either way.
        assert!(recover_refused(&denied(&["gpt-4o"]), false, false).is_none());
        assert!(recover_refused(&denied(&["gpt-4o"]), true, false).is_none());
        assert!(recover_refused(&denied(&[]), false, false).is_none());
        assert!(recover_refused(&denied(&[]), true, false).is_none());
    }

    /// Interactive launch never chooses: it explains, names the identity that
    /// actually failed (it may have come from `--model`, `$HRDR_MODEL` or the
    /// last-used store — not necessarily "the configured default"), and hands the
    /// frontend the identity whose provider the picker opens on.
    #[test]
    fn an_interactive_refusal_asks_and_names_the_identity_that_failed() {
        match recover_refused(&denied(&["gpt-5.5"]), true, false) {
            Some(Recovery::Ask { refused, notice }) => {
                assert_eq!(refused.to_string(), "openai://gpt-4o");
                assert!(notice.contains("openai://gpt-4o"), "{notice}");
                assert!(notice.contains("not entitled"), "{notice}");
                assert!(notice.contains("pick a model"), "{notice}");
                assert!(
                    !notice.contains("configured default"),
                    "the identity that failed is named, not guessed: {notice}"
                );
            }
            other => panic!("interactive launch must ask, not substitute: {other:?}"),
        }
    }

    /// A deliberate identity — `--model`, or an agent profile carrying its own
    /// model — is never recovered from: the user named it.
    #[test]
    fn a_deliberate_identity_is_never_recovered() {
        assert!(recover_refused(&denied(&["gpt-5.5"]), true, true).is_none());
        assert!(recover_refused(&denied(&["gpt-5.5"]), false, true).is_none());
    }
}
