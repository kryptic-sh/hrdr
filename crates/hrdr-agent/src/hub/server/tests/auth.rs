use super::*;

#[tokio::test]
async fn hub_http_api_enforces_bearer_and_tailscale_auth() {
    let http = http_client();

    // 1. Bearer token mode.
    let token = generate_hub_bearer_token();
    let bearer_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        ),
    )
    .await
    .expect("start bearer hub");
    let bearer_base = format!("http://{}", bearer_hub.http_addr());

    // /api/health is lightweight and unauthenticated.
    let health = http
        .get(format!("{bearer_base}/api/health"))
        .send()
        .await
        .expect("GET /api/health");
    assert_eq!(health.status().as_u16(), 200);
    let health_json: Value = health.json().await.expect("health json");
    assert_eq!(health_json, json!({ "ok": true }));

    // Missing token -> 401.
    let missing = http
        .get(format!("{bearer_base}/api/sessions"))
        .send()
        .await
        .expect("missing bearer");
    assert_eq!(missing.status().as_u16(), 401);

    // Wrong token -> 401.
    let wrong = http
        .get(format!("{bearer_base}/api/sessions"))
        .header("Authorization", "Bearer deadbeef")
        .send()
        .await
        .expect("wrong bearer");
    assert_eq!(wrong.status().as_u16(), 401);

    // Valid Authorization header -> 200.
    let ok_header = http
        .get(format!("{bearer_base}/api/sessions"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("valid bearer header");
    assert_eq!(ok_header.status().as_u16(), 200);

    // Query-string token auth -> 400 pointing at Authorization header.
    let ok_query = http
        .get(format!("{bearer_base}/api/sessions?token={token}"))
        .send()
        .await
        .expect("bearer query token");
    assert_eq!(ok_query.status().as_u16(), 400);
    let query_body = ok_query.text().await.expect("query token response body");
    assert!(
        query_body.contains("Authorization: Bearer"),
        "unexpected query-token error body: {query_body}"
    );

    // Bearer mode ignores Tailscale-User-Login.
    let bearer_ts = http
        .get(format!("{bearer_base}/api/sessions"))
        .header("Tailscale-User-Login", "alice@example.com")
        .send()
        .await
        .expect("bearer with tailscale header");
    assert_eq!(bearer_ts.status().as_u16(), 401);

    drop(bearer_hub);

    // 2. Tailscale identity header mode with an exact allowed_user.
    let ts_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            },
        ),
    )
    .await
    .expect("start tailscale hub");
    let ts_base = format!("http://{}", ts_hub.http_addr());

    // Missing Tailscale-User-Login -> 401.
    let ts_missing = http
        .get(format!("{ts_base}/api/sessions"))
        .send()
        .await
        .expect("missing tailscale header");
    assert_eq!(ts_missing.status().as_u16(), 401);

    // Wrong Tailscale-User-Login -> 401.
    let ts_wrong = http
        .get(format!("{ts_base}/api/sessions"))
        .header("Tailscale-User-Login", "mallory@example.com")
        .send()
        .await
        .expect("wrong tailscale user");
    assert_eq!(ts_wrong.status().as_u16(), 401);

    // Whitespace-only Tailscale-User-Login -> 401.
    let (ts_blank_status, _) = send_raw_http(
        ts_hub.http_addr(),
        "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login:    \r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ts_blank_status, 401);

    // Matching Tailscale-User-Login -> 200.
    let ts_ok = http
        .get(format!("{ts_base}/api/sessions"))
        .header("Tailscale-User-Login", "alice@example.com")
        .send()
        .await
        .expect("valid tailscale user");
    assert_eq!(ts_ok.status().as_u16(), 200);

    // 3. Tailscale any-user mode accepts any non-empty login.
    let ts_any_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::TailscaleAnyUser,
        ),
    )
    .await
    .expect("start tailscale any-user hub");
    let ts_any_base = format!("http://{}", ts_any_hub.http_addr());

    let ts_any_missing = http
        .get(format!("{ts_any_base}/api/sessions"))
        .send()
        .await
        .expect("missing any-user tailscale header");
    assert_eq!(ts_any_missing.status().as_u16(), 401);

    let (ts_any_blank_status, _) = send_raw_http(
        ts_any_hub.http_addr(),
        "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login:    \r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(ts_any_blank_status, 401);

    let ts_any_ok = http
        .get(format!("{ts_any_base}/api/sessions"))
        .header("Tailscale-User-Login", "bob@example.com")
        .send()
        .await
        .expect("valid any-user tailscale header");
    assert_eq!(ts_any_ok.status().as_u16(), 200);
}

#[tokio::test]
async fn hub_server_rejects_empty_bearer_token_and_non_loopback_tailscale_auth() {
    assert!(!is_http_authorized(
        &HubHttpAuth::Bearer(String::new()),
        Some("Bearer "),
        None
    ));
    assert!(is_http_authorized(
        &HubHttpAuth::Bearer("tok".to_string()),
        Some("Bearer tok"),
        None
    ));
    assert!(!is_http_authorized(
        &HubHttpAuth::Bearer(String::new()),
        Some("Bearer "),
        Some("alice@example.com")
    ));
    assert!(!is_http_authorized(
        &HubHttpAuth::Tailscale {
            allowed_user: "   ".to_string(),
        },
        None,
        Some("alice@example.com")
    ));
    assert!(!is_http_authorized(
        &HubHttpAuth::TailscaleAnyUser,
        None,
        Some("   ")
    ));
    assert!(is_http_authorized(
        &HubHttpAuth::TailscaleAnyUser,
        None,
        Some("bob@example.com")
    ));

    let empty_err = match HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("   ".to_string()),
        ),
    )
    .await
    {
        Ok(_) => panic!("empty bearer token must be rejected"),
        Err(err) => err,
    };
    assert_eq!(empty_err.kind(), io::ErrorKind::InvalidInput);

    let empty_ts_user_err = match HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Tailscale {
                allowed_user: "  ".to_string(),
            },
        ),
    )
    .await
    {
        Ok(_) => panic!("empty tailscale allowed_user must be rejected"),
        Err(err) => err,
    };
    assert_eq!(empty_ts_user_err.kind(), io::ErrorKind::InvalidInput);

    let non_loopback: SocketAddr = "0.0.0.0:0".parse().unwrap();
    for auth in [
        HubHttpAuth::Tailscale {
            allowed_user: "alice@example.com".to_string(),
        },
        HubHttpAuth::TailscaleAnyUser,
    ] {
        let ts_err = match HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(loopback_addr(), non_loopback, auth),
        )
        .await
        {
            Ok(_) => panic!("non-loopback tailscale auth must be rejected"),
            Err(err) => err,
        };
        assert_eq!(ts_err.kind(), io::ErrorKind::InvalidInput);
        assert!(ts_err.to_string().contains("loopback"), "{ts_err}");
    }

    let conflict_err = match HubServer::start(InstallKey::generate(), {
        let mut cfg = HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::TailscaleAnyUser,
        );
        cfg.allow_insecure_http = true;
        cfg
    })
    .await
    {
        Ok(_) => panic!("allow_insecure_http with tailscale auth must be rejected"),
        Err(err) => err,
    };
    assert_eq!(conflict_err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        conflict_err.to_string().contains("--allow-insecure-http"),
        "{conflict_err}"
    );

    // Validation runs before binding any listener: reusing a bound node
    // address must still report InvalidInput, not AddrInUse.
    let held_listener = TcpListener::bind(loopback_addr())
        .await
        .expect("bind held listener");
    let non_loopback_err = match HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            held_listener.local_addr().expect("held listener addr"),
            non_loopback,
            HubHttpAuth::Bearer("secret-token".to_string()),
        ),
    )
    .await
    {
        Ok(_) => panic!("non-loopback cleartext bearer must be rejected"),
        Err(err) => err,
    };
    assert_eq!(non_loopback_err.kind(), io::ErrorKind::InvalidInput);
    let message = non_loopback_err.to_string();
    assert!(message.contains("loopback"), "{message}");
    assert!(message.contains("TLS reverse proxy"), "{message}");
    assert!(message.contains("--allow-insecure-http"), "{message}");

    // Explicit opt-in allows cleartext bearer on a non-loopback address.
    let mut insecure_cfg = HubServerConfig::new(
        loopback_addr(),
        non_loopback,
        HubHttpAuth::Bearer("secret-token".to_string()),
    );
    insecure_cfg.allow_insecure_http = true;
    let insecure_hub = HubServer::start(InstallKey::generate(), insecure_cfg)
        .await
        .expect("opt-in non-loopback bearer hub should start");
    assert!(
        !insecure_hub.http_addr().ip().is_loopback(),
        "opt-in hub should bind non-loopback, got {}",
        insecure_hub.http_addr()
    );
    let resp = http_client()
        .get(format!(
            "http://127.0.0.1:{}/api/sessions",
            insecure_hub.http_addr().port()
        ))
        .header("Authorization", "Bearer secret-token")
        .send()
        .await
        .expect("GET sessions on opt-in hub");
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn hub_server_enforces_allowed_node_fingerprints_allowlist() {
    let hub_key = InstallKey::generate();
    let allowed_node_key = InstallKey::generate();
    let unpinned_node_key = InstallKey::generate();
    let allowed_fp = fingerprint_from_bytes(&allowed_node_key.noise_keypair().public);
    let token = generate_hub_bearer_token();

    let mut cfg = HubServerConfig::new(
        loopback_addr(),
        loopback_addr(),
        HubHttpAuth::Bearer(token.clone()),
    );
    cfg.allowed_node_fingerprints = HashSet::from([allowed_fp.clone()]);

    let server = HubServer::start(hub_key, cfg)
        .await
        .expect("start allowlisted hub server");

    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };

    // Pinned node connects cleanly.
    let allowed_client = HubClient::start(
        allowed_node_key,
        client_cfg.clone(),
        sample_registration("sess-allowed"),
    );
    timeout(Duration::from_secs(5), async {
        loop {
            if allowed_client.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pinned node should connect");

    // Unpinned node is refused during Noise IK handshake.
    let unpinned_client = HubClient::start(
        unpinned_node_key,
        client_cfg,
        sample_registration("sess-unpinned"),
    );
    timeout(Duration::from_secs(5), async {
        loop {
            match unpinned_client.status() {
                HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                HubConnectionStatus::Connected => {
                    panic!("unpinned node must never connect to allowlisted hub")
                }
                _ => sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("unpinned node should be rejected and enter reconnecting");

    let http = http_client();
    let resp = http
        .get(format!("http://{}/api/sessions", server.http_addr()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/sessions");
    assert_eq!(resp.status().as_u16(), 200);
    let sessions: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "sess-allowed");
    assert_eq!(sessions[0].node_fingerprint, allowed_fp);
    assert_eq!(
        sessions[0].hub_session_id,
        derive_hub_session_id(&allowed_fp, "sess-allowed")
    );
}

#[test]
fn allow_peers_accepts_only_paired_peers() {
    let paired_key = InstallKey::generate();
    let other_key = InstallKey::generate();
    let paired_fp = node_fingerprint(&paired_key);
    let peer =
        |name: &str, public_key: Option<String>, noise_public_key: Option<String>| PeerConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port: 45850,
            public_key,
            noise_public_key,
            transport: crate::messaging::peers::PeerTransport::default(),
        };
    let peers = vec![
        peer(
            "paired",
            Some(paired_key.public_key_b64()),
            Some(paired_key.noise_keypair().public_key_b64()),
        ),
        peer(
            "noise-only",
            None,
            Some(other_key.noise_keypair().public_key_b64()),
        ),
        peer("install-only", Some(other_key.public_key_b64()), None),
        peer(
            "invalid-noise",
            Some(other_key.public_key_b64()),
            Some("not-a-key".to_string()),
        ),
        peer(
            "invalid-install",
            Some("not-a-key".to_string()),
            Some(other_key.noise_keypair().public_key_b64()),
        ),
    ];
    let mut cfg = HubServerConfig::new(
        loopback_addr(),
        loopback_addr(),
        HubHttpAuth::Bearer("tok".to_string()),
    );
    assert!(cfg.allowed_node_fingerprints.is_empty());
    cfg.allow_peers(&peers);
    assert_eq!(cfg.allowed_node_fingerprints, HashSet::from([paired_fp]));
}

#[tokio::test]
async fn default_hub_config_rejects_all_nodes() {
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        ),
    )
    .await
    .expect("empty-allowlist hub still starts for HTTP-only use");

    let node_key = InstallKey::generate();
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let client = HubClient::start(
        node_key,
        client_cfg,
        sample_registration("sess-default-rejected"),
    );
    timeout(Duration::from_secs(5), async {
        loop {
            match client.status() {
                HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                HubConnectionStatus::Connected => {
                    panic!("node must not connect to a default fail-closed hub")
                }
                _ => sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("default hub must reject node and drive client to reconnecting");

    let resp = http_client()
        .get(format!("http://{}/api/sessions", server.http_addr()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/sessions");
    assert_eq!(resp.status().as_u16(), 200);
    let sessions: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn hub_http_rejects_duplicate_identity_headers_and_query_tokens() {
    let token = generate_hub_bearer_token();
    let bearer_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        ),
    )
    .await
    .expect("start bearer hub");
    let bearer_addr = bearer_hub.http_addr();

    let duplicate_auth = format!(
        "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nauthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    let (status, body) = send_raw_http(bearer_addr, &duplicate_auth).await;
    assert_eq!(status, 400);
    assert!(
        body.contains("duplicate Authorization header"),
        "unexpected duplicate-auth body: {body}"
    );

    for (request, needle) in [
        (
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nHeader : value\r\nConnection: close\r\n\r\n",
            "invalid header name",
        ),
        (
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\n Authorization: Bearer tok\r\nConnection: close\r\n\r\n",
            "obs-fold header continuation",
        ),
        (
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\n\tAuthorization: Bearer tok\r\nConnection: close\r\n\r\n",
            "obs-fold header continuation",
        ),
    ] {
        let (status, body) = send_raw_http(bearer_addr, request).await;
        assert_eq!(status, 400, "request={request:?}");
        assert!(
            body.contains(needle),
            "unexpected strict-header body for {request:?}: {body}"
        );
    }

    for path in [
        format!("/api/health?token={token}"),
        format!("/api/sessions?foo=bar&token={token}"),
        format!("/api/sessions?%74oken={token}"),
        format!("/api/sessions/hs_fake/stream?token={token}"),
    ] {
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        let (status, body) = send_raw_http(bearer_addr, &request).await;
        assert_eq!(status, 400, "path={path}");
        assert!(
            body.contains("Authorization: Bearer"),
            "unexpected query-token body for {path}: {body}"
        );
    }

    let ts_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            },
        ),
    )
    .await
    .expect("start tailscale hub");
    let duplicate_ts = "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: alice@example.com\r\ntailscale-user-login: alice@example.com\r\nConnection: close\r\n\r\n";
    let (status, body) = send_raw_http(ts_hub.http_addr(), duplicate_ts).await;
    assert_eq!(status, 400);
    assert!(
        body.contains("duplicate Tailscale-User-Login header"),
        "unexpected duplicate-ts body: {body}"
    );

    let ts_query = format!(
        "GET /api/sessions?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: alice@example.com\r\nConnection: close\r\n\r\n"
    );
    let (status, body) = send_raw_http(ts_hub.http_addr(), &ts_query).await;
    assert_eq!(status, 400);
    assert!(
        body.contains("Tailscale-User-Login"),
        "tailscale query-token error should name its auth mode: {body}"
    );
    assert!(
        !body.contains("Authorization: Bearer"),
        "tailscale query-token error must not suggest bearer auth: {body}"
    );
}

#[tokio::test]
async fn hub_server_trims_padded_bearer_and_tailscale_config() {
    let bearer_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("  padded-token  ".to_string()),
        ),
    )
    .await
    .expect("start padded bearer hub");
    let resp = http_client()
        .get(format!("http://{}/api/sessions", bearer_hub.http_addr()))
        .header("Authorization", "Bearer padded-token")
        .send()
        .await
        .expect("GET sessions with trimmed bearer");
    assert_eq!(resp.status().as_u16(), 200);

    let ts_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Tailscale {
                allowed_user: "  alice@example.com  ".to_string(),
            },
        ),
    )
    .await
    .expect("start padded tailscale hub");
    let resp = http_client()
        .get(format!("http://{}/api/sessions", ts_hub.http_addr()))
        .header("Tailscale-User-Login", "alice@example.com")
        .send()
        .await
        .expect("GET sessions with trimmed tailscale user");
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn hub_http_auth_exposes_mode_metadata_without_secrets() {
    let token = generate_hub_bearer_token();
    let bearer_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        ),
    )
    .await
    .expect("start bearer hub");
    let http = http_client();

    let bearer_base = format!("http://{}", bearer_hub.http_addr());
    let resp = http
        .get(format!("{bearer_base}/api/auth"))
        .send()
        .await
        .expect("GET bearer /api/auth");
    assert_eq!(resp.status().as_u16(), 200);
    assert!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json")),
        "expected JSON content-type"
    );
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body = resp.text().await.expect("bearer /api/auth body");
    assert!(!body.contains(&token), "auth metadata must not leak token");
    let json: Value = serde_json::from_str(&body).expect("auth metadata JSON");
    assert_eq!(json, json!({ "mode": "bearer" }));

    let sessions_without_auth = http
        .get(format!("{bearer_base}/api/sessions"))
        .send()
        .await
        .expect("GET /api/sessions without auth");
    assert_eq!(sessions_without_auth.status().as_u16(), 401);

    let query_auth = http
        .get(format!("{bearer_base}/api/auth?token={token}"))
        .send()
        .await
        .expect("GET /api/auth?token=");
    assert_eq!(query_auth.status().as_u16(), 400);
    let query_body = query_auth.text().await.expect("query auth body");
    assert!(
        query_body.contains("Authorization: Bearer"),
        "bearer query-token error must name its auth mode: {query_body}"
    );

    let post_auth = http
        .post(format!("{bearer_base}/api/auth"))
        .send()
        .await
        .expect("POST /api/auth");
    assert_eq!(post_auth.status().as_u16(), 405);

    let allowed_user = "alice-secret@example.com".to_string();
    let tailscale_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Tailscale {
                allowed_user: allowed_user.clone(),
            },
        ),
    )
    .await
    .expect("start tailscale hub");
    let tailscale_base = format!("http://{}", tailscale_hub.http_addr());
    let resp = http
        .get(format!("{tailscale_base}/api/auth"))
        .send()
        .await
        .expect("GET tailscale /api/auth");
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body = resp.text().await.expect("tailscale /api/auth body");
    assert!(
        !body.contains(&allowed_user) && !body.contains("alice-secret"),
        "auth metadata must not leak allowed_user"
    );
    let json: Value = serde_json::from_str(&body).expect("tailscale auth metadata JSON");
    assert_eq!(json, json!({ "mode": "tailscale" }));

    let tailscale_sessions = http
        .get(format!("{tailscale_base}/api/sessions"))
        .send()
        .await
        .expect("GET tailscale /api/sessions without header");
    assert_eq!(tailscale_sessions.status().as_u16(), 401);

    let tailscale_query = http
        .get(format!("{tailscale_base}/api/auth?token={token}"))
        .send()
        .await
        .expect("GET tailscale /api/auth?token=");
    assert_eq!(tailscale_query.status().as_u16(), 400);
    let tailscale_query_body = tailscale_query.text().await.expect("tailscale query body");
    assert!(
        tailscale_query_body.contains("Tailscale-User-Login"),
        "tailscale query-token error must name its auth mode: {tailscale_query_body}"
    );
    assert!(
        !tailscale_query_body.contains("Authorization: Bearer"),
        "tailscale query-token error must not suggest bearer auth: {tailscale_query_body}"
    );

    let tailscale_post = http
        .post(format!("{tailscale_base}/api/auth"))
        .send()
        .await
        .expect("POST tailscale /api/auth");
    assert_eq!(tailscale_post.status().as_u16(), 405);

    let tailscale_any_hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::TailscaleAnyUser,
        ),
    )
    .await
    .expect("start tailscale any-user hub");
    let tailscale_any_base = format!("http://{}", tailscale_any_hub.http_addr());
    let resp = http
        .get(format!("{tailscale_any_base}/api/auth"))
        .send()
        .await
        .expect("GET tailscale-any /api/auth");
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = resp.text().await.expect("tailscale-any /api/auth body");
    let json: Value = serde_json::from_str(&body).expect("tailscale-any auth metadata JSON");
    assert_eq!(json, json!({ "mode": "tailscale" }));
}
