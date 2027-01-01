use super::*;

fn pwa_html_asset_paths(html: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for prefix in ["src=\"/assets/", "href=\"/assets/"] {
        let mut search = html;
        while let Some(position) = search.find(prefix) {
            let path_start = position + prefix.len() - "/assets/".len();
            let rest = &search[path_start..];
            let end = rest.find('"').expect("unterminated asset attribute");
            paths.push(rest[..end].to_string());
            search = &search[position + prefix.len()..];
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

fn pwa_expected_content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("json") | Some("webmanifest") => "application/json; charset=utf-8",
        _ => panic!("unexpected built PWA asset extension: {path}"),
    }
}

fn embedded_pwa_asset(path: &str) -> (&'static str, &'static [u8]) {
    HUB_PWA_ASSETS
        .iter()
        .find(|(asset_path, _, _)| *asset_path == path)
        .map(|(_, content_type, bytes)| (*content_type, *bytes))
        .unwrap_or_else(|| panic!("missing embedded PWA asset {path}"))
}

/// Attribute names that inline a style or event handler, parsed
/// quote-aware and skipping comments, doctypes, processing instructions
/// and closing tags.
fn inline_style_or_event_attrs(html: &str) -> Vec<String> {
    let bytes = html.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            let Some(end) = html[i + 4..].find("-->") else {
                break;
            };
            i += 4 + end + 3;
            continue;
        }
        if html[i..].starts_with("</") || html[i..].starts_with("<!") || html[i..].starts_with("<?")
        {
            let Some(end) = html[i..].find('>') else {
                break;
            };
            i += end + 1;
            continue;
        }
        let mut j = i + 1;
        if j >= bytes.len() || !bytes[j].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        while j < bytes.len()
            && !bytes[j].is_ascii_whitespace()
            && bytes[j] != b'>'
            && bytes[j] != b'/'
        {
            j += 1;
        }
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            if bytes[j] == b'>' {
                j += 1;
                break;
            }
            if bytes[j] == b'/' {
                j += 1;
                continue;
            }
            let name_start = j;
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && bytes[j] != b'='
                && bytes[j] != b'>'
                && bytes[j] != b'/'
            {
                j += 1;
            }
            if j == name_start {
                j += 1;
                continue;
            }
            let name = html[name_start..j].to_ascii_lowercase();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    j += 1;
                    while j < bytes.len() && bytes[j] != quote {
                        j += 1;
                    }
                    if j < bytes.len() {
                        j += 1;
                    }
                } else {
                    while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                        j += 1;
                    }
                }
            }
            let is_event = name.len() > 2
                && name.starts_with("on")
                && name[2..].bytes().all(|b| b.is_ascii_alphabetic());
            if name == "style" || is_event {
                found.push(name);
            }
        }
        i = j;
    }
    found
}

#[test]
fn pwa_inline_attribute_scanner_catches_spaced_and_quoted_forms() {
    assert_eq!(
        inline_style_or_event_attrs("<div style = \"color:red\">"),
        ["style"]
    );
    assert_eq!(
        inline_style_or_event_attrs("<div onclick = \"x()\">"),
        ["onclick"]
    );
    assert_eq!(
        inline_style_or_event_attrs("<div STYLE = 'x' ONLOAD = \"y()\">"),
        ["style", "onload"]
    );
    assert!(
        inline_style_or_event_attrs("<div title=\"a onclick=x style=y\">").is_empty(),
        "quoted attribute values must not trip the scanner"
    );
    assert!(
        inline_style_or_event_attrs(
            "<!-- <div onclick=\"x()\"> --><!doctype html><div data-style=\"onclick=x\" title=\"a > b\"></div>"
        )
        .is_empty(),
        "comments, doctypes and non-handler attributes must not trip the scanner"
    );
    assert_eq!(
        inline_style_or_event_attrs("<div\n  onclick = \"x()\"\n  style = \"y\" >"),
        ["onclick", "style"]
    );
}

#[tokio::test]
async fn hub_serves_embedded_pwa_and_webmanifest_with_security_headers() {
    let token = generate_hub_bearer_token();
    let hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(loopback_addr(), loopback_addr(), HubHttpAuth::Bearer(token)),
    )
    .await
    .expect("start hub server");

    let http = http_client();
    let base_url = format!("http://{}", hub.http_addr());

    for path in ["/", "/index.html"] {
        let resp = http
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .expect("GET PWA shell");
        assert_eq!(resp.status().as_u16(), 200, "path={path}");
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.starts_with("text/html"),
            "expected text/html for {path}, got {ct:?}"
        );
        let csp = resp
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(csp, HUB_PWA_CSP);
        let nosniff = resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(nosniff, "nosniff");
        let cache_control = resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(cache_control, "no-cache");

        let body = resp.text().await.expect("PWA html body");
        assert_eq!(body, HUB_PWA_HTML);
        assert!(body.contains("hrdr hub"), "missing title in {path}");
        assert!(body.contains("<link rel=\"manifest\" href=\"/manifest.webmanifest\""));
        assert!(body.contains("<link rel=\"icon\" href=\"/icon-192.png\""));
        assert!(
            body.contains(
                "<link rel=\"apple-touch-icon\" sizes=\"180x180\" href=\"/icon-180.png\""
            )
        );
        assert!(
            !body.contains("<style"),
            "built PWA shell must not contain inline styles"
        );
        let inline_attrs = inline_style_or_event_attrs(&body);
        assert!(
            inline_attrs.is_empty(),
            "built PWA shell must not contain inline style or event-handler attributes: {inline_attrs:?}"
        );
        let script_tags: Vec<&str> = body
            .split("<script")
            .skip(1)
            .map(|rest| rest.split('>').next().unwrap_or(""))
            .collect();
        assert!(
            !script_tags.is_empty(),
            "built PWA shell must load its compiled script"
        );
        for tag in &script_tags {
            assert!(
                tag.contains("src=\"/assets/"),
                "every script tag must be an external built asset: {tag:?}"
            );
        }
        let asset_paths = pwa_html_asset_paths(&body);
        assert!(
            asset_paths.iter().any(|asset| asset.ends_with(".js")),
            "built PWA shell must reference a JS bundle"
        );
        assert!(
            asset_paths.iter().any(|asset| asset.ends_with(".css")),
            "built PWA shell must reference a CSS bundle"
        );
        let mut embedded_assets: Vec<String> = HUB_PWA_ASSETS
            .iter()
            .map(|(asset_path, _, _)| (*asset_path).to_string())
            .collect();
        embedded_assets.sort();
        for page_asset in &asset_paths {
            assert!(
                embedded_assets.contains(page_asset),
                "index.html references {page_asset}, which is not an embedded built asset"
            );
        }
        let transcript_core_assets: Vec<&String> = embedded_assets
            .iter()
            .filter(|asset| asset.starts_with("/assets/transcript_core"))
            .collect();
        assert!(
            transcript_core_assets
                .iter()
                .any(|asset| asset.ends_with(".wasm")),
            "embedded assets must include the transcript-core wasm module: {embedded_assets:?}"
        );
        assert!(
            transcript_core_assets
                .iter()
                .any(|asset| asset.ends_with(".js")),
            "embedded assets must include the transcript-core glue script: {embedded_assets:?}"
        );

        // Every embedded asset is served, including the content-hashed
        // transcript-core pair that the app loads at runtime and index.html
        // does not name.
        for asset_path in &embedded_assets {
            let (embedded_type, expected_bytes) = embedded_pwa_asset(asset_path);
            let expected_type = pwa_expected_content_type(asset_path);
            assert_eq!(
                embedded_type, expected_type,
                "embedded content-type mapping for {asset_path}"
            );
            let asset_resp = http
                .get(format!("{base_url}{asset_path}"))
                .send()
                .await
                .unwrap_or_else(|err| panic!("GET {asset_path}: {err}"));
            assert_eq!(asset_resp.status().as_u16(), 200, "GET {asset_path}");
            assert_eq!(
                asset_resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some(expected_type),
                "content-type for {asset_path}"
            );
            assert_eq!(
                asset_resp
                    .headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some(HUB_PWA_ASSET_CACHE_CONTROL),
                "immutable cache policy for {asset_path}"
            );
            assert_eq!(
                asset_resp
                    .headers()
                    .get("x-content-type-options")
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            let bytes = asset_resp.bytes().await.expect("embedded asset body");
            assert_eq!(
                bytes.as_ref(),
                expected_bytes,
                "embedded bytes for {asset_path}"
            );
            if asset_path.ends_with(".wasm") {
                assert!(
                    bytes.starts_with(b"\0asm"),
                    "{asset_path} must carry the WebAssembly magic header"
                );
            }

            if asset_path.ends_with(".js") {
                let source = String::from_utf8_lossy(&bytes);
                assert!(
                    !source.contains("new EventSource"),
                    "PWA must not use EventSource"
                );
                assert!(
                    !source.contains("?token="),
                    "PWA must keep tokens out of URLs"
                );
                assert!(
                    !source.contains("tokenQuery"),
                    "PWA must not build a query-string token"
                );
                for forbidden in [
                    "approval-bar",
                    "submitApprovalReply",
                    "waiting_approval",
                    "Approval pending",
                    "approval-req-input",
                    "approve actions",
                ] {
                    assert!(
                        !source.contains(forbidden),
                        "PWA must not contain removed approval identifier {forbidden:?}"
                    );
                }
            }
        }

        let post_asset = http
            .post(format!("{base_url}{}", asset_paths[0]))
            .send()
            .await
            .expect("POST built asset");
        assert_eq!(post_asset.status().as_u16(), 405);
    }

    let missing_asset = http
        .get(format!("{base_url}/assets/not-built.js"))
        .send()
        .await
        .expect("GET missing built asset");
    assert_eq!(missing_asset.status().as_u16(), 404);
    let traversal_asset = http
        .get(format!("{base_url}/assets/..%2findex.html"))
        .send()
        .await
        .expect("GET traversal asset");
    assert_eq!(traversal_asset.status().as_u16(), 404);

    let manifest_resp = http
        .get(format!("{base_url}/manifest.webmanifest"))
        .send()
        .await
        .expect("GET /manifest.webmanifest");
    assert_eq!(manifest_resp.status().as_u16(), 200);
    let manifest_ct = manifest_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        manifest_ct.starts_with("application/manifest+json"),
        "expected application/manifest+json, got {manifest_ct:?}"
    );
    assert_eq!(
        manifest_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        manifest_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let manifest_json: Value = manifest_resp
        .json()
        .await
        .expect("valid manifest.webmanifest JSON");
    assert_eq!(manifest_json["display"], "standalone");
    assert_eq!(manifest_json["name"], "hrdr hub");
    assert_eq!(manifest_json["id"], "/");
    assert_eq!(manifest_json["orientation"], "any");

    // Non-GET methods on static PWA routes are rejected with 405.
    let post_root = http
        .post(format!("{base_url}/"))
        .send()
        .await
        .expect("POST /");
    assert_eq!(post_root.status().as_u16(), 405);
}

#[tokio::test]
async fn hub_serves_pwa_icons_and_service_worker_with_security_headers() {
    let token = generate_hub_bearer_token();
    let hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(loopback_addr(), loopback_addr(), HubHttpAuth::Bearer(token)),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", hub.http_addr());

    let expected_csp = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
    assert_eq!(HUB_PWA_CSP, expected_csp);
    assert!(expected_csp.contains("worker-src 'self'"));
    assert!(expected_csp.contains("script-src 'self' 'wasm-unsafe-eval'"));
    assert!(expected_csp.contains("style-src 'self'"));
    assert!(!expected_csp.contains("unsafe-inline"));
    // `'wasm-unsafe-eval'` allows WebAssembly compilation only; JavaScript
    // `eval` stays refused.
    assert!(!expected_csp.contains("'unsafe-eval'"));
    assert!(!expected_csp.contains("http"));
    let index = http
        .get(format!("{base_url}/"))
        .send()
        .await
        .expect("GET /");
    assert_eq!(index.status().as_u16(), 200);
    assert_eq!(
        index
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(expected_csp)
    );

    let manifest_resp = http
        .get(format!("{base_url}/manifest.webmanifest"))
        .send()
        .await
        .expect("GET manifest");
    assert_eq!(manifest_resp.status().as_u16(), 200);
    let manifest: Value = manifest_resp.json().await.expect("manifest JSON");
    let icons = manifest["icons"].as_array().expect("manifest icons array");
    assert_eq!(icons.len(), 2);
    assert_eq!(icons[0]["src"], "/icon-192.png");
    assert_eq!(icons[0]["sizes"], "192x192");
    assert_eq!(icons[0]["type"], "image/png");
    assert_eq!(icons[0]["purpose"], "any maskable");
    assert_eq!(icons[1]["src"], "/icon-512.png");
    assert_eq!(icons[1]["sizes"], "512x512");
    assert_eq!(icons[1]["type"], "image/png");
    assert_eq!(icons[1]["purpose"], "any maskable");

    for (path, size) in [
        ("/icon-180.png", 180u32),
        ("/icon-192.png", 192u32),
        ("/icon-512.png", 512u32),
    ] {
        let resp = http
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .expect("GET icon");
        assert_eq!(resp.status().as_u16(), 200, "path={path}");
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/png"),
            "path={path}"
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let bytes = resp.bytes().await.expect("icon bytes");
        assert!(
            bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "icon {path} must carry the PNG signature"
        );
        assert_eq!(&bytes[12..16], b"IHDR", "icon {path} must start with IHDR");
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        assert_eq!((width, height), (size, size), "icon {path} dimensions");

        let post_icon = http
            .post(format!("{base_url}{path}"))
            .send()
            .await
            .expect("POST icon");
        assert_eq!(post_icon.status().as_u16(), 405, "POST {path}");
    }

    let sw_resp = http
        .get(format!("{base_url}/sw.js"))
        .send()
        .await
        .expect("GET /sw.js");
    assert_eq!(sw_resp.status().as_u16(), 200);
    assert_eq!(
        sw_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get("service-worker-allowed")
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );
    let sw_body = sw_resp.text().await.expect("sw.js body");
    assert_eq!(sw_body, HUB_SW_JS);
    assert!(sw_body.contains("hrdr-hub-shell-v3"));
    assert!(!sw_body.contains("hrdr-hub-shell-v2"));
    let shell_list_start = sw_body
        .find("const SHELL_PATHS = [")
        .expect("service worker shell list");
    let shell_list_end = sw_body[shell_list_start..]
        .find("];")
        .expect("service worker shell list end");
    let shell_list = &sw_body[shell_list_start..shell_list_start + shell_list_end];
    for shell_path in [
        "/",
        "/index.html",
        "/manifest.webmanifest",
        "/icon-180.png",
        "/icon-192.png",
        "/icon-512.png",
    ] {
        assert!(
            shell_list.contains(&format!("{shell_path:?}")),
            "service worker precache missing {shell_path}"
        );
    }
    let html_assets = pwa_html_asset_paths(HUB_PWA_HTML);
    assert!(!html_assets.is_empty());
    for asset_path in &html_assets {
        assert!(
            shell_list.contains(&format!("{asset_path:?}")),
            "service worker precache missing built asset {asset_path}"
        );
    }
    for asset_path in HUB_PWA_ASSETS.iter().map(|(asset_path, _, _)| asset_path) {
        assert!(
            shell_list.contains(&format!("{asset_path:?}")),
            "service worker precache missing embedded asset {asset_path}"
        );
    }
    assert!(!shell_list.contains("\"/sw.js\""));
    assert!(!shell_list.contains("\"/api"));
    assert!(sw_body.contains("CACHE_PREFIX = \"hrdr-hub-shell-\""));

    let post_sw = http
        .post(format!("{base_url}/sw.js"))
        .send()
        .await
        .expect("POST /sw.js");
    assert_eq!(post_sw.status().as_u16(), 405);
}

fn raw_get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn hub_serves_the_pwa_shell_for_a_session_deep_link() {
    let token = generate_hub_bearer_token();
    let hub = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(loopback_addr(), loopback_addr(), HubHttpAuth::Bearer(token)),
    )
    .await
    .expect("start hub server");
    let addr = hub.http_addr();
    let http = http_client();
    let base_url = format!("http://{addr}");

    // `/<hub_session_id>` is the app shell, query string ignored; the page
    // reads the id from its own path.
    let max_id = format!("/{}", "a".repeat(HUB_PWA_SESSION_ID_MAX_CHARS));
    for path in [
        "/hs_a",
        "/hs_a?keep=1",
        "/hc_0123456789abcdef",
        "/hs:2027-01-01",
        "/hs%5Fa",
        max_id.as_str(),
    ] {
        let (status, response) = send_raw_http(addr, &raw_get(path)).await;
        assert_eq!(status, 200, "GET {path}");
        assert!(
            response.contains("Content-Type: text/html; charset=utf-8\r\n"),
            "GET {path} must serve HTML"
        );
        for header in [
            format!("Content-Security-Policy: {HUB_PWA_CSP}\r\n"),
            "X-Content-Type-Options: nosniff\r\n".to_string(),
            "Cache-Control: no-cache\r\n".to_string(),
        ] {
            assert!(
                response.contains(&header),
                "GET {path} is missing {header:?}"
            );
        }
        assert!(
            response.ends_with(HUB_PWA_HTML),
            "GET {path} must serve the embedded shell byte for byte"
        );
    }

    // The shell route is GET-only, as `/` is.
    let (post_status, _) = send_raw_http(
        addr,
        "POST /hs_a HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert_eq!(post_status, 405, "POST /hs_a");

    // Paths that name no session stay 404: reserved app routes, deeper paths,
    // dot segments, bad escapes and an over-long id.
    let over_long = format!("/{}", "a".repeat(HUB_PWA_SESSION_ID_MAX_CHARS + 1));
    for path in [
        "/api",
        "/assets",
        "/hs_a/",
        "/hs_a/extra",
        "/.",
        "/..",
        "/hs%20a",
        "/hs%2Fa",
        "/%E0%A4%A",
        "/hs_a%0A",
        over_long.as_str(),
    ] {
        let (status, _) = send_raw_http(addr, &raw_get(path)).await;
        assert_eq!(status, 404, "GET {path}");
    }

    // The API and the static PWA routes keep their own behaviour around it.
    let sessions = http
        .get(format!("{base_url}/api/sessions"))
        .send()
        .await
        .expect("GET /api/sessions");
    assert_eq!(sessions.status().as_u16(), 401);
    let auth = http
        .get(format!("{base_url}/api/auth"))
        .send()
        .await
        .expect("GET /api/auth");
    assert_eq!(auth.status().as_u16(), 200);
    let asset_path = pwa_html_asset_paths(HUB_PWA_HTML)
        .into_iter()
        .find(|path| path.ends_with(".js"))
        .expect("built JS asset in the shell");
    let asset = http
        .get(format!("{base_url}{asset_path}"))
        .send()
        .await
        .expect("GET built asset");
    assert_eq!(asset.status().as_u16(), 200);
    assert_eq!(
        asset
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some(HUB_PWA_ASSET_CACHE_CONTROL),
        "{asset_path} must keep its immutable cache policy"
    );
}
