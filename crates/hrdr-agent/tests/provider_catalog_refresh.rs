//! A provider whose earlier `/v1/models` listing was refused retries by itself
//! once the credential is replaced, and stale provider lists refresh when the
//! picker asks.
//!
//! Its own integration binary: it unsets `HRDR_DISABLE_MODELS_FETCH` (the
//! sandbox sets it for every test binary) and pins `HRDR_MODELS_PATH`, both
//! process-wide env vars, and it must be the only test doing so here. The
//! provider is a local mock socket, so no request leaves the machine.

extern crate hrdr_test_support;

use std::io::{
    Read,
    Write,
};
use std::net::{
    TcpListener,
    TcpStream,
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
    SystemTime,
};

use hrdr_agent::{
    AgentConfig,
    BUILTIN_PROVIDERS,
    ProviderConfig,
    cached_provider_models,
    refresh_models,
    refresh_provider,
    refresh_providers,
    save_auth_token,
};
use serde_json::json;

struct MockRequest {
    authorization: Option<String>,
    status: u16,
}

struct MockState {
    valid_key: String,
    models: Vec<String>,
    requests: Vec<MockRequest>,
}

struct MockProvider {
    base_url: String,
    state: Arc<Mutex<MockState>>,
}

fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buf).into_owned());
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
}

fn parse_authorization(head: &str) -> Option<String> {
    head.lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("authorization")
                .then(|| value.trim().to_string())
        })
}

/// A local OpenAI-compatible provider serving `/v1/models`, accepting only
/// `valid_key` and answering every other credential with an OpenCode-style 401.
fn spawn_mock_provider(valid_key: &str, models: &[&str]) -> MockProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let base_url = format!(
        "http://{}/v1",
        listener.local_addr().expect("a bound address")
    );
    let state = Arc::new(Mutex::new(MockState {
        valid_key: valid_key.to_string(),
        models: models.iter().map(|m| (*m).to_string()).collect(),
        requests: Vec::new(),
    }));
    let thread_state = Arc::clone(&state);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(head) = read_request_head(&mut stream) else {
                continue;
            };
            let authorization = parse_authorization(&head);
            let (status, body) = {
                let mut state = thread_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let expected = format!("Bearer {}", state.valid_key);
                if authorization.as_deref() == Some(expected.as_str()) {
                    let data: Vec<_> = state.models.iter().map(|id| json!({ "id": id })).collect();
                    let body = json!({ "object": "list", "data": data }).to_string();
                    state.requests.push(MockRequest {
                        authorization,
                        status: 200,
                    });
                    (200, body)
                } else {
                    let body = r#"{"type":"error","error":{"type":"InvalidApiKey","message":"Invalid API key"}}"#
                        .to_string();
                    state.requests.push(MockRequest {
                        authorization,
                        status: 401,
                    });
                    (401, body)
                }
            };
            let reason = if status == 200 { "OK" } else { "Unauthorized" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    MockProvider { base_url, state }
}

#[test]
fn a_key_replacement_retries_an_auth_failed_provider_list_and_stale_caches_refresh() {
    const PROVIDER: &str = "zen";
    const ALIAS: &str = "opencode";
    const EXPIRED_KEY: &str = "sk-expired";
    const FRESH_KEY: &str = "sk-fresh-test-key";

    let catalog_dir = tempfile::tempdir().expect("a temp dir");
    let catalog_path = catalog_dir.path().join("models.json");
    std::fs::write(
        &catalog_path,
        r#"{"opencode":{"name":"Mock Gateway","models":{"mock-a":{"name":"Mock A"}}}}"#,
    )
    .expect("catalog written");

    // SAFETY: this binary's only test, before the mock thread or tokio runtime
    // is spawned.
    unsafe {
        std::env::remove_var("HRDR_DISABLE_MODELS_FETCH");
        std::env::set_var("HRDR_MODELS_PATH", &catalog_path);
    }

    // Built-in providers are reachable without a credential (`local` is keyless,
    // `zen` has an anonymous tier). Seed each non-target built-in with a fresh
    // cache so only the mock-backed provider is fetched during this test.
    let cache_dir = PathBuf::from(
        std::env::var_os("XDG_CACHE_HOME").expect("the test sandbox sets XDG_CACHE_HOME"),
    )
    .join("hrdr")
    .join("providers");
    std::fs::create_dir_all(&cache_dir).expect("cache directory");
    for name in BUILTIN_PROVIDERS {
        if *name == PROVIDER {
            continue;
        }
        std::fs::write(cache_dir.join(format!("{name}.json")), r#"["seed"]"#)
            .expect("built-in cache seeded");
    }

    let mock = spawn_mock_provider(FRESH_KEY, &["mock-b", "mock-a"]);
    let cfg = {
        let mut cfg = AgentConfig::default();
        // Configure the provider under its ALIAS: resolution, cache and waiters
        // must all fold it onto the canonical `zen` identity.
        cfg.providers.insert(
            ALIAS.to_string(),
            ProviderConfig {
                base_url: mock.base_url.clone(),
                ..Default::default()
            },
        );
        cfg
    };

    // An expired key: the first pass gets 401 and writes no model list.
    save_auth_token(ALIAS, EXPIRED_KEY, false).expect("expired key stored");
    let runtime = tokio::runtime::Runtime::new().expect("a tokio runtime");
    runtime.block_on(refresh_models(cfg.clone()));

    {
        let state = mock.state.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            state.requests.len(),
            1,
            "only the mock provider was fetched"
        );
        assert_eq!(
            state.requests[0].authorization.as_deref(),
            Some("Bearer sk-expired")
        );
        assert_eq!(state.requests[0].status, 401);
    }
    assert_eq!(
        cached_provider_models(PROVIDER),
        None,
        "a failed refresh must not write a stale model list"
    );

    // Replacing the key bumps the credential epoch; the detached retry refetches
    // without another explicit refresh call.
    save_auth_token(ALIAS, FRESH_KEY, false).expect("fresh key stored");
    let expected = vec!["mock-a".to_string(), "mock-b".to_string()];
    let deadline = Instant::now() + Duration::from_secs(5);
    while cached_provider_models(PROVIDER).as_ref() != Some(&expected) {
        assert!(
            Instant::now() < deadline,
            "the provider list did not refresh after the key was replaced"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let state = mock.state.lock().unwrap_or_else(|p| p.into_inner());
        let retry = state.requests.last().expect("a retry request");
        assert_eq!(
            retry.authorization.as_deref(),
            Some("Bearer sk-fresh-test-key")
        );
        assert_eq!(retry.status, 200);
        assert_eq!(
            state.requests.len(),
            2,
            "the retry replaced the failed pass rather than repeating it"
        );
    }
    assert_eq!(
        cached_provider_models(ALIAS),
        Some(expected.clone()),
        "the alias reads the canonical provider's cache"
    );

    // A cache older than five minutes is refreshed; a fresh one suppresses the
    // request.
    let cache_file = cache_dir.join(format!("{PROVIDER}.json"));
    assert!(cache_file.is_file(), "the retry wrote the canonical cache");
    assert!(
        !cache_dir.join(format!("{ALIAS}.json")).exists(),
        "no cache file is written under the alias"
    );
    mock.state.lock().unwrap_or_else(|p| p.into_inner()).models = vec!["mock-fresh".to_string()];
    let stale = SystemTime::now() - Duration::from_secs(6 * 60);
    std::fs::File::options()
        .write(true)
        .open(&cache_file)
        .expect("cache file opens")
        .set_modified(stale)
        .expect("cache mtime backdated");
    let requests_before = mock
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .requests
        .len();
    runtime.block_on(refresh_providers(&cfg));
    assert_eq!(
        cached_provider_models(PROVIDER),
        Some(vec!["mock-fresh".to_string()]),
        "a cache older than five minutes is refreshed"
    );
    {
        let state = mock.state.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(state.requests.len(), requests_before + 1);
        let last = state.requests.last().expect("a refresh request");
        assert_eq!(
            last.authorization.as_deref(),
            Some("Bearer sk-fresh-test-key")
        );
        assert_eq!(last.status, 200);
    }
    runtime.block_on(refresh_providers(&cfg));
    assert_eq!(
        mock.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .len(),
        requests_before + 1,
        "a fresh cache suppresses the provider request"
    );
    assert_eq!(
        cached_provider_models(PROVIDER),
        Some(vec!["mock-fresh".to_string()])
    );

    // The forced single-provider refresh (login / key replacement) bypasses the
    // freshness window and folds an alias onto the canonical provider too.
    mock.state.lock().unwrap_or_else(|p| p.into_inner()).models = vec!["mock-forced".to_string()];
    runtime.block_on(refresh_provider(&cfg, ALIAS));
    assert_eq!(
        cached_provider_models(PROVIDER),
        Some(vec!["mock-forced".to_string()]),
        "a forced refresh ignores a fresh cache"
    );
    assert!(
        !cache_dir.join(format!("{ALIAS}.json")).exists(),
        "the forced alias refresh still writes the canonical cache"
    );
    assert_eq!(
        mock.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .len(),
        requests_before + 2
    );
}
