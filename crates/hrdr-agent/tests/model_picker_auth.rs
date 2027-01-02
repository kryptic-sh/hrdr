//! The `/model` picker offers every provider the machine is set up for — a
//! subscription login counts, not only an API key.
//!
//! The picker gated built-in providers on an API *key* resolving. A ChatGPT
//! sign-in stores tokens and no key at all, so a machine signed in to it was
//! offered no `openai` models — unless ChatGPT happened to be the provider
//! already in use, which is added regardless. That is what made the selector
//! look like it only knew about the current provider.
//!
//! Its own test binary on purpose: this writes a sign-in into the sandboxed
//! `HOME`, which puts a keyless `openai` on the plan for every test that shares
//! it.

extern crate hrdr_test_support;

use hrdr_agent::{
    AgentConfig,
    model_choices,
};

/// A catalog with an `openai` entry, so a listed provider has models to show.
fn pin_catalog() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("models.json");
    std::fs::write(
        &path,
        r#"{"openai":{"name":"OpenAI","models":{"gpt-5":{"name":"GPT-5"}}}}"#,
    )
    .expect("the catalog is written");
    // SAFETY: single-threaded test binary, before the harness starts any thread.
    unsafe { std::env::set_var("HRDR_MODELS_PATH", &path) };
    dir
}

/// Save a signed-in ChatGPT account, as "Continue with ChatGPT" does.
fn sign_in() {
    let path = hrdr_agent::config_file_path().expect("a config path");
    let dir = path.parent().expect("a config directory");
    std::fs::create_dir_all(dir).expect("the config directory");
    let file = serde_json::json!({"version": 1, "active": "client", "accounts": {"client": {
        "sub": "subject", "email": null, "id_token": null, "tokens": {
            "access": "a", "refresh": "r", "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null,
            "scopes": ["chatgpt.tokens.use.direct"]}}}});
    std::fs::write(dir.join("chatgpt-auth.json"), file.to_string()).expect("the sign-in");
}

#[test]
fn a_subscription_login_puts_its_provider_in_the_picker() {
    let _catalog = pin_catalog();
    let cfg = AgentConfig::default();
    let providers = |rows: &[hrdr_agent::ModelChoice]| -> Vec<String> {
        let mut names: Vec<String> = rows.iter().map(|c| c.provider.clone()).collect();
        names.sort();
        names.dedup();
        names
    };

    // Nothing is set up for `openai`: no key in the environment, none stored.
    let before = providers(&model_choices(&cfg, None));
    assert!(
        !before.contains(&"openai".to_string()),
        "no credential, no rows: {before:?}"
    );

    sign_in();

    let after = model_choices(&cfg, None);
    assert!(
        providers(&after).contains(&"openai".to_string()),
        "a signed-in provider must be offered without being the active one: {:?}",
        providers(&after)
    );
    assert!(
        after
            .iter()
            .any(|c| c.provider == "openai" && c.model == "gpt-5"),
        "…with its catalog models, not a bare placeholder: {after:?}"
    );
    assert!(
        hrdr_agent::load_auth_tokens().is_empty(),
        "and it got there with no API key stored — the whole point"
    );
}
