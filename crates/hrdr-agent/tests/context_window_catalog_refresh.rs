//! **A resolved identity's window follows the catalog.** A [`ResolvedModel`] made
//! while the models.dev catalog was not cached yet (it is warmed in the background
//! at startup) answers with the catalog's window once the catalog lands, on its
//! own and on the agent that adopted it: a catalog miss is not latched as the
//! agent's answer, so the next round's derivation picks the window up.
//!
//! Its own integration binary because it pins the catalog with a process-global env
//! var (`HRDR_MODELS_PATH`), which would race the library's unit tests — several of
//! which read the same catalog. One test, not several, for the same reason: cargo runs
//! a binary's tests on parallel threads.

// This is its own test binary: it does NOT get the library's `#[cfg(test)]` code, so it
// links the sandbox ctor itself. Without this line the test would run against the
// developer's real `$HOME`. Every `tests/*.rs` in the workspace carries it, and
// `every_test_binary_is_sandboxed` fails the build for one that does not.
extern crate hrdr_test_support;

use hrdr_agent::{
    Agent,
    AgentConfig,
    ModelRef,
    ResolvedModel,
    resolve,
};

/// The window the pinned catalog gives the model under test.
const CATALOG_WINDOW: u32 = 1_000_000;

#[test]
fn a_catalog_that_lands_later_reaches_the_resolved_model_and_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("api.json");
    // SAFETY: this binary runs only this test, and nothing else writes these. The dead
    // fetch address means an ignored pin fails the test instead of silently reaching
    // the real models.dev.
    unsafe {
        std::env::set_var("HRDR_MODELS_PATH", &path);
        std::env::set_var("HRDR_MODELS_URL", "http://127.0.0.1:1");
    }
    let reference: ModelRef = "go://deepseek-v4.1-flash".parse().unwrap();
    let cfg = AgentConfig {
        model: reference.clone(),
        api_key: Some("k".to_string()),
        subagents: false,
        memory: false,
        ..Default::default()
    };

    // Resolved while the catalog is not there yet: nothing to derive a window from.
    let resolved: ResolvedModel = resolve(&reference, &cfg, None).unwrap();
    assert_eq!(resolved.context_window(), None);
    let mut agent = Agent::new(cfg).unwrap();
    assert_eq!(agent.resolved().context_window(), None);
    // A round runs the derivation and finds nothing to adopt yet.
    agent.ensure_context_window_for_test();
    assert_eq!(agent.context_window(), None);

    // The catalog lands.
    std::fs::write(
        &path,
        format!(
            r#"{{"opencode-go": {{"models": {{
                 "deepseek-v4.1-flash": {{"limit": {{"context": {CATALOG_WINDOW}}}}}
               }}}}}}"#
        ),
    )
    .unwrap();
    assert_eq!(
        resolved.context_window(),
        Some(CATALOG_WINDOW),
        "the resolved identity reads the catalog that is there now"
    );
    assert_eq!(
        agent.resolved().context_window(),
        Some(CATALOG_WINDOW),
        "and so does the agent that adopted it"
    );
    agent.ensure_context_window_for_test();
    assert_eq!(
        agent.context_window(),
        Some(CATALOG_WINDOW),
        "the next round adopts it, so auto-compaction has a threshold"
    );
}
