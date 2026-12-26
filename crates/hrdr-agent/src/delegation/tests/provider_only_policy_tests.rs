use super::super::*;

use crate::model_ref::spec;

fn cfg_on(model: &str) -> AgentConfig {
    AgentConfig {
        model: model.parse().expect("a valid identity"),
        ..Default::default()
    }
}

/// A profile can name a provider and let the provider pick: `model = "mylocal://"`
/// takes the model IT declares. (No built-in declares a default model any more —
/// the merged `openai` included — so a `[providers.*]` entry carries the default.)
#[test]
fn a_profile_naming_a_provider_takes_its_declared_model() {
    let mut base = cfg_on("zen://kimi-k2");
    base.providers.insert(
        "mylocal".to_string(),
        ProviderConfig {
            base_url: "http://localhost:9099/v1".to_string(),
            model: Some("qwen3".to_string()),
            remote: Some(false),
            ..Default::default()
        },
    );
    let profile = SubagentProfile {
        name: "impl".to_string(),
        model: Some(spec("mylocal://")),
        description: None,
        prompt: Some("Implement.".to_string()),
        read_only: None,
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };
    let sub = config_for_agent_profile(&base, &profile).unwrap();
    assert_eq!(
        sub.model,
        "mylocal://qwen3".parse().unwrap(),
        "the provider's own declared model — never zen's kimi-k2"
    );
    assert_eq!(sub.base_url, "http://localhost:9099/v1", "and its endpoint");
    assert_eq!(sub.agent_prompt.as_deref(), Some("Implement."));

    // And `named_spec_ref` answers the same way for that provider.
    assert_eq!(
        named_spec_ref(&base, Some("mylocal://")).unwrap(),
        Some("mylocal://qwen3".parse().unwrap())
    );
}

/// …and a provider that declares NOTHING is an error, not a guess. `openai` has no
/// default model, so a profile naming it alone cannot be answered — and the strict
/// policy does not go looking in the interactive store for one.
#[test]
fn a_profile_naming_a_provider_with_no_default_is_an_error() {
    let base = cfg_on("zen://kimi-k2");
    let profile = SubagentProfile {
        name: "impl".to_string(),
        model: Some(spec("openai://")),
        description: None,
        prompt: None,
        read_only: None,
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };
    let err = config_for_agent_profile(&base, &profile)
        .unwrap_err()
        .to_string();
    assert!(err.contains("provider 'openai' needs a model"), "{err}");
    assert!(err.contains("openai://<model>"), "{err}");
    assert!(
        !err.contains("kimi-k2"),
        "the model of the provider being LEFT is never the answer: {err}"
    );
}

/// THE INVARIANT, pinned: the programmatic policy reads NO store.
///
/// `strict_spec_ref` — the one resolver behind `task` arguments, `[[subagent]]`
/// profiles and `agents/*.md` — answers a `provider://` from the provider's own
/// declaration or not at all. It is not merely that it *happens* not to consult
/// `last_model.json` today: it cannot, because it takes no store and
/// `ModelSpec::apply` refuses to answer this shape at all. The interactive chain
/// (`model_for_provider_in`) takes the store as an explicit parameter, and lives at
/// the CLI / `/login` / picker edges only.
///
/// Were the two merged, the same `task` call would run one model on a developer's
/// machine (whatever they last picked) and another in CI (nothing picked, ever).
#[test]
fn the_programmatic_policy_never_reads_the_last_used_store() {
    let cfg = cfg_on("zen://kimi-k2");
    let openai = ProviderName::new("openai");
    let resolved = cfg.resolve_provider("openai").unwrap();

    // A store that DOES remember a model on openai — the interactive chain uses it…
    let store = LastModels {
        last: None,
        by_provider: [("openai".to_string(), "gpt-5.1-codex".to_string())]
            .into_iter()
            .collect(),
    };
    assert_eq!(
        model_for_resolved_provider_in(&store, &openai, &resolved).unwrap(),
        "openai://gpt-5.1-codex".parse().unwrap(),
        "the interactive chain carries on with what you were using there"
    );

    // …and the programmatic one still errors, whatever that store says. Same
    // process, same store, same provider: only the POLICY differs.
    for spec in [
        named_spec_ref(&cfg, Some("openai://")).err(),
        apply_task_overrides(&mut cfg.clone(), &cfg, Some("openai://")).err(),
    ] {
        let err = spec.expect("the strict policy has no answer").to_string();
        assert!(err.contains("provider 'openai' needs a model"), "{err}");
        assert!(
            !err.contains("gpt-5.1-codex"),
            "a delegation must resolve the same in CI as on this machine: {err}"
        );
    }
}
