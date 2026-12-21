use super::*;

// ---- config validation ----

/// …and the resolved value reaches the client that enforces it. The gate
/// reads it off the client, so a ceiling that stopped at the config struct
/// would refuse nothing at all.
#[test]
fn the_configured_attachment_cap_reaches_the_client() {
    let agent = Agent::new(AgentConfig {
        max_attachment_bytes: Some(1_234_567),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(agent.client().max_attachment_bytes(), Some(1_234_567));

    // Unset stays unset: the provider defaults, not a number hrdr invented.
    let agent = Agent::new(AgentConfig::default()).unwrap();
    assert_eq!(agent.client().max_attachment_bytes(), None);
}

// ---- apply_file ----

/// A `[[guardrails]]` entry with a typo in its regex used to be dropped with
/// `.ok()` and never mentioned again: the user reads their rule in
/// `config.toml`, `/guardrails` does not list it, and the command they meant
/// to block runs. Startup stays lenient — the session still comes up — but
/// the failure is on the notice channel and in `/guardrails`.
#[test]
fn an_invalid_user_guardrail_is_reported_rather_than_silently_dropped() {
    let cfg = AgentConfig {
        guardrails: vec![
            crate::GuardrailConfig {
                pattern: r"\brm\s+-rf\s+/tmp\b".to_string(),
                message: "not the shared tmp".to_string(),
            },
            crate::GuardrailConfig {
                pattern: r"[unclosed".to_string(),
                message: "never loads".to_string(),
            },
        ],
        ..Default::default()
    };
    let mut agent = Agent::new(cfg).unwrap();

    // The valid rule is live; the broken one blocks nothing.
    let rails = agent.ctx.guardrails.clone();
    assert_eq!(
        hrdr_tools::check_guardrails("rm -rf /tmp", &rails),
        Some("not the shared tmp")
    );

    let notices = agent.take_pending_notices();
    let notice = notices
        .iter()
        .find(|n| n.contains("[unclosed"))
        .unwrap_or_else(|| panic!("the rejected pattern must be named: {notices:?}"));
    assert!(notice.contains("NOT in effect"), "{notice}");
    assert!(
        notice.contains("[[guardrails]]"),
        "it says where to fix it: {notice}"
    );
    // And `/guardrails` lists it, marked as dead, rather than just omitting it.
    let specs = agent.guardrail_specs();
    let listed = specs
        .iter()
        .find(|(p, _)| p == "[unclosed")
        .unwrap_or_else(|| panic!("`/guardrails` must list the broken rule: {specs:?}"));
    assert!(listed.1.contains("NOT ACTIVE"), "{}", listed.1);
    // A config with only valid rules raises nothing.
    let mut clean = Agent::new(AgentConfig {
        guardrails: vec![crate::GuardrailConfig {
            pattern: r"\bnpm\s+publish\b".to_string(),
            message: "publishing is manual".to_string(),
        }],
        ..Default::default()
    })
    .unwrap();
    assert!(
        !clean
            .take_pending_notices()
            .iter()
            .any(|n| n.starts_with("guardrail:")),
        "a valid rule must not raise a notice"
    );
    assert!(
        clean
            .guardrail_specs()
            .iter()
            .all(|(_, m)| !m.contains("NOT ACTIVE"))
    );
}

// ---- is_transient / is_context_overflow (additional variants) ----
