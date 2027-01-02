//! Launch checks: which model identity a run settles on, whether it may be run,
//! and what to do when it is refused.

use std::time::Duration;

use anyhow::Result;
use hrdr_agent::AgentConfig;

/// The identity this process runs on, from the sources that can name it.
///
/// `specs` are the `ModelSpec`s the sources named, **lowest precedence first**
/// (config.toml, `$HRDR_MODEL`, `--model`), each applied onto what the layer below
/// settled — so a bare model id always means "that model, on the provider already in
/// effect", whichever layer wrote it.
///
/// The provider in effect *before any of them* is the store's last-used identity: what
/// the user last switched to interactively (the `/model` picker, `/login`). That is the
/// launch fallback.
///
/// **THE INTERACTIVE POLICY** for a `provider://` spec (`hrdr --model 'openai://'`,
/// `model = "openai://"`) lives here too: [`hrdr_agent::model_for_provider_in`] — the
/// model you last used on THAT provider, else the one it declares, else an error naming
/// the fix. This is the launch edge, where "carry on with what I was using" is precisely
/// what the user means.
///
/// A delegation never gets this policy (see `strict_spec_ref` in `hrdr-agent`): a `task`
/// must resolve identically on every machine and in CI, so it reads no store — which is
/// why `ModelSpec::apply` refuses to answer for `ProviderOnly` at all, and each caller
/// has to say which policy it wants.
pub(super) fn settle_identity(
    store: &hrdr_agent::LastModels,
    specs: &[hrdr_agent::ModelSpec],
    config: &AgentConfig,
) -> Result<hrdr_agent::ModelRef> {
    let mut identity = store.last.clone().unwrap_or_else(|| {
        hrdr_agent::DEFAULT_MODEL_REF
            .parse()
            .expect("a valid default identity")
    });
    for spec in specs {
        identity = match spec.apply(&identity) {
            Some(r) => r,
            // `provider://` — the interactive chain answers, or nobody does.
            None => {
                let provider = spec.provider().expect("ProviderOnly names a provider");
                hrdr_agent::model_for_provider_in(store, provider, config)?
            }
        };
    }
    Ok(identity)
}

/// The startup gate: **refuse what we KNOW is wrong, warn about what looks wrong.**
///
/// Two questions, asked of the settled identity, in the order they can be
/// answered:
///
/// 1. **Is the model real?** ([`hrdr_agent::validate_identity`], then
///    [`hrdr_agent::confirm_identity`]) — the ChatGPT account catalog is the account's
///    own entitlement list, and the only thing allowed to refuse. A *cached* copy of
///    it may only prove PRESENCE (an entitlement list grows, so a stale absence proves
///    nothing) — so an absence is confirmed against a freshly fetched list before
///    anyone is refused, and a fetch that fails warns instead of blocking. models.dev
///    lags every release, so its silence is only ever a warning. Network-free unless
///    hrdr is about to refuse.
/// 2. **Does `default` still mean anything here?**
///    ([`hrdr_agent::validate_placeholder_model`]) — it is a placeholder for "whatever
///    you are serving", true only of a server with nothing to name. This is the one
///    question that needs the wire, and it is asked only when the model IS `default`,
///    so no other run pays for it. A failed probe FAILS OPEN: refusing a session over
///    a network blip would be hostile, and the unreachable-endpoint warning covers it.
///
/// `Err` is classified ([`StartupFailure`]): the ChatGPT entitlement refusal may be
/// recovered from by launch — ask interactively, or pick deterministically when
/// headless, and `hrdr models` only warns — while everything else exits non-zero.
/// Warnings go to stderr, as the missing-key notice already does.
///
/// `listing` is `hrdr models` — the command whose entire job is to answer "what may I
/// name?". Refusing it for not having named one would be a closed loop, so it is
/// exempt from (2) alone; the identity checks still run, and a refusal among them is
/// a warning here rather than an exit (see [`plan_startup_failure`]).
pub(super) async fn startup_checks(
    config: &AgentConfig,
    listing: bool,
) -> Result<(), StartupFailure> {
    // Apply the auth-derived endpoint switch (reads the stored OAuth
    // credentials) so a keyless built-in `openai` with a stored OAuth
    // credential validates and probes against the Codex endpoint — not
    // `api.openai.com`, which would spuriously warn "no credential" and probe
    // the wrong host.
    let resolved = hrdr_agent::oauth_derived(hrdr_agent::ResolvedModel::from_config(config));
    let verdict = hrdr_agent::validate_identity(&resolved, config);
    // Whatever the NETWORK-FREE pass already knew, `Agent::new` re-derives and shows
    // in the session itself (a stderr line is invisible under a TUI). Print only what
    // the confirmation step adds on top of it, so the two don't say the same thing
    // twice; `confirm_identity` passes a `Known` verdict straight through, so this is
    // exactly the set the agent will surface.
    let already_known = match &verdict {
        hrdr_agent::Identity::Known(w) => w.clone(),
        hrdr_agent::Identity::Unconfirmed(_) => Vec::new(),
    };
    for w in hrdr_agent::confirm_identity(verdict)
        .await
        .map_err(StartupFailure::classify)?
    {
        if !already_known.contains(&w) {
            eprintln!("{w}");
        }
    }
    if !listing
        && !resolved.is_acp()
        && !resolved.is_chatgpt_plan()
        && resolved.reference().model() == hrdr_agent::PLACEHOLDER_MODEL
    {
        let probe = hrdr_llm::Client::new(
            resolved.base_url().to_string(),
            resolved.api_key().map(str::to_string),
            hrdr_agent::PLACEHOLDER_MODEL.to_string(),
        );
        // Same 3s budget as the context-window probe: a firewall-DROPped endpoint
        // must not hold startup open, and a timeout is simply "we cannot know".
        let advertised = tokio::time::timeout(Duration::from_secs(3), probe.list_models())
            .await
            .ok()
            .and_then(Result::ok);
        hrdr_agent::validate_placeholder_model(resolved.reference(), advertised.as_deref())
            .map_err(StartupFailure::Other)?;
    }
    Ok(())
}

/// Why [`startup_checks`] refused to start, split by what launch may do next.
pub(super) enum StartupFailure {
    /// The ChatGPT entitlement refusal ([`hrdr_agent::NotEntitled`]) — the one
    /// failure [`hrdr_agent::confirm_identity`] produces today, and the one a stale
    /// launch identity produces. Carried typed, so recovery never has to match
    /// message text. A revoked key or a model-level `403` on any other provider is
    /// NOT detected here (see `docs/providers.md#startup-identity-checks`).
    Access(hrdr_agent::NotEntitled),
    /// A transient, placeholder, or unknown failure — keep today's fatal exit.
    Other(anyhow::Error),
}

impl StartupFailure {
    /// Classify a confirmation error: the entitlement refusal is the typed
    /// [`hrdr_agent::NotEntitled`]; everything else stays fatal.
    fn classify(error: anyhow::Error) -> Self {
        match error.downcast::<hrdr_agent::NotEntitled>() {
            Ok(denied) => Self::Access(denied),
            Err(other) => Self::Other(other),
        }
    }
}

/// What launch does after [`startup_checks`] fails.
#[derive(Debug)]
pub(super) enum StartupPlan {
    /// `hrdr models`: say what is wrong and keep going. The listing exists to help
    /// someone PICK a model, so refusing it for having named a stale one is the
    /// closed loop it was already exempted from; it substitutes nothing, so the
    /// list it prints is exactly the one it would have printed.
    Warn(String),
    /// Someone is at the keyboard: explain, then open the picker on the refused
    /// provider. `refused` is the identity that was refused, so the TUI can tell
    /// whether the session still runs it.
    Ask {
        refused: hrdr_agent::ModelRef,
        notice: String,
    },
    /// Nobody can answer: continue deterministically on `reference`, and say so.
    Headless {
        reference: hrdr_agent::ModelRef,
        notice: String,
    },
    /// Nothing safe to do: print it and exit non-zero.
    Exit(anyhow::Error),
}

/// The decision [`startup_checks`]' failure leads to — pure, so the table is
/// testable without a terminal, a network, or process exit.
pub(super) fn plan_startup_failure(
    failure: StartupFailure,
    listing: bool,
    interactive: bool,
    deliberate: bool,
) -> StartupPlan {
    let denied = match failure {
        StartupFailure::Access(denied) => denied,
        // A transient or placeholder failure is not "you picked a model you cannot
        // run", and recovery has nothing to offer: keep today's fatal exit.
        StartupFailure::Other(e) => return StartupPlan::Exit(e),
    };
    if listing {
        // A CLI listing has no `/model` command: name what was refused and how to
        // change it from here (`hrdr models` itself is the picker).
        return StartupPlan::Warn(format!(
            "model '{}://{}' is not entitled on this account — pass --model, or set `model` in the config file",
            denied.provider, denied.model
        ));
    }
    match hrdr_app::recover_refused(&denied, interactive, deliberate) {
        Some(hrdr_app::Recovery::Ask { refused, notice }) => StartupPlan::Ask { refused, notice },
        Some(hrdr_app::Recovery::Headless { reference, notice }) => {
            StartupPlan::Headless { reference, notice }
        }
        None => StartupPlan::Exit(denied.into()),
    }
}

#[cfg(test)]
mod refused_model_tests {
    use super::*;

    fn denied() -> hrdr_agent::NotEntitled {
        hrdr_agent::NotEntitled {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            entitled: vec!["gpt-5.5".to_string(), "gpt-5.5-codex".to_string()],
            fallback: None,
        }
    }

    /// The typed split: a fresh entitlement refusal is the access failure launch
    /// may recover from; anything else (a transient fetch failure never reaches
    /// here — it warns and carries on) stays fatal.
    #[test]
    fn classification_splits_access_from_other() {
        assert!(matches!(
            StartupFailure::classify(denied().into()),
            StartupFailure::Access(d) if d.model == "gpt-4o"
        ));
        assert!(matches!(
            StartupFailure::classify(anyhow::anyhow!("connection reset")),
            StartupFailure::Other(_)
        ));
    }

    /// `hrdr models` warns instead of refusing: it exists to answer "what may I
    /// name?", and exiting for having named a model it can tell you about is the
    /// closed loop this exemption exists to break. Nothing is substituted, so the
    /// printed list is untouched.
    #[test]
    fn the_models_listing_warns_instead_of_refusing() {
        match plan_startup_failure(StartupFailure::Access(denied()), true, false, false) {
            StartupPlan::Warn(notice) => {
                assert!(notice.contains("gpt-4o"), "names it: {notice}");
                assert!(notice.contains("openai://gpt-4o"), "names them: {notice}");
                assert!(notice.contains("not entitled"), "and why: {notice}");
                assert!(notice.contains("--model"), "and how to fix it: {notice}");
                assert!(
                    !notice.contains("/model"),
                    "a CLI listing must not point at a TUI command: {notice}"
                );
            }
            other => panic!("a listing must warn, not choose or exit: {other:?}"),
        }
        // A failure a listing cannot describe is still fatal, as before.
        assert!(matches!(
            plan_startup_failure(
                StartupFailure::Other(anyhow::anyhow!("boom")),
                true,
                false,
                false
            ),
            StartupPlan::Exit(_)
        ));
    }

    /// With a person at the keyboard the plan is a question, not a choice, and it
    /// carries the identity that failed so nothing later acts on a launch default
    /// the session has since left.
    #[test]
    fn an_interactive_refusal_asks_on_the_identity_that_failed() {
        match plan_startup_failure(StartupFailure::Access(denied()), false, true, false) {
            StartupPlan::Ask { refused, notice } => {
                assert_eq!(refused.to_string(), "openai://gpt-4o");
                assert!(notice.contains("openai://gpt-4o"), "{notice}");
                assert!(notice.contains("pick a model"), "{notice}");
            }
            other => panic!("expected the picker: {other:?}"),
        }
    }

    /// Headless launch recovers deterministically, and only a deliberate identity
    /// or an empty entitlement list keeps the fatal error.
    #[test]
    fn a_headless_refusal_continues_on_the_first_entitled_model() {
        match plan_startup_failure(StartupFailure::Access(denied()), false, false, false) {
            StartupPlan::Headless { reference, notice } => {
                assert_eq!(reference.to_string(), "openai://gpt-5.5");
                assert!(notice.contains("openai://gpt-5.5"), "{notice}");
            }
            other => panic!("expected a deterministic pick: {other:?}"),
        }
        assert!(matches!(
            plan_startup_failure(StartupFailure::Access(denied()), false, false, true),
            StartupPlan::Exit(_)
        ));
        let only_refused = hrdr_agent::NotEntitled {
            entitled: vec!["gpt-4o".to_string()],
            ..denied()
        };
        assert!(matches!(
            plan_startup_failure(StartupFailure::Access(only_refused), false, false, false),
            StartupPlan::Exit(_)
        ));
    }
}
