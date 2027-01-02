use super::*;

#[test]
fn only_the_absent_features_are_reported_missing() {
    let required = ["aes", "avx2", "adx"];
    assert!(missing_features(&required, |_| true).is_empty());
    assert_eq!(
        missing_features(&required, |feature| feature == "aes"),
        ["avx2", "adx"]
    );
}

#[test]
fn every_required_feature_has_a_detector() {
    // The machine running the tests has them all, so an unknown name, which
    // `cpu_has` reports as absent, shows up here.
    assert!(missing_features(REQUIRED_CPU_FEATURES, cpu_has).is_empty());
}

#[test]
fn a_supported_processor_gets_graviolas_key_exchanges() {
    let provider = crypto_provider(&[], true);
    assert_eq!(
        provider.kx_groups.len(),
        rustls_graviola::default_provider().kx_groups.len()
    );
    assert!(handshake(provider).is_ok());
}

#[test]
fn an_unsupported_processor_is_refused_by_name_at_the_handshake() {
    let error = handshake(crypto_provider(&["avx2", "adx"], false)).unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("processor features this machine lacks: avx2, adx"),
        "{error}"
    );
}

#[test]
fn a_processor_only_graviola_refuses_is_refused_too() {
    let error = handshake(crypto_provider(&[], false)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("graviola, reports it as unsupported"),
        "{error}"
    );
}

/// Start a client handshake, which is where rustls first uses the key exchange.
fn handshake(provider: CryptoProvider) -> Result<rustls::ClientConnection, rustls::Error> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let name = "example.com".try_into().expect("a valid server name");
    rustls::ClientConnection::new(Arc::new(config), name)
}

/// Needs the network and no credentials: any HTTP status proves the handshake
/// and the certificate check. Run with `--run-ignored all`.
#[tokio::test]
#[ignore = "reaches the public provider endpoints"]
async fn the_provider_endpoints_complete_a_tls_handshake() {
    let client = client_builder()
        .user_agent("tls-check/1.0")
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("client");
    let mut failed = Vec::new();
    for url in [
        "https://api.openai.com/v1/models",
        "https://api.anthropic.com/v1/models",
        "https://openrouter.ai/api/v1/models",
        "https://api.deepseek.com/models",
        "https://opencode.ai",
        "https://api.x.ai/v1/models",
        "https://models.dev/api.json",
        "https://auth.openai.com/.well-known/openid-configuration",
    ] {
        match client.get(url).send().await {
            Ok(response) => eprintln!("{url}: {}", response.status()),
            Err(error) => failed.push(format!("{url}: {:#}", anyhow::Error::new(error))),
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
