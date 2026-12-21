use super::*;

/// The `task` tool's ONE `model` argument, both shapes — the schema carries no
/// `provider` key at all any more.
#[tokio::test]
async fn the_task_tools_schema_has_one_model_arg_for_both_shapes() {
    let cfg = AgentConfig {
        model: "zen://kimi-k2".parse().unwrap(),
        ..Default::default()
    };
    let agent = Agent::new(cfg.clone()).unwrap();
    let def = agent
        .tools
        .defs()
        .into_iter()
        .find(|d| d.function.name == "agent")
        .expect("the agent tool is registered");
    let schema = def.function.parameters;
    let props = &schema["properties"];
    assert!(props.get("provider").is_none(), "the provider arg is gone");
    let desc = props["model"]["description"].as_str().unwrap();
    assert!(desc.contains("provider://model"), "{desc}");
    assert!(desc.contains("bare model id"), "{desc}");

    // And what the arg *does*, at both shapes: a bare id keeps the endpoint, a
    // URI moves it.
    let mut bare = cfg.clone();
    apply_task_overrides(&mut bare, &cfg, Some("grok-code")).unwrap();
    assert_eq!(bare.model, "zen://grok-code".parse().unwrap());
    assert_eq!(bare.base_url, cfg.base_url, "same provider, same endpoint");

    let mut uri = cfg.clone();
    apply_task_overrides(&mut uri, &cfg, Some("local://qwen3")).unwrap();
    assert_eq!(uri.model, "local://qwen3".parse().unwrap());
    assert_eq!(uri.base_url, DEFAULT_BASE_URL, "the endpoint moved with it");
}
