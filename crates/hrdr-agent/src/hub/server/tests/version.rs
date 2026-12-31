use super::*;

async fn raw_response_head(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect raw http");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw http request");
    stream.flush().await.expect("flush raw http request");
    let mut reader = tokio::io::BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .expect("read raw http head");
        assert!(n > 0, "unexpected eof before the header end: {head:?}");
        if line == "\r\n" {
            return head;
        }
        head.push_str(&line);
    }
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

fn response_build_version(resp: &reqwest::Response) -> Option<&str> {
    resp.headers()
        .get(HUB_BUILD_VERSION_HEADER)
        .and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn every_hub_http_response_carries_the_configured_build_version() {
    let http = http_client();
    let token = generate_hub_bearer_token();
    let build_version: HubBuildVersion = "0.99.0+abc1234".parse().expect("parse build version");
    let mut config =
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), Vec::<String>::new());
    config.build_version = build_version.clone();
    let server = HubServer::start(InstallKey::generate(), config)
        .await
        .expect("start hub server");
    let base_url = format!("http://{}", server.http_addr());
    let expected = build_version.as_str();

    // API JSON responses.
    let health = http
        .get(format!("{base_url}/api/health"))
        .send()
        .await
        .expect("GET /api/health");
    assert_eq!(health.status().as_u16(), 200);
    assert_eq!(response_build_version(&health), Some(expected));

    let sessions = http
        .get(format!("{base_url}/api/sessions"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/sessions");
    assert_eq!(sessions.status().as_u16(), 200);
    assert_eq!(response_build_version(&sessions), Some(expected));

    // Static PWA shell, session deep links, service worker and hashed assets.
    let (asset_path, _, _) = HUB_PWA_ASSETS.first().expect("embedded PWA assets");
    for path in [
        "/",
        "/index.html",
        "/hs_a",
        "/sw.js",
        "/manifest.webmanifest",
        asset_path,
    ] {
        let resp = http
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .expect("GET static PWA response");
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        assert_eq!(response_build_version(&resp), Some(expected), "{path}");
    }

    // Error responses: 401 unauthorized, 404 unknown route, 405 wrong method.
    let unauthorized = http
        .get(format!("{base_url}/api/sessions"))
        .send()
        .await
        .expect("GET /api/sessions without auth");
    assert_eq!(unauthorized.status().as_u16(), 401);
    assert_eq!(response_build_version(&unauthorized), Some(expected));

    let not_found = http
        .get(format!("{base_url}/api/not-a-route"))
        .send()
        .await
        .expect("GET unknown route");
    assert_eq!(not_found.status().as_u16(), 404);
    assert_eq!(response_build_version(&not_found), Some(expected));

    let wrong_method = http
        .post(format!("{base_url}/api/health"))
        .send()
        .await
        .expect("POST /api/health");
    assert_eq!(wrong_method.status().as_u16(), 405);
    assert_eq!(response_build_version(&wrong_method), Some(expected));

    // 400 Bad Request: the query-string token refusal runs before routing.
    let query_token_head = raw_response_head(
        server.http_addr(),
        &format!(
            "GET /api/sessions?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    )
    .await;
    assert!(
        query_token_head.starts_with("HTTP/1.1 400 Bad Request"),
        "{query_token_head}"
    );
    assert_eq!(
        header_value(&query_token_head, HUB_BUILD_VERSION_HEADER),
        Some(expected),
        "{query_token_head}"
    );

    // SSE stream head, for a session that exists and for one that does not.
    let (hub_id, _command_rx) = register_test_session(&server.state, "sess-version");
    let stream_head = raw_response_head(
        server.http_addr(),
        &format!(
            "GET /api/sessions/{hub_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    )
    .await;
    assert!(stream_head.starts_with("HTTP/1.1 200 OK"), "{stream_head}");
    assert_eq!(
        header_value(&stream_head, HUB_BUILD_VERSION_HEADER),
        Some(expected),
        "{stream_head}"
    );

    let missing_head = raw_response_head(
        server.http_addr(),
        &format!(
            "GET /api/sessions/hs_missing/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    )
    .await;
    assert!(
        missing_head.starts_with("HTTP/1.1 404 Not Found"),
        "{missing_head}"
    );
    assert_eq!(
        header_value(&missing_head, HUB_BUILD_VERSION_HEADER),
        Some(expected),
        "{missing_head}"
    );
}

#[tokio::test]
async fn hub_responses_report_the_default_build_version_without_configuration() {
    let http = http_client();
    let server = HubServer::start(
        InstallKey::generate(),
        config_allowing_nodes(
            HubHttpAuth::Bearer(generate_hub_bearer_token()),
            Vec::<String>::new(),
        ),
    )
    .await
    .expect("start hub server");
    let base_url = format!("http://{}", server.http_addr());

    for path in ["/api/health", "/"] {
        let resp = http
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .expect("GET hub response");
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        assert_eq!(
            response_build_version(&resp),
            Some(DEFAULT_HUB_BUILD_VERSION),
            "{path}"
        );
    }
}

#[test]
fn hub_config_defaults_to_the_crate_build_version() {
    let config = HubServerConfig::new(
        loopback_addr(),
        loopback_addr(),
        HubHttpAuth::Bearer("tok".to_string()),
    );
    assert_eq!(config.build_version, HubBuildVersion::default());
    assert_eq!(config.build_version.as_str(), DEFAULT_HUB_BUILD_VERSION);
    assert_eq!(
        DEFAULT_HUB_BUILD_VERSION,
        format!("{}+unknown", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn hub_build_version_parse_accepts_semver_with_commit_and_rejects_header_splitting() {
    let parsed: HubBuildVersion = "  0.39.0+4f2a1c9  ".parse().expect("parse build version");
    assert_eq!(parsed.as_str(), "0.39.0+4f2a1c9");
    assert_eq!(parsed.to_string(), "0.39.0+4f2a1c9");

    for raw in [
        "",
        "   ",
        "0.39.0\r\nX-Evil: 1",
        "0.39.0 0.40.0",
        "0.39.0\u{7}",
    ] {
        let parsed = raw.parse::<HubBuildVersion>();
        assert!(parsed.is_err(), "{raw:?} must be rejected");
    }
}
