use super::*;

fn birth_capable_config(dir: &std::path::Path) -> AgentConfig {
    AgentConfig {
        cwd: dir.to_path_buf(),
        rebirth: true,
        ..Default::default()
    }
}

#[test]
fn rebirth_tool_registered_only_for_a_capable_main_agent() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = birth_capable_config(dir.path());

    let main_agent = Agent::new(cfg.clone()).unwrap();
    assert!(
        main_agent.tools().iter().any(|(name, _)| name == "rebirth"),
        "a main agent with the frontend capability must register `rebirth`"
    );

    // Headless `hrdr run`, `hrdr mcp` and `hrdr acp` never set the capability,
    // so the default main agent has no `rebirth` tool.
    let headless = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert!(
        !headless.tools().iter().any(|(name, _)| name == "rebirth"),
        "a main agent without the capability must not register `rebirth`"
    );

    // The capability is inherited by sub-agent configs, but `!delegated` must
    // keep the tool out of every sub-agent.
    let sub_cfg = subagent_base_config(&cfg);
    assert!(
        sub_cfg.rebirth,
        "sanity: sub config keeps the capability flag"
    );
    let sub_agent = Agent::new(sub_cfg).unwrap();
    assert!(
        !sub_agent.tools().iter().any(|(name, _)| name == "rebirth"),
        "a delegated sub-agent must never register `rebirth`"
    );
}

#[test]
fn set_rebirth_hook_attaches_and_clears_agent_and_registry_hook() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = birth_capable_config(dir.path());
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.ctx.rebirth.is_none());

    let (hook, _rx) = hrdr_tools::RebirthHook::channel();
    agent.set_rebirth_hook(Some(hook.clone()));
    assert!(agent.ctx.rebirth.is_some());
    agent.set_rebirth_hook(None);
    assert!(agent.ctx.rebirth.is_none());

    let registry = AgentRegistry::new();
    assert!(registry.rebirth_hook().is_none());
    registry.set_rebirth_hook(Some(hook));
    assert!(registry.rebirth_hook().is_some());
    registry.set_rebirth_hook(None);
    assert!(registry.rebirth_hook().is_none());
}

#[tokio::test]
async fn registered_rebirth_tool_without_hook_refuses_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = birth_capable_config(dir.path());
    let agent = Agent::new(cfg).unwrap();
    let def = agent
        .tools
        .defs()
        .into_iter()
        .find(|d| d.function.name == "rebirth")
        .expect("rebirth tool registered");
    assert_eq!(
        def.function.parameters["properties"]["note"]["default"],
        hrdr_tools::DEFAULT_REBIRTH_NOTE
    );

    let err = hrdr_tools::RebirthTool
        .execute(serde_json::json!({}), &agent.ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no interactive frontend"), "{err}");
}
