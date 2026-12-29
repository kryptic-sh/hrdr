//! Redaction of configured credentials from text that may reach a frontend or
//! the model (provider error bodies, tool failures, event records).

use crate::config::ZEN_PUBLIC_API_KEY;
use crate::{
    AgentConfig,
    BUILTIN_PROVIDERS,
    load_auth_tokens,
    resolve_api_key,
    resolve_provider_in,
};

/// The shortest secret substituted in error text. Short values are likely
/// ordinary words or single characters and would shred unrelated messages.
const MIN_SECRET_LEN: usize = 4;

/// Append `value` to `secrets` when it is long enough to be a credential and
/// not already listed.
pub(crate) fn push_secret(secrets: &mut Vec<String>, value: &str) {
    if value.len() >= MIN_SECRET_LEN
        && value != ZEN_PUBLIC_API_KEY
        && !secrets.iter().any(|seen| seen == value)
    {
        secrets.push(value.to_string());
    }
}

/// Replace every configured secret in `text` with `[redacted]`.
///
/// Secrets are matched longest first so a shorter key cannot leave part of a
/// longer one behind. Empty and very short values are ignored.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut ordered: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|secret| secret.len() >= MIN_SECRET_LEN)
        .collect();
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    ordered.dedup();
    let mut redacted = text.to_string();
    for secret in ordered {
        if redacted.contains(secret) {
            redacted = redacted.replace(secret, "[redacted]");
        }
    }
    redacted
}

/// Whether an env var name looks like one that holds a credential.
fn env_name_holds_credential(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "auth",
        "credential",
        "bearer",
        "api",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
}

/// Every credential value known to `config`: the resolved API key, extra
/// provider/header values, per-provider inline keys, headers and ACP env
/// values, MCP server headers and env values, `key_env` variables that are
/// set, every configured or built-in provider's resolved key (including the
/// `/login` store), and stored tokens.
pub fn secrets_from_config(config: &AgentConfig) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(key) = &config.api_key {
        push_secret(&mut secrets, key);
    }
    for (_, value) in &config.headers {
        push_secret(&mut secrets, value);
    }
    for server in &config.mcp {
        for value in server.headers.values() {
            push_secret(&mut secrets, value);
        }
        for (name, value) in &server.env {
            if env_name_holds_credential(name) {
                push_secret(&mut secrets, value);
            }
        }
    }
    for provider in config.providers.values() {
        if let Some(key) = &provider.api_key {
            push_secret(&mut secrets, key);
        }
        for value in provider.headers.values() {
            push_secret(&mut secrets, value);
        }
        for (name, value) in &provider.env {
            if env_name_holds_credential(name) {
                push_secret(&mut secrets, value);
            }
        }
        if let Some(var) = &provider.key_env
            && let Ok(value) = std::env::var(var)
        {
            push_secret(&mut secrets, &value);
        }
    }
    let provider_names = config
        .providers
        .keys()
        .map(String::as_str)
        .chain(BUILTIN_PROVIDERS.iter().copied());
    for name in provider_names {
        if let Some(resolved) = resolve_provider_in(&config.providers, name)
            && let Some(key) = resolve_api_key(name, &resolved, None, None)
        {
            push_secret(&mut secrets, &key);
        }
    }
    for token in load_auth_tokens().values() {
        push_secret(&mut secrets, token);
    }
    secrets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderConfig;

    /// Restores an environment variable on drop, including while unwinding.
    struct EnvGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(name);
            // SAFETY: env-mutating tests hold the test-support ENV_LOCK through
            // `with_test_env`, and the guard restores the value before the lock
            // is released.
            unsafe { std::env::set_var(name, value) };
            Self { name, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: see `EnvGuard::set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    #[test]
    fn longer_secret_is_replaced_whole_and_short_values_are_ignored() {
        let secrets = vec!["sk-abcdef".to_string(), "abc".to_string(), "x".to_string()];
        let redacted = redact_secrets("key sk-abcdef and abc", &secrets);
        assert_eq!(redacted, "key [redacted] and abc");
    }

    #[test]
    fn inline_api_key_is_collected_and_public_literal_is_skipped() {
        hrdr_test_support::with_test_env(|_| {
            let mut config = AgentConfig::default();
            let key = "sk-inline-config-secret-0123456789";
            config.api_key = Some(key.to_string());
            let secrets = secrets_from_config(&config);
            assert!(secrets.iter().any(|secret| secret == key), "{secrets:?}");
            assert_eq!(
                redact_secrets(&format!("failed with {key}"), &secrets),
                "failed with [redacted]"
            );

            config.api_key = Some("public".to_string());
            let secrets = secrets_from_config(&config);
            assert!(
                !secrets.iter().any(|secret| secret == "public"),
                "{secrets:?}"
            );
        });
    }

    #[test]
    fn header_values_in_config_and_provider_are_collected() {
        hrdr_test_support::with_test_env(|_| {
            let config_header = "config-header-secret-0123456789";
            let provider_header = "provider-header-secret-0123456789";
            let mut config = AgentConfig::default();
            config
                .headers
                .push(("X-Config-Token".to_string(), config_header.to_string()));
            config.providers.insert(
                "mock".to_string(),
                ProviderConfig {
                    base_url: "http://127.0.0.1:9/v1".to_string(),
                    headers: [("X-Provider-Token".to_string(), provider_header.to_string())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            );
            let secrets = secrets_from_config(&config);
            for header in [config_header, provider_header] {
                assert!(
                    secrets.iter().any(|secret| secret == header),
                    "{header} missing from {secrets:?}"
                );
                let redacted = redact_secrets(&format!("header {header}"), &secrets);
                assert_eq!(redacted, "header [redacted]");
            }
        });
    }

    #[test]
    fn key_env_variable_value_is_collected_for_redaction() {
        hrdr_test_support::with_test_env(|_| {
            const VAR: &str = "HRDR_TEST_REDACT_KEY_ENV";
            const KEY: &str = "sk-key-env-secret-0123456789";
            let mut config = AgentConfig::default();
            config.providers.insert(
                "mock".to_string(),
                ProviderConfig {
                    base_url: "http://127.0.0.1:9/v1".to_string(),
                    key_env: Some(VAR.to_string()),
                    ..Default::default()
                },
            );
            let guard = EnvGuard::set(VAR, KEY);
            let secrets = secrets_from_config(&config);
            drop(guard);
            assert!(
                secrets.iter().any(|secret| secret == KEY),
                "key_env value missing from {secrets:?}"
            );
            assert_eq!(
                redact_secrets(&format!("echoed {KEY}"), &secrets),
                "echoed [redacted]"
            );
        });
    }

    #[test]
    fn mcp_server_headers_and_env_are_collected_for_redaction() {
        hrdr_test_support::with_test_env(|_| {
            let header_secret = "mcp-header-secret-0123456789";
            let env_secret = "mcp-env-secret-0123456789";
            let mut config = AgentConfig::default();
            config.mcp.push(crate::McpServerConfig {
                name: "probe".to_string(),
                command: Some("probe-mcp".to_string()),
                args: Vec::new(),
                env: [("PROBE_TOKEN".to_string(), env_secret.to_string())]
                    .into_iter()
                    .collect(),
                url: None,
                transport: None,
                headers: [("Authorization".to_string(), header_secret.to_string())]
                    .into_iter()
                    .collect(),
                disabled: false,
            });
            let secrets = secrets_from_config(&config);
            for secret in [header_secret, env_secret] {
                assert!(
                    secrets.iter().any(|seen| seen == secret),
                    "{secret} missing from {secrets:?}"
                );
                assert_eq!(
                    redact_secrets(&format!("mcp failed with {secret}"), &secrets),
                    "mcp failed with [redacted]"
                );
            }
        });
    }

    #[test]
    fn provider_env_values_are_collected_for_redaction() {
        hrdr_test_support::with_test_env(|_| {
            let env_secret = "provider-env-secret-0123456789";
            let mut config = AgentConfig::default();
            config.providers.insert(
                "mock".to_string(),
                ProviderConfig {
                    base_url: "http://127.0.0.1:9/v1".to_string(),
                    env: [("MOCK_TOKEN".to_string(), env_secret.to_string())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            );
            let secrets = secrets_from_config(&config);
            assert!(
                secrets.iter().any(|seen| seen == env_secret),
                "{env_secret} missing from {secrets:?}"
            );
            assert_eq!(
                redact_secrets(&format!("echoed {env_secret}"), &secrets),
                "echoed [redacted]"
            );
        });
    }

    #[test]
    fn builtin_provider_key_env_value_is_resolved_and_collected() {
        hrdr_test_support::with_test_env(|_| {
            const KEY: &str = "sk-builtin-openai-secret-0123456789";
            let config = AgentConfig::default();
            let guard = EnvGuard::set("OPENAI_API_KEY", KEY);
            let secrets = secrets_from_config(&config);
            drop(guard);
            assert!(
                secrets.iter().any(|seen| seen == KEY),
                "built-in key_env value missing from {secrets:?}"
            );
            assert_eq!(
                redact_secrets(&format!("echoed {KEY}"), &secrets),
                "echoed [redacted]"
            );
        });
    }

    #[test]
    fn stored_auth_token_is_collected_for_redaction() {
        hrdr_test_support::with_test_env(|_| {
            const TOKEN: &str = "sk-stored-auth-token-0123456789";
            crate::save_auth_token("openai", TOKEN, true).expect("store auth token");
            let config = AgentConfig::default();
            let secrets = secrets_from_config(&config);
            assert!(
                secrets.iter().any(|seen| seen == TOKEN),
                "stored auth token missing from {secrets:?}"
            );
            assert_eq!(
                redact_secrets(&format!("echoed {TOKEN}"), &secrets),
                "echoed [redacted]"
            );
        });
    }

    #[test]
    fn ordinary_env_values_are_not_collected_but_credential_env_names_are() {
        hrdr_test_support::with_test_env(|_| {
            let mcp_secret = "mcp-token-secret-0123456789";
            let provider_secret = "provider-api-secret-0123456789";
            let mut config = AgentConfig::default();
            config.mcp.push(crate::McpServerConfig {
                name: "probe".to_string(),
                command: Some("probe-mcp".to_string()),
                args: Vec::new(),
                env: [
                    ("NODE_ENV".to_string(), "production".to_string()),
                    ("LOG_LEVEL".to_string(), "debug".to_string()),
                    ("MCP_API_TOKEN".to_string(), mcp_secret.to_string()),
                ]
                .into_iter()
                .collect(),
                url: None,
                transport: None,
                headers: std::collections::HashMap::new(),
                disabled: false,
            });
            config.providers.insert(
                "mock".to_string(),
                ProviderConfig {
                    base_url: "http://127.0.0.1:9/v1".to_string(),
                    env: [
                        ("NODE_ENV".to_string(), "production".to_string()),
                        ("LOG_LEVEL".to_string(), "debug".to_string()),
                        ("PROVIDER_SECRET".to_string(), provider_secret.to_string()),
                    ]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
            );
            let secrets = secrets_from_config(&config);
            for ordinary in ["production", "debug"] {
                assert!(
                    !secrets.iter().any(|seen| seen == ordinary),
                    "ordinary env value {ordinary} must not be redacted: {secrets:?}"
                );
            }
            for credential in [mcp_secret, provider_secret] {
                assert!(
                    secrets.iter().any(|seen| seen == credential),
                    "credential env value {credential} missing from {secrets:?}"
                );
            }
        });
    }
}
