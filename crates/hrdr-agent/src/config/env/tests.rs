use super::*;

// ---- parse_env_bool ----

#[test]
fn parse_env_bool_recognizes_all_spellings() {
    // falsy
    for s in ["0", "false", "off", "no", "FALSE", "OFF"] {
        assert_eq!(parse_env_bool(s), Some(false), "expected false for {s:?}");
    }
    // truthy
    for s in ["1", "true", "on", "yes", "TRUE", "YES"] {
        assert_eq!(parse_env_bool(s), Some(true), "expected true for {s:?}");
    }
    // unrecognized → None (leave current value unchanged)
    assert_eq!(parse_env_bool("maybe"), None);
    assert_eq!(parse_env_bool(""), None);
    assert_eq!(parse_env_bool("2"), None);
}

// ---- ENV_SETTERS ----

fn find_setter(key: &str) -> fn(&mut AgentConfig, &str) -> Result<(), String> {
    ENV_SETTERS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, s)| *s)
        .unwrap_or_else(|| panic!("setter not found for {key}"))
}

/// **`$HRDR_BASE_URL` IS NOT A KNOB.** The endpoint is a property of the
/// provider; an env var that moved it would be an endpoint belonging to nobody —
/// and would take the provider's API key with it. Nothing in the config layer
/// reads it, so exporting it does nothing at all.
#[test]
fn hrdr_base_url_is_not_a_knob() {
    assert!(
        !ENV_SETTERS.iter().any(|(k, _)| *k == "HRDR_BASE_URL"),
        "no env var may set the endpoint"
    );
    // And `apply_env` — the only reader of the table — leaves the derived endpoint
    // exactly where the provider put it. It reads every `ENV_SETTERS` variable, so
    // it takes `ENV_LOCK` to keep that read off a concurrent `set_var`.
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cfg = AgentConfig::default();
    cfg.apply_env();
    assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
}

#[test]
fn env_setter_numeric_ignores_bad_value() {
    // HRDR_AUTO_COMPACT with an unrecognized string must leave the value and
    // report a reason (the caller turns that into a warning).
    let setter = find_setter("HRDR_AUTO_COMPACT");
    let mut cfg = AgentConfig::default();
    let original = cfg.auto_compact;
    assert!(
        setter(&mut cfg, "notanumber").is_err(),
        "bad value should be reported"
    );
    assert_eq!(cfg.auto_compact, original, "bad value should be ignored");
}

/// `$HRDR_RETRY_ATTEMPTS` moves the attempt count and nothing else — the
/// backoff schedule is not a knob (see the setter's comment), so a fleet
/// under a shared rate limit cannot be reconfigured into a retry storm.
#[test]
fn env_setter_retry_attempts_moves_only_the_count() {
    let setter = find_setter("HRDR_RETRY_ATTEMPTS");
    let mut cfg = AgentConfig::default();
    let default = cfg.retry;
    setter(&mut cfg, "3").unwrap();
    assert_eq!(cfg.retry.max_attempts, 3);
    assert_eq!(cfg.retry.first_backoff, default.first_backoff);
    assert_eq!(cfg.retry.max_backoff, default.max_backoff);
    // `1` is the documented "don't retry" setting; `0` and junk are refused
    // and leave the count where it was.
    setter(&mut cfg, "1").unwrap();
    assert_eq!(cfg.retry.max_attempts, 1);
    assert!(setter(&mut cfg, "0").is_err());
    assert!(setter(&mut cfg, "lots").is_err());
    assert_eq!(cfg.retry.max_attempts, 1);
}

#[test]
fn env_setter_stream_timeouts_accept_seconds_and_zero_and_reject_bad_values() {
    for (name, get) in [
        (
            "HRDR_STREAM_TTFB_TIMEOUT_SECS",
            (|c: &AgentConfig| c.stream_ttfb_timeout_secs) as fn(&AgentConfig) -> Option<u64>,
        ),
        ("HRDR_STREAM_IDLE_TIMEOUT_SECS", |c| {
            c.stream_idle_timeout_secs
        }),
    ] {
        let setter = find_setter(name);
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, " 37 ").unwrap();
        assert_eq!(get(&cfg), Some(37), "{name}");
        setter(&mut cfg, "0").unwrap();
        assert_eq!(get(&cfg), Some(0), "{name}: 0 disables");
        for bad in ["-1", "1.5", "soon", ""] {
            assert!(setter(&mut cfg, bad).is_err(), "{name} must refuse {bad:?}");
            assert_eq!(
                get(&cfg),
                Some(0),
                "{name} must keep its value after {bad:?}"
            );
        }
    }
}

#[test]
fn env_setter_auto_compact_accepts_bool_and_legacy_numeric() {
    let setter = find_setter("HRDR_AUTO_COMPACT");
    let mut cfg = AgentConfig::default();
    // Legacy fractional spelling: any number > 0 enables.
    setter(&mut cfg, "0.5").unwrap();
    assert!(cfg.auto_compact);
    // Legacy `0` disables.
    setter(&mut cfg, "0").unwrap();
    assert!(!cfg.auto_compact);
    // Plain bool spellings.
    setter(&mut cfg, "true").unwrap();
    assert!(cfg.auto_compact);
    setter(&mut cfg, "off").unwrap();
    assert!(!cfg.auto_compact);
}

/// Invalid env values are reported (so the caller can warn) and the current
/// value is kept — env tweaks never brick a session.
#[test]
fn invalid_env_values_are_reported_and_keep_current_value() {
    let mut cfg = AgentConfig::default();
    // Unparseable number → reported, field untouched.
    assert!(find_setter("HRDR_MAX_TOKENS")(&mut cfg, "abc").is_err());
    assert_eq!(cfg.max_tokens, None);
    // Zero where zero is nonsense → reported, default kept.
    assert!(find_setter("HRDR_MAX_READONLY_SUBAGENTS")(&mut cfg, "0").is_err());
    assert_eq!(cfg.max_readonly_subagents, DEFAULT_MAX_READONLY_SUBAGENTS);
    // Unrecognized boolean → reported.
    assert!(find_setter("HRDR_LSP")(&mut cfg, "maybe").is_err());
    // The documented disable sentinel for the timeout is accepted.
    assert!(find_setter("HRDR_REQUEST_TIMEOUT")(&mut cfg, "0").is_ok());
    assert_eq!(cfg.request_timeout, Some(0));
}
