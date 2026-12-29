//! Command Code routes per model: Claude models are served only on the native
//! Anthropic Messages API (`/messages`), other models on `/chat/completions`.
//! This drives `Agent::adopt_resolved` (the single writer of the agent's
//! identity) and observes the client's derived backend through `token_target`.

extern crate hrdr_test_support;

use hrdr_agent::{
    Agent,
    AgentConfig,
    ModelRef,
};
use hrdr_llm::TokenTarget;

fn cfg(model: &str) -> AgentConfig {
    let mut cfg = AgentConfig {
        model: model.parse::<ModelRef>().expect("an identity"),
        api_key: Some("k".to_string()),
        subagents: false,
        memory: false,
        ..Default::default()
    };
    // `Agent::new` adopts whatever endpoint an earlier resolve produced.
    cfg.base_url = hrdr_agent::resolve(&cfg.model, &cfg, None)
        .expect("the identity resolves")
        .base_url()
        .to_string();
    cfg
}

#[test]
fn command_code_adopts_the_backend_for_its_model() {
    let mut agent = Agent::new(cfg("command-code://claude-sonnet-4-5")).expect("an agent");
    assert_eq!(
        agent.client().token_target(),
        TokenTarget::Anthropic,
        "base_url {}",
        agent.client().base_url()
    );

    // Same endpoint, model switch to a non-Claude Command Code model.
    agent
        .set_model_ref("command-code://gpt-5".parse::<ModelRef>().unwrap())
        .unwrap();
    assert_eq!(agent.client().token_target(), TokenTarget::OpenAi);

    // A provider switch resolves a different base_url and model; adopt_resolved
    // installs both, so the client follows the new endpoint's backend.
    agent
        .set_model_ref("openai://claude-sonnet-4-5".parse::<ModelRef>().unwrap())
        .unwrap();
    assert_eq!(agent.client().token_target(), TokenTarget::OpenAi);
    agent
        .set_model_ref("claude://claude-sonnet-4-5".parse::<ModelRef>().unwrap())
        .unwrap();
    assert_eq!(agent.client().token_target(), TokenTarget::Anthropic);
}
