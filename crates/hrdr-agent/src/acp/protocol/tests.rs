use super::*;
use serde_json::json;

/// The cost a `usage_update` carries, or `None` for one that is not a
/// usable cost; the update's context size survives either way.
fn update_cost(cost: serde_json::Value) -> Option<AcpCost> {
    let update: SessionUpdate = serde_json::from_value(serde_json::json!({
        "sessionUpdate": "usage_update",
        "used": 10,
        "size": 100,
        "cost": cost,
    }))
    .expect("a bad cost does not fail the update");
    let SessionUpdate::UsageUpdate { used, cost, .. } = update else {
        panic!("a usage_update");
    };
    assert_eq!(used, Some(10), "the context size survives");
    cost
}

#[test]
fn a_usage_update_cost_is_read_when_it_is_a_usable_cost() {
    assert_eq!(
        update_cost(serde_json::json!({ "amount": 0.25, "currency": "USD" })),
        Some(AcpCost {
            amount: 0.25,
            currency: "USD".to_string()
        })
    );
    assert_eq!(
        update_cost(serde_json::json!({ "amount": 0.0, "currency": "EUR" })),
        Some(AcpCost {
            amount: 0.0,
            currency: "EUR".to_string()
        }),
        "a zero cost is a cost"
    );
}

#[test]
fn a_usage_update_cost_that_is_not_usable_reads_as_none() {
    for bad in [
        serde_json::json!({ "amount": -0.5, "currency": "USD" }),
        // JSON has no non-finite number: one arrives as `null` or a string.
        serde_json::json!({ "amount": f64::INFINITY, "currency": "USD" }),
        serde_json::json!({ "amount": "NaN", "currency": "USD" }),
        serde_json::json!({ "amount": 1.0, "currency": "" }),
        serde_json::json!({ "amount": 1.0, "currency": "  " }),
        serde_json::json!({ "amount": 1.0 }),
        serde_json::json!("1.00 USD"),
        serde_json::Value::Null,
    ] {
        assert_eq!(update_cost(bad.clone()), None, "{bad}");
    }
}

#[test]
fn session_results_extract_acp_tier_from_string_or_object_meta() {
    let string_new: SessionNewResult = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "_meta": {
            "antigravity": {
                "tier": " Ultra "
            }
        }
    }))
    .expect("deserialize SessionNewResult with string tier");
    assert_eq!(string_new.acp_tier().as_deref(), Some("Ultra"));

    let object_name_new: SessionNewResult = serde_json::from_value(json!({
        "sessionId": "sess-2",
        "_meta": {
            "antigravity": {
                "tier": {
                    "id": "g1-pro-tier",
                    "name": "Google AI Pro"
                }
            }
        }
    }))
    .expect("deserialize SessionNewResult with object tier");
    assert_eq!(object_name_new.acp_tier().as_deref(), Some("Google AI Pro"));

    let object_id_load: SessionLoadResult = serde_json::from_value(json!({
        "_meta": {
            "antigravity": {
                "tier": {
                    "name": "   ",
                    "id": "g1-ultra-tier"
                }
            }
        }
    }))
    .expect("deserialize SessionLoadResult with id fallback");
    assert_eq!(object_id_load.acp_tier().as_deref(), Some("g1-ultra-tier"));

    let missing: SessionLoadResult =
        serde_json::from_value(json!({})).expect("deserialize empty SessionLoadResult");
    assert_eq!(missing.acp_tier(), None);

    let blank: SessionNewResult = serde_json::from_value(json!({
        "sessionId": "sess-3",
        "_meta": {
            "antigravity": {
                "tier": "   "
            }
        }
    }))
    .expect("deserialize blank tier");
    assert_eq!(blank.acp_tier(), None);
}

#[test]
fn an_auth_kind_maps_to_how_the_agent_bills() {
    assert_eq!(
        AcpBilling::from_auth_kind(" account "),
        Some(AcpBilling::Subscription)
    );
    for kind in ["api_key", "external", "gateway"] {
        assert_eq!(
            AcpBilling::from_auth_kind(kind),
            Some(AcpBilling::Metered),
            "{kind}"
        );
    }
    for kind in ["none", "", "  ", "_vendor_kind"] {
        assert_eq!(AcpBilling::from_auth_kind(kind), None, "{kind}");
    }
}

#[test]
fn auth_status_payloads_report_billing_from_the_extension_or_active_account() {
    assert_eq!(
        AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": "account" } })),
        Some(AcpBilling::Subscription)
    );
    for kind in ["api_key", "external", "gateway"] {
        assert_eq!(
            AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": kind } })),
            Some(AcpBilling::Metered),
            "{kind}"
        );
    }
    let claude_reply = |kind: &str, active: bool| {
        json!({
            "state": "authenticated",
            "accounts": [{
                "label": "Claude Max",
                "active": active,
                "_meta": { "claudeCode": { "kind": kind } }
            }]
        })
    };
    assert_eq!(
        AcpBilling::from_auth_status(&claude_reply("account", true)),
        Some(AcpBilling::Subscription)
    );
    assert_eq!(
        AcpBilling::from_auth_status(&claude_reply("api_key", true)),
        Some(AcpBilling::Metered)
    );
    assert_eq!(
        AcpBilling::from_auth_status(&claude_reply("account", false)),
        None,
        "an inactive account is not in effect"
    );
    assert_eq!(
        AcpBilling::from_auth_status(&json!({ "state": "unauthenticated" })),
        None
    );
    assert_eq!(
        AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": "none" } })),
        None
    );
    assert_eq!(
        AcpBilling::from_auth_status(&json!({
            "state": "authenticated",
            "accounts": [{ "label": "OpenAI API key", "active": true }]
        })),
        None,
        "an account without a vendor kind reports no billing"
    );
}

#[test]
fn effective_billing_prefers_configured_then_detected_then_default() {
    let spec = |billing, billing_configured| AcpServerSpec {
        name: "probe".to_string(),
        command: "probe".to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        billing,
        billing_configured,
        reports_cost: true,
        auth_methods: Vec::new(),
    };
    assert_eq!(
        spec(AcpBilling::Metered, true).effective_billing(Some(AcpBilling::Subscription)),
        (AcpBilling::Metered, AcpBillingSource::Configured),
        "config billing always wins"
    );
    assert_eq!(
        spec(AcpBilling::Subscription, false).effective_billing(Some(AcpBilling::Metered)),
        (AcpBilling::Metered, AcpBillingSource::Detected),
        "the agent's auth kind replaces an unset billing"
    );
    assert_eq!(
        spec(AcpBilling::Subscription, false).effective_billing(None),
        (AcpBilling::Subscription, AcpBillingSource::Default),
        "the preset default applies when nothing is detected"
    );
}

#[test]
fn initialize_result_detects_the_auth_status_capability() {
    let caps = |v: Value| InitializeResult {
        agent_capabilities: v,
        ..Default::default()
    };
    assert!(!InitializeResult::default().supports_auth_status());
    assert!(!caps(json!({ "auth": {} })).supports_auth_status());
    assert!(!caps(json!({ "auth": { "status": null } })).supports_auth_status());
    assert!(!caps(json!({ "auth": { "status": false } })).supports_auth_status());
    assert!(caps(json!({ "auth": { "status": {} } })).supports_auth_status());
}

#[test]
fn session_load_and_resume_params_carry_meta_only_when_present() {
    let meta = json!({
        "antigravity": { "systemPrompt": { "append": "use hrdr tools" } }
    });
    let load = serde_json::to_value(SessionLoadParams {
        session_id: "sess-1".to_string(),
        cwd: "/tmp/project".to_string(),
        mcp_servers: Vec::new(),
        meta: Some(meta.clone()),
    })
    .expect("serialize SessionLoadParams");
    assert_eq!(load["_meta"], meta);
    assert!(load.get("meta").is_none());

    let resume = serde_json::to_value(SessionResumeParams {
        session_id: "sess-1".to_string(),
        cwd: "/tmp/project".to_string(),
        mcp_servers: Vec::new(),
        meta: Some(meta.clone()),
    })
    .expect("serialize SessionResumeParams");
    assert_eq!(resume["_meta"], meta);
    assert!(resume.get("meta").is_none());

    let without = serde_json::to_value(SessionLoadParams {
        session_id: "sess-1".to_string(),
        cwd: "/tmp/project".to_string(),
        mcp_servers: Vec::new(),
        meta: None,
    })
    .expect("serialize SessionLoadParams without meta");
    assert!(
        without.get("_meta").is_none(),
        "a session without meta omits the key: {without}"
    );

    let resume_without = serde_json::to_value(SessionResumeParams {
        session_id: "sess-1".to_string(),
        cwd: "/tmp/project".to_string(),
        mcp_servers: Vec::new(),
        meta: None,
    })
    .expect("serialize SessionResumeParams without meta");
    assert!(
        resume_without.get("_meta").is_none(),
        "a resume without meta omits the key: {resume_without}"
    );
}

#[test]
fn initialize_result_detects_image_prompt_support() {
    let caps = |v: Value| InitializeResult {
        agent_capabilities: v,
        ..Default::default()
    };
    assert!(InitializeResult::default().supports_image_prompt());
    assert!(caps(json!({})).supports_image_prompt());
    assert!(caps(json!({ "promptCapabilities": {} })).supports_image_prompt());
    assert!(caps(json!({ "promptCapabilities": { "image": true } })).supports_image_prompt());
    assert!(
        caps(json!({ "promptCapabilities": { "image": null } })).supports_image_prompt(),
        "an agent that omits the flag keeps receiving images"
    );
    assert!(!caps(json!({ "promptCapabilities": { "image": false } })).supports_image_prompt());
}

#[test]
fn parsed_auth_methods_keeps_valid_entries_and_defaults_blank_names() {
    let init = InitializeResult {
        auth_methods: vec![
            json!({
                "id": " oauth ",
                "name": " Google login ",
                "description": " Sign in with your Google account ",
                "_meta": { "vendor": { "tier": "free" } }
            }),
            json!({ "id": "api-key", "name": "   " }),
            json!({ "id": "no-name" }),
            json!({ "id": "   ", "name": "Blank id" }),
            json!({ "name": "Missing id" }),
            json!("not-an-object"),
        ],
        ..Default::default()
    };
    assert_eq!(
        init.parsed_auth_methods(),
        vec![
            AcpAuthMethod {
                id: "oauth".to_string(),
                name: "Google login".to_string(),
                description: Some("Sign in with your Google account".to_string()),
                meta: Some(json!({ "vendor": { "tier": "free" } })),
            },
            AcpAuthMethod {
                id: "api-key".to_string(),
                name: "api-key".to_string(),
                description: None,
                meta: None,
            },
            AcpAuthMethod {
                id: "no-name".to_string(),
                name: "no-name".to_string(),
                description: None,
                meta: None,
            },
        ]
    );
    assert_eq!(
        init.auth_methods.len(),
        6,
        "the raw auth_methods stay available for vendor extensions"
    );
}

#[test]
fn authenticate_params_serialize_the_method_id_as_camel_case() {
    let params = serde_json::to_value(AuthenticateParams {
        method_id: "oauth".to_string(),
        meta: None,
    })
    .expect("serialize AuthenticateParams");
    assert_eq!(
        params,
        json!({ "methodId": "oauth" }),
        "no meta is sent when none is set"
    );
}

#[test]
fn authenticate_params_serialize_the_headless_meta() {
    let params = serde_json::to_value(AuthenticateParams {
        method_id: "xai.api_key".to_string(),
        meta: Some(json!({ "headless": true })),
    })
    .expect("serialize AuthenticateParams");
    assert_eq!(
        params,
        json!({ "methodId": "xai.api_key", "_meta": { "headless": true } })
    );
}

#[test]
fn auth_required_error_names_the_provider_message_and_methods() {
    let with_methods = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: "Authentication required".to_string(),
        methods: vec![
            AcpAuthMethod {
                id: "oauth".to_string(),
                name: "Google login".to_string(),
                ..Default::default()
            },
            AcpAuthMethod {
                id: "api-key".to_string(),
                name: "api-key".to_string(),
                ..Default::default()
            },
        ],
    };
    assert_eq!(
        with_methods.to_string(),
        "ACP provider 'agy' requires authentication: Authentication required — available auth methods: Google login (oauth), api-key"
    );

    let without_methods = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: "Authentication required".to_string(),
        methods: Vec::new(),
    };
    assert_eq!(
        without_methods.to_string(),
        "ACP provider 'agy' requires authentication: Authentication required"
    );

    let blank_message = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: "   ".to_string(),
        methods: Vec::new(),
    };
    assert_eq!(
        blank_message.to_string(),
        "ACP provider 'agy' requires authentication"
    );
}

#[test]
fn only_a_refused_claude_plan_login_is_told_to_use_an_api_key() {
    let spec = crate::acp::builtin_acp_preset("claude-acp").expect("claude-acp preset");
    let refusal = |data: Option<Value>| {
        acp_auth_required_error(
            &spec,
            &[],
            AcpError::Rpc(JsonRpcError {
                code: ACP_AUTH_REQUIRED_CODE,
                message: "Refused.".to_string(),
                data,
            }),
        )
        .to_string()
    };
    assert_eq!(
        refusal(Some(
            json!({ "reason": "claude_subscription_not_supported" })
        )),
        "ACP provider 'claude-acp' requires authentication: Refused. Set ANTHROPIC_API_KEY and \
         restart hrdr, or sign in to Claude Code with an Anthropic Console account."
    );
    for data in [
        None,
        Some(json!("claude_subscription_not_supported")),
        Some(json!({ "reason": "other" })),
    ] {
        assert_eq!(
            refusal(data.clone()),
            "ACP provider 'claude-acp' requires authentication: Refused.",
            "{data:?}"
        );
    }
}

#[test]
fn auth_required_error_sanitizes_provider_message_and_method_labels() {
    let err = AcpError::AuthRequired {
        provider: "agy\u{200b}".to_string(),
        message: "login \u{200b}now\nsecond line".to_string(),
        methods: vec![AcpAuthMethod {
            id: "oauth\u{200b}".to_string(),
            name: "\u{202e}Google".to_string(),
            ..Default::default()
        }],
    };
    assert_eq!(
        err.to_string(),
        "ACP provider 'agy' requires authentication: login now second line — available auth methods: Google (oauth)"
    );
}

#[test]
fn auth_required_error_labels_a_method_without_a_name_by_its_id() {
    let err = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: "Authentication required".to_string(),
        methods: vec![AcpAuthMethod {
            id: "oauth".to_string(),
            name: String::new(),
            ..Default::default()
        }],
    };
    assert_eq!(
        err.to_string(),
        "ACP provider 'agy' requires authentication: Authentication required — available auth methods: oauth"
    );
}

#[test]
fn auth_required_error_skips_methods_whose_sanitized_id_is_empty() {
    let err = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: "Authentication required".to_string(),
        methods: vec![
            AcpAuthMethod {
                id: "\u{200b} ".to_string(),
                name: "Invisible".to_string(),
                ..Default::default()
            },
            AcpAuthMethod {
                id: "oauth".to_string(),
                name: "Google login".to_string(),
                ..Default::default()
            },
        ],
    };
    assert_eq!(
        err.to_string(),
        "ACP provider 'agy' requires authentication: Authentication required — available auth methods: Google login (oauth)"
    );

    let only_invisible = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: String::new(),
        methods: vec![AcpAuthMethod {
            id: "\u{200b}".to_string(),
            name: "Invisible".to_string(),
            ..Default::default()
        }],
    };
    assert_eq!(
        only_invisible.to_string(),
        "ACP provider 'agy' requires authentication"
    );
}

#[test]
fn auth_required_error_keeps_a_long_multi_line_message_intact() {
    let url = "https://accounts.example.com/oauth/authorize?client_id=hrdr-agent-bridge\
               &redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcallback&scope=session%20offline_access";
    assert!(
        url.chars().count() > hrdr_tools::DISPLAY_LABEL_MAX_CHARS,
        "the message must exceed the display label cap to prove it is not truncated"
    );
    let err = AcpError::AuthRequired {
        provider: "agy".to_string(),
        message: format!("Sign in at\n{url}\nor run `agy login`\r\n\u{200b}then retry"),
        methods: Vec::new(),
    };
    assert_eq!(
        err.to_string(),
        format!(
            "ACP provider 'agy' requires authentication: Sign in at {url} or run `agy login` then retry"
        )
    );
}

fn config_option(
    id: &str,
    category: &str,
    current_value: Option<&str>,
    options: Vec<Value>,
) -> AcpConfigOption {
    AcpConfigOption {
        id: id.to_string(),
        name: id.to_string(),
        category: Some(category.to_string()),
        current_value: current_value.map(str::to_string),
        options,
        ..Default::default()
    }
}

#[test]
fn parsed_values_flattens_flat_and_grouped_options() {
    let option: AcpConfigOption = serde_json::from_value(json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "currentValue": "m-2",
        "options": [
            { "value": "m-1", "name": "Model 1", "description": " First " },
            { "value": " m-2 ", "name": "  " },
            { "value": "   ", "name": "Blank value" },
            {
                "group": "Pro",
                "name": "Pro models",
                "options": [
                    { "value": "m-3", "name": "Model 3" },
                    { "value": "", "name": "Skipped" },
                    { "name": "No value" }
                ]
            }
        ]
    }))
    .expect("deserialize AcpConfigOption");
    assert_eq!(
        option.parsed_values(),
        vec![
            AcpConfigOptionValue {
                value: "m-1".to_string(),
                name: "Model 1".to_string(),
                description: Some("First".to_string()),
            },
            AcpConfigOptionValue {
                value: "m-2".to_string(),
                name: "m-2".to_string(),
                description: None,
            },
            AcpConfigOptionValue {
                value: "m-3".to_string(),
                name: "Model 3".to_string(),
                description: None,
            },
        ]
    );
}

#[test]
fn config_options_derive_model_and_mode_state_from_their_categories() {
    let options = vec![
        config_option(
            "thought",
            "thought_level",
            Some("high"),
            vec![json!({ "value": "high", "name": "High" })],
        ),
        config_option(
            "model",
            "model",
            Some("m-2"),
            vec![
                json!({ "value": "m-1", "name": "Model 1" }),
                json!({
                    "group": "Pro",
                    "name": "Pro",
                    "options": [
                        { "value": "m-2", "name": "Model 2", "description": "Two" }
                    ]
                }),
            ],
        ),
        config_option(
            "mode",
            "mode",
            Some("plan"),
            vec![
                json!({ "value": "code", "name": "Code" }),
                json!({ "value": "plan", "name": "Plan" }),
            ],
        ),
    ];
    assert_eq!(
        config_options_model_state(&options),
        Some(SessionModelState {
            current_model_id: Some("m-2".to_string()),
            available_models: vec![
                AcpModelInfo {
                    model_id: "m-1".to_string(),
                    name: "Model 1".to_string(),
                    description: None,
                },
                AcpModelInfo {
                    model_id: "m-2".to_string(),
                    name: "Model 2".to_string(),
                    description: Some("Two".to_string()),
                },
            ],
        })
    );
    assert_eq!(
        config_options_mode_state(&options),
        Some(SessionModeState {
            current_mode_id: Some("plan".to_string()),
            available_modes: vec![
                AcpModeInfo {
                    id: "code".to_string(),
                    name: "Code".to_string(),
                    description: None,
                },
                AcpModeInfo {
                    id: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: None,
                },
            ],
        })
    );
    assert_eq!(
        config_option_id_by_category(&options, "model"),
        Some("model")
    );
    assert_eq!(config_option_id_by_category(&options, "mode"), Some("mode"));
    assert_eq!(
        config_option_id_by_category(&options, "thought_level"),
        Some("thought")
    );
    assert_eq!(config_option_id_by_category(&options, "missing"), None);
    assert_eq!(config_options_model_state(&[]), None);
    assert_eq!(config_options_mode_state(&[]), None);
}

#[test]
fn session_update_deserializes_config_option_update_and_results_carry_config_options() {
    let note: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "currentValue": "plan",
                "options": []
            }]
        }
    }))
    .expect("deserialize config_option_update");
    assert_eq!(
        note.update,
        SessionUpdate::ConfigOptionUpdate {
            config_options: vec![AcpConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                current_value: Some("plan".to_string()),
                ..Default::default()
            }],
        }
    );

    let created: SessionNewResult = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "configOptions": [{ "id": "model", "name": "Model", "category": "model", "options": [] }]
    }))
    .expect("deserialize session/new with configOptions");
    assert_eq!(created.config_options.len(), 1);
    let loaded: SessionLoadResult = serde_json::from_value(json!({
        "configOptions": [{ "id": "mode", "name": "Mode", "category": "mode", "options": [] }]
    }))
    .expect("deserialize session/load with configOptions");
    assert_eq!(loaded.config_options.len(), 1);
    assert_eq!(loaded.config_options[0].category.as_deref(), Some("mode"));
}

#[test]
fn session_set_config_option_params_and_result_use_camel_case() {
    let params = serde_json::to_value(SessionSetConfigOptionParams {
        session_id: "sess-1".to_string(),
        config_id: "model".to_string(),
        value: "m-2".to_string(),
    })
    .expect("serialize SessionSetConfigOptionParams");
    assert_eq!(
        params,
        json!({ "sessionId": "sess-1", "configId": "model", "value": "m-2" })
    );
    let result: SessionSetConfigOptionResult = serde_json::from_value(json!({
        "configOptions": [{
            "id": "model",
            "name": "Model",
            "category": "model",
            "currentValue": "m-2",
            "options": []
        }]
    }))
    .expect("deserialize SessionSetConfigOptionResult");
    assert_eq!(result.config_options.len(), 1);
    assert_eq!(
        result.config_options[0].current_value.as_deref(),
        Some("m-2")
    );
}

#[test]
fn config_options_deserialize_leniently_across_null_booleans_and_invalid_items() {
    let created: SessionNewResult = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "configOptions": null
    }))
    .expect("a null configOptions reads as empty on session/new");
    assert!(created.config_options.is_empty());

    let loaded: SessionLoadResult = serde_json::from_value(json!({
        "configOptions": null
    }))
    .expect("a null configOptions reads as empty on session/load");
    assert!(loaded.config_options.is_empty());

    let set_result: SessionSetConfigOptionResult = serde_json::from_value(json!({
        "configOptions": "not-an-array"
    }))
    .expect("a non-array configOptions reads as empty");
    assert!(set_result.config_options.is_empty());

    let null_update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": { "sessionUpdate": "config_option_update", "configOptions": null }
    }))
    .expect("a null configOptions reads as empty on config_option_update");
    assert_eq!(
        null_update.update,
        SessionUpdate::ConfigOptionUpdate {
            config_options: Vec::new(),
        }
    );

    let note: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "currentValue": "m-2",
                    "options": [{ "value": "m-2", "name": "Model 2" }]
                },
                {
                    "id": "auto_approve",
                    "name": "Auto approve",
                    "currentValue": true,
                    "options": []
                },
                { "id": "budget", "currentValue": 5 },
                { "id": "extra", "currentValue": { "nested": true } },
                { "name": "Missing id" },
                "not-an-object"
            ]
        }
    }))
    .expect("invalid config options are skipped, not fatal");
    let SessionUpdate::ConfigOptionUpdate { config_options } = note.update else {
        panic!("a config_option_update");
    };
    assert_eq!(
        config_options
            .iter()
            .map(|option| option.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model", "auto_approve", "budget", "extra"],
        "the invalid items are skipped while valid options survive"
    );
    assert_eq!(config_options[0].current_value.as_deref(), Some("m-2"));
    assert_eq!(
        config_options[1].current_value, None,
        "a boolean currentValue reads as none"
    );
    assert_eq!(
        config_options[2].current_value, None,
        "a numeric currentValue reads as none"
    );
    assert_eq!(
        config_options[3].current_value, None,
        "an object currentValue reads as none"
    );
    assert_eq!(
        config_options[1].name, "Auto approve",
        "the name of a boolean option survives"
    );
    assert_eq!(
        config_options[2].name, "",
        "an option missing name does not fail the frame"
    );
}

#[test]
fn acp_command_info_deserializes_input_hint() {
    let info: AcpCommandInfo = serde_json::from_value(json!({
        "name": "review",
        "description": "Review a file",
        "input": { "hint": "src/lib.rs" }
    }))
    .expect("deserialize command input hint");
    assert_eq!(
        info,
        AcpCommandInfo {
            name: "review".to_string(),
            description: "Review a file".to_string(),
            input: Some(AcpCommandInput {
                hint: "src/lib.rs".to_string(),
            }),
        }
    );
}

#[test]
fn available_commands_update_survives_malformed_command_inputs() {
    let note: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "valid",
                    "description": "Valid input",
                    "input": { "hint": "a file" }
                },
                { "name": "text-input", "input": "text" },
                { "name": "null-input", "input": null },
                { "name": "null-hint", "input": { "hint": null } },
                { "name": "number-hint", "input": { "hint": 42 } }
            ]
        }
    }))
    .expect("malformed command input does not drop the frame");
    let SessionUpdate::AvailableCommandsUpdate { available_commands } = note.update else {
        panic!("an available_commands_update");
    };
    assert_eq!(
        available_commands
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "valid",
            "text-input",
            "null-input",
            "null-hint",
            "number-hint"
        ]
    );
    assert_eq!(
        available_commands[0].input,
        Some(AcpCommandInput {
            hint: "a file".to_string(),
        })
    );
    for command in &available_commands[1..] {
        assert_eq!(
            command.input, None,
            "`{}` keeps a malformed input as none",
            command.name
        );
    }
}

#[test]
fn acp_command_info_treats_null_input_as_none() {
    let info: AcpCommandInfo = serde_json::from_value(json!({
        "name": "compact",
        "description": "Compact context",
        "input": null
    }))
    .expect("deserialize null input");
    assert_eq!(info.input, None);
    assert_eq!(info.name, "compact");
    assert_eq!(info.description, "Compact context");
}

#[test]
fn acp_command_info_treats_missing_input_as_none() {
    let info: AcpCommandInfo = serde_json::from_value(json!({
        "name": "plan"
    }))
    .expect("deserialize command without input");
    assert_eq!(
        info,
        AcpCommandInfo {
            name: "plan".to_string(),
            description: String::new(),
            input: None,
        }
    );
}

#[test]
fn acp_v1_method_constants_name_their_wire_methods() {
    assert_eq!(METHOD_INITIALIZE, "initialize");
    assert_eq!(METHOD_SESSION_NEW, "session/new");
    assert_eq!(METHOD_SESSION_PROMPT, "session/prompt");
    assert_eq!(METHOD_SESSION_CANCEL, "session/cancel");
    assert_eq!(METHOD_SESSION_LOAD, "session/load");
    assert_eq!(METHOD_SESSION_RESUME, "session/resume");
    assert_eq!(METHOD_SESSION_LIST, "session/list");
    assert_eq!(METHOD_SESSION_CLOSE, "session/close");
    assert_eq!(METHOD_SESSION_UPDATE, "session/update");
    assert_eq!(
        METHOD_SESSION_REQUEST_PERMISSION,
        "session/request_permission"
    );
    assert_eq!(
        METHOD_SESSION_SET_CONFIG_OPTION,
        "session/set_config_option"
    );
    assert_eq!(METHOD_AUTHENTICATE, "authenticate");
    assert_eq!(METHOD_CANCEL_REQUEST, "$/cancel_request");
    assert_eq!(METHOD_ELICITATION_CREATE, "elicitation/create");
    assert_eq!(ACP_BUDGET_EXCEEDED_CODE, -32900);
    assert_ne!(ACP_BUDGET_EXCEEDED_CODE, ACP_AUTH_REQUIRED_CODE);
}

#[test]
fn agent_capabilities_serialize_with_acp_v1_camel_case_shapes() {
    let caps = AgentCapabilities {
        load_session: true,
        prompt_capabilities: PromptCapabilities {
            image: true,
            audio: false,
            embedded_context: false,
        },
        mcp_capabilities: McpCapabilities::default(),
        session_capabilities: SessionCapabilities {
            list: true,
            close: true,
            resume: true,
            ..Default::default()
        },
    };
    let wire = serde_json::to_value(&caps).expect("serialize AgentCapabilities");
    assert_eq!(
        wire,
        json!({
            "loadSession": true,
            "promptCapabilities": { "image": true },
            "sessionCapabilities": { "list": {}, "close": {}, "resume": {} }
        })
    );
    let round: AgentCapabilities =
        serde_json::from_value(wire).expect("deserialize AgentCapabilities");
    assert_eq!(round, caps);
    assert_eq!(
        serde_json::to_value(AgentCapabilities::default()).expect("serialize defaults"),
        json!({}),
        "default capabilities omit every absent field"
    );
}

#[test]
fn agent_capabilities_deserialize_leniently_across_markers_and_nulls() {
    let caps: AgentCapabilities = serde_json::from_value(json!({
        "loadSession": null,
        "promptCapabilities": null,
        "mcpCapabilities": { "http": {}, "sse": "true" },
        "sessionCapabilities": {
            "list": true,
            "close": null,
            "resume": {},
            "delete": false
        },
        "extraVendorField": [1, 2, 3]
    }))
    .expect("permissive capabilities");
    assert!(!caps.load_session);
    assert_eq!(caps.prompt_capabilities, PromptCapabilities::default());
    assert!(caps.mcp_capabilities.http);
    assert!(caps.mcp_capabilities.sse);
    assert!(caps.session_capabilities.list);
    assert!(!caps.session_capabilities.close);
    assert!(caps.session_capabilities.resume);
    assert!(!caps.session_capabilities.delete);

    let init: InitializeResult = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": { "image": true, "audio": false },
            "sessionCapabilities": { "resume": {} },
            "quota": {}
        }
    }))
    .expect("deserialize initialize result");
    let parsed = init.parsed_agent_capabilities();
    assert!(parsed.load_session);
    assert!(parsed.prompt_capabilities.image);
    assert!(!parsed.prompt_capabilities.audio);
    assert!(parsed.session_capabilities.resume);
    assert!(init.supports_load_session());
    assert!(init.supports_resume_session());
    assert!(init.supports_quota());
}

#[test]
fn client_capabilities_serialize_and_deserialize_acp_v1_shapes() {
    let caps = ClientCapabilities {
        fs: FileSystemCapabilities {
            read_text_file: true,
            write_text_file: false,
        },
        terminal: true,
        elicitation: ElicitationCapabilities { form: true },
        subagents: true,
        plan: true,
        session: ClientSessionCapabilities {
            notices: true,
            compaction: true,
        },
    };
    let wire = serde_json::to_value(&caps).expect("serialize ClientCapabilities");
    assert_eq!(
        wire,
        json!({
            "fs": { "readTextFile": true },
            "terminal": true,
            "elicitation": { "form": {} },
            "subagents": {},
            "plan": {},
            "session": { "notices": {}, "compaction": {} }
        })
    );
    let round: ClientCapabilities =
        serde_json::from_value(wire).expect("deserialize ClientCapabilities");
    assert_eq!(round, caps);

    let plan_only: ClientCapabilities =
        serde_json::from_value(json!({ "plan": {} })).expect("plan capability marker");
    assert!(plan_only.plan);
    assert_eq!(
        serde_json::to_value(&plan_only).expect("serialize plan capability"),
        json!({ "plan": {} })
    );

    let empty: ClientCapabilities = serde_json::from_value(json!({
        "fs": null,
        "terminal": null,
        "elicitation": null,
        "subagents": null,
        "plan": null,
        "session": null,
        "unknownField": true
    }))
    .expect("null capabilities read as defaults");
    assert_eq!(empty, ClientCapabilities::default());
    assert_eq!(
        serde_json::to_value(ClientCapabilities::default()).expect("serialize defaults"),
        json!({})
    );
}

#[test]
fn initialize_params_expose_parsed_client_capabilities() {
    let params = InitializeParams {
        protocol_version: ACP_PROTOCOL_VERSION,
        client_capabilities: json!({
            "fs": { "readTextFile": true, "writeTextFile": false },
            "terminal": true,
            "elicitation": { "form": {} },
            "subagents": {},
            "session": { "notices": {}, "compaction": {} }
        }),
        client_info: ClientInfo {
            name: "hrdr".to_string(),
            version: "0.0.0".to_string(),
        },
    };
    let parsed = params.parsed_client_capabilities();
    assert!(parsed.fs.read_text_file);
    assert!(!parsed.fs.write_text_file);
    assert!(parsed.terminal);
    assert!(parsed.elicitation.form);
    assert!(parsed.subagents);
    assert!(parsed.session.notices);
    assert!(parsed.session.compaction);

    let no_caps = InitializeParams {
        client_capabilities: Value::Null,
        ..params
    };
    assert_eq!(
        no_caps.parsed_client_capabilities(),
        ClientCapabilities::default()
    );
}

#[test]
fn content_block_resource_link_serializes_camel_case_and_omits_absent_optionals() {
    let block = ContentBlock::ResourceLink {
        uri: "file:///tmp/a.rs".to_string(),
        name: "a.rs".to_string(),
        title: Some("A source file".to_string()),
        description: None,
        mime_type: Some("text/plain".to_string()),
        size: Some(42),
    };
    let wire = serde_json::to_value(&block).expect("serialize resource link");
    assert_eq!(
        wire,
        json!({
            "type": "resource_link",
            "uri": "file:///tmp/a.rs",
            "name": "a.rs",
            "title": "A source file",
            "mimeType": "text/plain",
            "size": 42
        })
    );
    let round: ContentBlock = serde_json::from_value(wire).expect("deserialize resource link");
    assert_eq!(round, block);

    let minimal: ContentBlock = serde_json::from_value(json!({
        "type": "resource_link",
        "uri": "file:///tmp/b.rs",
        "name": "b.rs",
        "title": null,
        "description": null,
        "mimeType": null,
        "size": null,
        "annotations": { "priority": 0.5 }
    }))
    .expect("null optional resource link fields");
    assert_eq!(
        minimal,
        ContentBlock::resource_link("file:///tmp/b.rs", "b.rs")
    );
    assert_eq!(
        serde_json::to_value(&minimal).expect("serialize minimal"),
        json!({
            "type": "resource_link",
            "uri": "file:///tmp/b.rs",
            "name": "b.rs"
        })
    );

    assert_eq!(
        serde_json::to_value(ContentBlock::text("hi")).expect("serialize text"),
        json!({ "type": "text", "text": "hi" })
    );
    assert_eq!(
        serde_json::to_value(ContentBlock::image("AAAA", "image/png")).expect("serialize image"),
        json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" })
    );
    let unknown: ContentBlock = serde_json::from_value(json!({
        "type": "audio",
        "data": "AAAA",
        "mimeType": "audio/wav"
    }))
    .expect("unknown content block");
    assert_eq!(unknown, ContentBlock::Unknown);
}

#[test]
fn stop_reasons_match_acp_v1_wire_spellings() {
    let cases = [
        (StopReason::EndTurn, "end_turn"),
        (StopReason::Cancelled, "cancelled"),
        (StopReason::MaxTurnRequests, "max_turn_requests"),
        (StopReason::MaxTokens, "max_tokens"),
        (StopReason::Refusal, "refusal"),
    ];
    for (reason, wire) in cases {
        assert_eq!(reason.as_str(), wire);
        assert_eq!(reason.to_string(), wire);
        assert_eq!(
            serde_json::to_value(reason).expect("serialize stop reason"),
            json!(wire)
        );
        let round: StopReason =
            serde_json::from_value(json!(wire)).expect("deserialize stop reason");
        assert_eq!(round, reason);
    }
    let future: StopReason =
        serde_json::from_value(json!("vendor_reason")).expect("future stop reason");
    assert_eq!(future, StopReason::Unknown);
    let result: SessionPromptResult = serde_json::from_value(json!({
        "stopReason": "max_turn_requests"
    }))
    .expect("prompt result with max_turn_requests");
    assert_eq!(result.stop_reason, StopReason::MaxTurnRequests.as_str());
}

#[test]
fn session_list_params_info_and_result_round_trip() {
    let params = SessionListParams {
        cwd: Some("/tmp/project".to_string()),
        cursor: None,
    };
    assert_eq!(
        serde_json::to_value(&params).expect("serialize SessionListParams"),
        json!({ "cwd": "/tmp/project" })
    );
    assert_eq!(
        serde_json::to_value(SessionListParams::default()).expect("serialize empty params"),
        json!({})
    );
    let nulls: SessionListParams = serde_json::from_value(json!({
        "cwd": null,
        "cursor": null,
        "extra": true
    }))
    .expect("null list params");
    assert_eq!(nulls, SessionListParams::default());

    let info = SessionInfo {
        session_id: "sess-1".to_string(),
        cwd: "/tmp/project".to_string(),
        title: Some("Fix the parser".to_string()),
        updated_at: Some("2026-12-30T01:02:03Z".to_string()),
    };
    let info_wire = serde_json::to_value(&info).expect("serialize SessionInfo");
    assert_eq!(
        info_wire,
        json!({
            "sessionId": "sess-1",
            "cwd": "/tmp/project",
            "title": "Fix the parser",
            "updatedAt": "2026-12-30T01:02:03Z"
        })
    );
    let info_round: SessionInfo =
        serde_json::from_value(info_wire).expect("deserialize SessionInfo");
    assert_eq!(info_round, info);
    let minimal_info: SessionInfo = serde_json::from_value(json!({
        "sessionId": "sess-2",
        "cwd": "/tmp/other",
        "title": null,
        "updatedAt": null,
        "additionalDirectories": ["/tmp/extra"]
    }))
    .expect("minimal SessionInfo");
    assert_eq!(minimal_info.title, None);
    assert_eq!(minimal_info.updated_at, None);

    let result = SessionListResult {
        sessions: vec![info],
        next_cursor: Some("cursor-2".to_string()),
    };
    let wire = serde_json::to_value(&result).expect("serialize SessionListResult");
    assert_eq!(
        wire,
        json!({
            "sessions": [{
                "sessionId": "sess-1",
                "cwd": "/tmp/project",
                "title": "Fix the parser",
                "updatedAt": "2026-12-30T01:02:03Z"
            }],
            "nextCursor": "cursor-2"
        })
    );
    let round: SessionListResult =
        serde_json::from_value(wire).expect("deserialize SessionListResult");
    assert_eq!(round, result);
    let last_page: SessionListResult = serde_json::from_value(json!({
        "sessions": [],
        "nextCursor": null
    }))
    .expect("last page");
    assert!(last_page.sessions.is_empty());
    assert_eq!(last_page.next_cursor, None);
}

#[test]
fn session_close_params_and_result_use_acp_v1_shapes() {
    let params = SessionCloseParams {
        session_id: "sess-1".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&params).expect("serialize SessionCloseParams"),
        json!({ "sessionId": "sess-1" })
    );
    assert_eq!(
        serde_json::to_value(SessionCloseResult::default()).expect("serialize SessionCloseResult"),
        json!({})
    );
    let result: SessionCloseResult =
        serde_json::from_value(json!({ "extra": 1 })).expect("deserialize SessionCloseResult");
    assert_eq!(result, SessionCloseResult::default());
}

#[test]
fn session_resume_result_matches_the_session_load_result_shape() {
    let result: SessionResumeResult = serde_json::from_value(json!({
        "modes": {
            "currentModeId": "default",
            "availableModes": [{ "id": "default", "name": "Default" }]
        },
        "configOptions": [{
            "id": "model",
            "name": "Model",
            "category": "model",
            "currentValue": "m-1",
            "options": []
        }],
        "_meta": { "antigravity": { "tier": "Pro" } }
    }))
    .expect("deserialize SessionResumeResult");
    assert_eq!(result.config_options.len(), 1);
    assert_eq!(result.config_options[0].id, "model");
    assert_eq!(result.acp_tier().as_deref(), Some("Pro"));
    let as_load: SessionLoadResult = result.clone();
    assert_eq!(as_load.modes, result.modes);
    assert_eq!(as_load.meta, result.meta);
    let wire = serde_json::to_value(&result).expect("serialize SessionResumeResult");
    assert_eq!(wire["configOptions"][0]["id"], "model");
    assert_eq!(wire["modes"]["currentModeId"], "default");
}

#[test]
fn cancel_request_params_carry_request_id_as_camel_case() {
    let numeric = CancelRequestParams {
        request_id: json!(7),
    };
    assert_eq!(
        serde_json::to_value(&numeric).expect("serialize CancelRequestParams"),
        json!({ "requestId": 7 })
    );
    let string_id: CancelRequestParams = serde_json::from_value(json!({
        "requestId": "req-abc",
        "extra": true
    }))
    .expect("deserialize string request id");
    assert_eq!(string_id.request_id, json!("req-abc"));
}

#[test]
fn elicitation_create_params_and_result_round_trip() {
    let params = ElicitationCreateParams {
        message: "Which branch?".to_string(),
        mode: ElicitationMode::Form {
            requested_schema: json!({
                "type": "object",
                "properties": { "branch": { "type": "string" } },
                "required": ["branch"]
            }),
        },
        session_id: Some("sess-1".to_string()),
        tool_call_id: Some("tc-1".to_string()),
        request_id: None,
    };
    let wire = serde_json::to_value(&params).expect("serialize ElicitationCreateParams");
    assert_eq!(
        wire,
        json!({
            "message": "Which branch?",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "branch": { "type": "string" } },
                "required": ["branch"]
            },
            "sessionId": "sess-1",
            "toolCallId": "tc-1"
        })
    );
    let round: ElicitationCreateParams =
        serde_json::from_value(wire).expect("deserialize ElicitationCreateParams");
    assert_eq!(round, params);

    let url_params = ElicitationCreateParams {
        message: "Open the browser".to_string(),
        mode: ElicitationMode::Url {
            elicitation_id: "el-1".to_string(),
            url: "https://example.com".to_string(),
        },
        session_id: Some("sess-1".to_string()),
        tool_call_id: None,
        request_id: None,
    };
    let url_wire =
        serde_json::to_value(&url_params).expect("serialize url ElicitationCreateParams");
    assert_eq!(
        url_wire,
        json!({
            "message": "Open the browser",
            "mode": "url",
            "elicitationId": "el-1",
            "url": "https://example.com",
            "sessionId": "sess-1"
        })
    );
    let url_round: ElicitationCreateParams =
        serde_json::from_value(url_wire).expect("deserialize url ElicitationCreateParams");
    assert_eq!(url_round, url_params);

    let url_mode: ElicitationCreateParams = serde_json::from_value(json!({
        "message": "Open the browser",
        "mode": "url",
        "elicitationId": "el-1",
        "url": "https://example.com",
        "requestId": 7,
        "sessionId": null,
        "extra": true
    }))
    .expect("url elicitation params");
    assert_eq!(
        url_mode.mode,
        ElicitationMode::Url {
            elicitation_id: "el-1".to_string(),
            url: "https://example.com".to_string(),
        }
    );
    assert_eq!(url_mode.request_id, Some(json!(7)));
    assert_eq!(url_mode.session_id, None);

    assert!(
        serde_json::from_value::<ElicitationCreateParams>(json!({
            "message": "Which branch?",
            "mode": "form"
        }))
        .is_err(),
        "form mode requires requestedSchema"
    );
    assert!(
        serde_json::from_value::<ElicitationCreateParams>(json!({
            "message": "Open the browser",
            "mode": "url",
            "elicitationId": "el-1"
        }))
        .is_err(),
        "url mode requires url"
    );

    let accepted = ElicitationCreateResult::Accept {
        content: Some(json!({ "branch": "main" })),
    };
    assert_eq!(
        serde_json::to_value(&accepted).expect("serialize accept result"),
        json!({ "action": "accept", "content": { "branch": "main" } })
    );
    let accepted_round: ElicitationCreateResult = serde_json::from_value(json!({
        "action": "accept",
        "content": { "branch": "main" },
        "extra": true
    }))
    .expect("deserialize accept result");
    assert_eq!(accepted_round, accepted);
    assert_eq!(
        serde_json::to_value(ElicitationCreateResult::Decline).expect("serialize decline"),
        json!({ "action": "decline" })
    );
    assert_eq!(
        serde_json::to_value(ElicitationCreateResult::Cancel).expect("serialize cancel"),
        json!({ "action": "cancel" })
    );
    assert_eq!(
        serde_json::from_value::<ElicitationCreateResult>(json!({ "action": "accept" }))
            .expect("accept without content"),
        ElicitationCreateResult::Accept { content: None }
    );
    assert_eq!(
        serde_json::from_value::<ElicitationCreateResult>(json!({ "action": "defer" }))
            .expect("unknown action"),
        ElicitationCreateResult::Unknown
    );
}

#[test]
fn plan_entry_tool_call_content_and_location_round_trip() {
    let entry = PlanEntry {
        content: "Build the server".to_string(),
        priority: "high".to_string(),
        status: "in_progress".to_string(),
    };
    let entry_wire = serde_json::to_value(&entry).expect("serialize PlanEntry");
    assert_eq!(
        entry_wire,
        json!({
            "content": "Build the server",
            "priority": "high",
            "status": "in_progress"
        })
    );
    assert_eq!(
        serde_json::from_value::<PlanEntry>(entry_wire).expect("deserialize PlanEntry"),
        entry
    );

    let location = ToolCallLocation {
        path: "/tmp/project/src/lib.rs".to_string(),
        line: Some(12),
    };
    let location_wire = serde_json::to_value(&location).expect("serialize ToolCallLocation");
    assert_eq!(
        location_wire,
        json!({ "path": "/tmp/project/src/lib.rs", "line": 12 })
    );
    assert_eq!(
        serde_json::from_value::<ToolCallLocation>(location_wire)
            .expect("deserialize ToolCallLocation"),
        location
    );
    let location_without_line: ToolCallLocation =
        serde_json::from_value(json!({ "path": "/tmp/a.rs", "line": null }))
            .expect("location without line");
    assert_eq!(location_without_line.line, None);
    assert_eq!(
        serde_json::to_value(&location_without_line).expect("serialize location"),
        json!({ "path": "/tmp/a.rs" })
    );

    let content = ToolCallContent::Content {
        content: ContentBlock::text("output"),
    };
    let content_wire = serde_json::to_value(&content).expect("serialize content tool call content");
    assert_eq!(
        content_wire,
        json!({
            "type": "content",
            "content": { "type": "text", "text": "output" }
        })
    );
    assert_eq!(
        serde_json::from_value::<ToolCallContent>(content_wire)
            .expect("deserialize content tool call content"),
        content
    );
    let diff = ToolCallContent::Diff {
        path: "/tmp/a.rs".to_string(),
        old_text: Some("old".to_string()),
        new_text: "new".to_string(),
    };
    let diff_wire = serde_json::to_value(&diff).expect("serialize diff");
    assert_eq!(
        diff_wire,
        json!({
            "type": "diff",
            "path": "/tmp/a.rs",
            "oldText": "old",
            "newText": "new"
        })
    );
    assert_eq!(
        serde_json::from_value::<ToolCallContent>(diff_wire).expect("deserialize diff"),
        diff
    );
    let new_file = ToolCallContent::Diff {
        path: "/tmp/new.rs".to_string(),
        old_text: None,
        new_text: "fresh".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&new_file).expect("serialize new file diff"),
        json!({ "type": "diff", "path": "/tmp/new.rs", "newText": "fresh" })
    );
    let terminal = ToolCallContent::Terminal {
        terminal_id: "term-1".to_string(),
    };
    let terminal_wire = serde_json::to_value(&terminal).expect("serialize terminal");
    assert_eq!(
        terminal_wire,
        json!({ "type": "terminal", "terminalId": "term-1" })
    );
    assert_eq!(
        serde_json::from_value::<ToolCallContent>(terminal_wire).expect("deserialize terminal"),
        terminal
    );
    let session_ref = ToolCallContent::Session {
        session_id: "child-1".to_string(),
    };
    let session_wire = serde_json::to_value(&session_ref).expect("serialize session reference");
    assert_eq!(
        session_wire,
        json!({ "type": "session", "sessionId": "child-1" })
    );
    assert_eq!(
        serde_json::from_value::<ToolCallContent>(session_wire)
            .expect("deserialize session reference"),
        session_ref
    );
    assert_eq!(
        serde_json::from_value::<ToolCallContent>(json!({
            "type": "widget",
            "arbitrary": true
        }))
        .expect("unknown tool call content"),
        ToolCallContent::Unknown
    );
}

#[test]
fn session_info_update_round_trips_and_omits_absent_fields() {
    let update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": "Renamed session",
            "updatedAt": "2026-12-30T02:03:04Z",
            "extra": true
        }
    }))
    .expect("deserialize session_info_update");
    assert_eq!(
        update.update,
        SessionUpdate::SessionInfoUpdate {
            title: Some(Some("Renamed session".to_string())),
            updated_at: Some(Some("2026-12-30T02:03:04Z".to_string())),
        }
    );
    assert_eq!(
        serde_json::to_value(&update).expect("serialize session_info_update"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "Renamed session",
                "updatedAt": "2026-12-30T02:03:04Z"
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<SessionUpdateNotification>(serde_json::to_value(&update).unwrap())
            .expect("round-trip session_info_update"),
        update,
        "a concrete title round-trips losslessly"
    );

    let cleared: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": null,
            "updatedAt": null
        }
    }))
    .expect("null session info fields");
    assert_eq!(
        cleared.update,
        SessionUpdate::SessionInfoUpdate {
            title: Some(None),
            updated_at: Some(None),
        }
    );
    assert_eq!(
        serde_json::to_value(&cleared).expect("serialize cleared session info"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": null,
                "updatedAt": null
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<SessionUpdateNotification>(
            serde_json::to_value(&cleared).unwrap()
        )
        .expect("round-trip cleared session_info_update"),
        cleared,
        "explicit nulls round-trip losslessly"
    );

    let unchanged: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": { "sessionUpdate": "session_info_update" }
    }))
    .expect("omitted session info fields");
    assert_eq!(
        unchanged.update,
        SessionUpdate::SessionInfoUpdate {
            title: None,
            updated_at: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&unchanged).expect("serialize omitted session info"),
        json!({
            "sessionId": "sess-1",
            "update": { "sessionUpdate": "session_info_update" }
        })
    );
    assert_eq!(
        serde_json::from_value::<SessionUpdateNotification>(
            serde_json::to_value(&unchanged).unwrap()
        )
        .expect("round-trip omitted session_info_update"),
        unchanged,
        "omitted fields round-trip losslessly"
    );
}

#[test]
fn notice_update_round_trips_and_tolerates_missing_fields() {
    let update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": "Budget is low",
            "description": "Only 10% left",
            "extra": true
        }
    }))
    .expect("deserialize notice");
    assert_eq!(
        update.update,
        SessionUpdate::Notice {
            severity: "warning".to_string(),
            title: "Budget is low".to_string(),
            description: Some("Only 10% left".to_string()),
        }
    );
    assert_eq!(
        serde_json::to_value(&update).expect("serialize notice"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "notice",
                "severity": "warning",
                "title": "Budget is low",
                "description": "Only 10% left"
            }
        })
    );
    let minimal: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "notice",
            "title": "Heads up",
            "description": null
        }
    }))
    .expect("notice with absent optional fields");
    assert_eq!(
        minimal.update,
        SessionUpdate::Notice {
            severity: String::new(),
            title: "Heads up".to_string(),
            description: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&minimal).expect("serialize minimal notice"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "notice",
                "severity": "",
                "title": "Heads up"
            }
        })
    );
}

#[test]
fn subagent_update_round_trips_with_child_state_and_capabilities() {
    let update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "parent-1",
        "update": {
            "sessionUpdate": "subagent_update",
            "sessionId": "child-1",
            "title": "Explore the parser",
            "description": "Find every wire type",
            "cwd": "/tmp/project",
            "state": { "state": "running" },
            "capabilities": { "cancel": {} },
            "extra": true
        }
    }))
    .expect("deserialize subagent_update");
    assert_eq!(
        update.update,
        SessionUpdate::SubagentUpdate {
            session_id: "child-1".to_string(),
            title: Some("Explore the parser".to_string()),
            description: Some("Find every wire type".to_string()),
            cwd: Some("/tmp/project".to_string()),
            state: Some(json!({ "state": "running" })),
            capabilities: Some(json!({ "cancel": {} })),
        }
    );
    assert_eq!(
        serde_json::to_value(&update).expect("serialize subagent_update"),
        json!({
            "sessionId": "parent-1",
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child-1",
                "title": "Explore the parser",
                "description": "Find every wire type",
                "cwd": "/tmp/project",
                "state": { "state": "running" },
                "capabilities": { "cancel": {} }
            }
        })
    );
    let minimal: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "subagent_update",
        "sessionId": "child-2",
        "state": null
    }))
    .expect("minimal subagent_update");
    assert_eq!(
        minimal,
        SessionUpdate::SubagentUpdate {
            session_id: "child-2".to_string(),
            title: None,
            description: None,
            cwd: None,
            state: None,
            capabilities: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&minimal).expect("serialize minimal subagent_update"),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child-2"
        })
    );
}

#[test]
fn session_message_updates_round_trip_and_skip_invalid_content() {
    let update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "session_message",
            "messageId": "msg-1",
            "senderSessionId": "sess-1",
            "recipientSessionId": "child-1",
            "senderMessageId": "out-1",
            "recipientMessageId": "in-1",
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "resource_link", "uri": "file:///a", "name": "a" }
            ],
            "extra": true
        }
    }))
    .expect("deserialize session_message");
    assert_eq!(
        update.update,
        SessionUpdate::SessionMessage {
            message_id: "msg-1".to_string(),
            sender_session_id: Some("sess-1".to_string()),
            recipient_session_id: Some("child-1".to_string()),
            sender_message_id: Some("out-1".to_string()),
            recipient_message_id: Some("in-1".to_string()),
            content: vec![
                ContentBlock::text("hello"),
                ContentBlock::resource_link("file:///a", "a"),
            ],
        }
    );
    assert_eq!(
        serde_json::to_value(&update).expect("serialize session_message"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "session_message",
                "messageId": "msg-1",
                "senderSessionId": "sess-1",
                "recipientSessionId": "child-1",
                "senderMessageId": "out-1",
                "recipientMessageId": "in-1",
                "content": [
                    { "type": "text", "text": "hello" },
                    { "type": "resource_link", "uri": "file:///a", "name": "a" }
                ]
            }
        })
    );

    let lenient: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "session_message",
        "messageId": "msg-2",
        "content": [
            42,
            { "type": "text", "text": "kept" },
            { "type": "resource_link" }
        ]
    }))
    .expect("lenient content array");
    assert_eq!(
        lenient,
        SessionUpdate::SessionMessage {
            message_id: "msg-2".to_string(),
            sender_session_id: None,
            recipient_session_id: None,
            sender_message_id: None,
            recipient_message_id: None,
            content: vec![ContentBlock::text("kept")],
        }
    );
    let cleared: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "session_message",
        "messageId": "msg-3",
        "content": null
    }))
    .expect("null content clears");
    assert_eq!(
        cleared,
        SessionUpdate::SessionMessage {
            message_id: "msg-3".to_string(),
            sender_session_id: None,
            recipient_session_id: None,
            sender_message_id: None,
            recipient_message_id: None,
            content: Vec::new(),
        }
    );
    assert_eq!(
        serde_json::to_value(&cleared).expect("serialize cleared session_message"),
        json!({
            "sessionUpdate": "session_message",
            "messageId": "msg-3"
        })
    );

    let chunk: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "session_message_chunk",
        "messageId": "msg-1",
        "content": { "type": "text", "text": "hi" },
        "extra": true
    }))
    .expect("deserialize session_message_chunk");
    assert_eq!(
        chunk,
        SessionUpdate::SessionMessageChunk {
            message_id: "msg-1".to_string(),
            content: ContentBlock::text("hi"),
        }
    );
    assert_eq!(
        serde_json::to_value(&chunk).expect("serialize session_message_chunk"),
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "msg-1",
            "content": { "type": "text", "text": "hi" }
        })
    );
    let chunk_without_content: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "session_message_chunk",
        "messageId": "msg-2"
    }))
    .expect("chunk without content");
    assert_eq!(
        chunk_without_content,
        SessionUpdate::SessionMessageChunk {
            message_id: "msg-2".to_string(),
            content: ContentBlock::Unknown,
        }
    );
}

#[test]
fn compaction_updates_round_trip_and_skip_invalid_summary_items() {
    let update: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "compaction_update",
            "compactionId": "comp-1",
            "status": "in_progress",
            "summary": [{ "type": "text", "text": "summary so far" }],
            "error": null,
            "extra": true
        }
    }))
    .expect("deserialize compaction_update");
    assert_eq!(
        update.update,
        SessionUpdate::CompactionUpdate {
            compaction_id: "comp-1".to_string(),
            status: "in_progress".to_string(),
            summary: vec![ContentBlock::text("summary so far")],
            error: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&update).expect("serialize compaction_update"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "compaction_update",
                "compactionId": "comp-1",
                "status": "in_progress",
                "summary": [{ "type": "text", "text": "summary so far" }]
            }
        })
    );

    let failed: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "compaction_update",
        "compactionId": "comp-2",
        "status": "failed",
        "summary": [null, { "type": "text", "text": "kept" }, "not-a-block"],
        "error": "provider rejected the compaction"
    }))
    .expect("lenient compaction summary");
    assert_eq!(
        failed,
        SessionUpdate::CompactionUpdate {
            compaction_id: "comp-2".to_string(),
            status: "failed".to_string(),
            summary: vec![ContentBlock::text("kept")],
            error: Some("provider rejected the compaction".to_string()),
        }
    );
    let cleared: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "compaction_update",
        "compactionId": "comp-3",
        "status": "completed",
        "summary": null,
        "error": null
    }))
    .expect("cleared compaction summary");
    assert_eq!(
        serde_json::to_value(&cleared).expect("serialize cleared compaction"),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "comp-3",
            "status": "completed"
        })
    );

    let chunk: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "compaction_summary_chunk",
        "compactionId": "comp-1",
        "content": { "type": "text", "text": "part" },
        "extra": true
    }))
    .expect("deserialize compaction_summary_chunk");
    assert_eq!(
        chunk,
        SessionUpdate::CompactionSummaryChunk {
            compaction_id: "comp-1".to_string(),
            content: ContentBlock::text("part"),
        }
    );
    assert_eq!(
        serde_json::to_value(&chunk).expect("serialize compaction_summary_chunk"),
        json!({
            "sessionUpdate": "compaction_summary_chunk",
            "compactionId": "comp-1",
            "content": { "type": "text", "text": "part" }
        })
    );
    assert_eq!(
        serde_json::to_value(
            serde_json::from_value::<SessionUpdate>(json!({
                "sessionUpdate": "compaction_summary_chunk",
                "compactionId": "comp-1"
            }))
            .expect("chunk without content")
        )
        .expect("serialize chunk without content"),
        serde_json::to_value(SessionUpdate::CompactionSummaryChunk {
            compaction_id: "comp-1".to_string(),
            content: ContentBlock::Unknown,
        })
        .expect("serialize unknown chunk content")
    );
}

#[test]
fn plan_update_and_plan_removed_round_trip() {
    let items: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{
                    "content": "Write the tests",
                    "priority": "high",
                    "status": "pending"
                }],
                "extra": true
            },
            "extra": true
        }
    }))
    .expect("deserialize items plan_update");
    assert_eq!(
        items.update,
        SessionUpdate::PlanUpdate {
            plan: Some(PlanUpdateContent::Items {
                plan_id: "plan-1".to_string(),
                entries: vec![PlanEntry {
                    content: "Write the tests".to_string(),
                    priority: "high".to_string(),
                    status: "pending".to_string(),
                }],
            }),
        }
    );
    assert_eq!(
        serde_json::to_value(&items).expect("serialize items plan_update"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "items",
                    "planId": "plan-1",
                    "entries": [{
                        "content": "Write the tests",
                        "priority": "high",
                        "status": "pending"
                    }]
                }
            }
        })
    );

    let markdown: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "plan_update",
        "plan": {
            "type": "markdown",
            "planId": "plan-2",
            "content": "# Plan\n- one step",
            "path": "/tmp/plan.md"
        }
    }))
    .expect("deserialize markdown plan_update");
    assert_eq!(
        markdown,
        SessionUpdate::PlanUpdate {
            plan: Some(PlanUpdateContent::Markdown {
                plan_id: "plan-2".to_string(),
                content: "# Plan\n- one step".to_string(),
                path: Some("/tmp/plan.md".to_string()),
            }),
        }
    );
    let markdown_without_path: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "plan_update",
        "plan": {
            "type": "markdown",
            "planId": "plan-3",
            "content": "# Plan",
            "path": null
        }
    }))
    .expect("markdown plan without path");
    assert_eq!(
        serde_json::to_value(&markdown_without_path).expect("serialize markdown plan"),
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "markdown",
                "planId": "plan-3",
                "content": "# Plan"
            }
        })
    );
    let missing_plan: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "plan_update",
        "plan": null
    }))
    .expect("plan_update without plan");
    assert_eq!(missing_plan, SessionUpdate::PlanUpdate { plan: None });

    let removed: SessionUpdateNotification = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "plan_removed",
            "planId": "plan-1",
            "extra": true
        }
    }))
    .expect("deserialize plan_removed");
    assert_eq!(
        removed.update,
        SessionUpdate::PlanRemoved {
            plan_id: "plan-1".to_string(),
        }
    );
    assert_eq!(
        serde_json::to_value(&removed).expect("serialize plan_removed"),
        json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "plan_removed",
                "planId": "plan-1"
            }
        })
    );
}
