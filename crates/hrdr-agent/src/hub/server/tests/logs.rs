use super::*;

#[derive(Clone, Default)]
struct CaptureLogs(Arc<Mutex<Vec<u8>>>);

impl CaptureLogs {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for CaptureLogs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

thread_local! {
    static THREAD_CAPTURE: std::cell::RefCell<Option<CaptureLogs>> =
        const { std::cell::RefCell::new(None) };
}

/// Hands each formatted event to the `CaptureLogs` its emitting thread
/// installed, and discards it on every other thread.
struct ThreadCaptureWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadCaptureWriter {
    type Writer = tracing_subscriber::fmt::writer::OptionalWriter<CaptureLogs>;

    fn make_writer(&'a self) -> Self::Writer {
        THREAD_CAPTURE
            .with(|capture| capture.borrow().clone())
            .into()
    }
}

/// Stops the current thread's capture when dropped.
struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        THREAD_CAPTURE.with(|capture| capture.borrow_mut().take());
    }
}

/// Captures the INFO-and-above events emitted on the current thread until
/// the guard drops, so the test's runtime must be `current_thread`.
///
/// The subscriber is the process-wide global default rather than a
/// per-test `set_default`: tracing caches a callsite's interest when it is
/// first hit, and while at most one dispatcher is registered that interest
/// comes from the default of the thread that first reaches the callsite.
/// Another test thread first reaching a hub log callsite with no
/// subscriber of its own would cache it as never enabled, and this
/// thread's scoped subscriber would then miss the event. With one global
/// subscriber every thread computes the same interest.
fn install_capture_subscriber(logs: &CaptureLogs) -> CaptureGuard {
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(ThreadCaptureWriter)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other global subscriber in the hrdr-agent tests");
        // Registering the dispatcher rebuilt every interest before it
        // became the global default, so a callsite first reached on
        // another thread in between was cached as never enabled.
        tracing::callsite::rebuild_interest_cache();
    });
    THREAD_CAPTURE.with(|capture| {
        let previous = capture.borrow_mut().replace(logs.clone());
        assert!(
            previous.is_none(),
            "log capture already active on this thread"
        );
    });
    CaptureGuard
}

async fn wait_for_log(logs: &CaptureLogs, predicate: impl Fn(&str) -> bool) -> String {
    timeout(Duration::from_secs(5), async {
        loop {
            let text = logs.contents();
            if predicate(&text) {
                return text;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected log line was not emitted")
}

#[tokio::test(flavor = "current_thread")]
async fn hub_logs_lifecycle_and_http_access_without_secrets() {
    let logs = CaptureLogs::default();
    let _guard = install_capture_subscriber(&logs);

    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let node_fp = node_fingerprint(&node_key);
    let expected_hub_id = derive_hub_session_id(&node_fp, "sess-log");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]),
    )
    .await
    .expect("start hub server");
    let node_addr = server.node_addr();
    let http_addr = server.http_addr();
    let client_cfg = HubClientConfig {
        addr: node_addr.to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-log"));
    wait_until_connected(&node).await;

    let http = http_client();
    let base_url = format!("http://{http_addr}");
    let sessions = fetch_sessions(&http, &base_url, &token).await;
    assert_eq!(sessions[0].hub_session_id, expected_hub_id);

    let sse_reader = open_sse_stream(http_addr, &expected_hub_id, &token).await;

    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
        &token,
        Some(json!({ "text": "TOP-SECRET-PROMPT" })),
    );
    let received = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("node receives prompt")
        .expect("command channel open");
    assert_eq!(
        received.command,
        HubCommand::Prompt {
            text: "TOP-SECRET-PROMPT".to_string()
        }
    );
    received.ack(true, None);
    let prompt_resp = prompt_task.await.expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 200);

    let unauthorized = http
        .get(format!("{base_url}/api/sessions"))
        .send()
        .await
        .expect("unauthorized GET");
    assert_eq!(unauthorized.status().as_u16(), 401);

    let query_token = "TOP-SECRET-QUERY-TOKEN";
    let query_resp = http
        .get(format!("{base_url}/api/sessions?token={query_token}"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("query-token GET");
    assert_eq!(query_resp.status().as_u16(), 400);

    server.shutdown(Duration::from_secs(5)).await;

    let text = wait_for_log(&logs, |text| {
        text.contains("hub node connection closed")
            && text.contains("hub sse stream closed")
            && text.contains("status=401")
            && text.contains("status=400")
    })
    .await;

    for needle in [
        "hub node connected",
        "hub node registration accepted",
        "hub session transitioned offline",
        "hub node connection closed",
        "hub command dispatch",
        "hub sse stream opened",
        "hub sse stream closed",
        "command=prompt",
        "method=GET",
        "method=POST",
        "path=/api/sessions",
        "status=200",
        "status=400",
        "status=401",
        "local_session_id=sess-log",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in logs:\n{text}");
    }
    assert!(
        text.contains(&format!("hub_session_id={expected_hub_id}")),
        "missing hub session id in logs:\n{text}"
    );
    for secret in [
        token.as_str(),
        "TOP-SECRET-PROMPT",
        query_token,
        "Authorization",
        "Bearer ",
        "?token=",
    ] {
        assert!(!text.contains(secret), "logs leaked {secret:?}:\n{text}");
    }
    drop(node);
    drop(sse_reader);
}

#[tokio::test(flavor = "current_thread")]
async fn hub_logs_registration_rejection_and_idle_timeout_without_key_material() {
    let logs = CaptureLogs::default();
    let _guard = install_capture_subscriber(&logs);

    let node_key = InstallKey::generate();
    let node_fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]);
    cfg.node_idle_timeout = Duration::from_secs(1);
    let server = HubServer::start(InstallKey::generate(), cfg)
        .await
        .expect("start hub server");

    let mut rejected = connect_raw_node(&server, &node_key).await;
    let mut bad_reg = sample_registration("bad-reg");
    bad_reg.session_name = format!(
        "TOP-SECRET-REGISTRATION{}",
        "x".repeat(HUB_REGISTRATION_SESSION_NAME_MAX_BYTES)
    );
    write_frame(&mut rejected, &HubFrame::Register(bad_reg)).await;
    let reply = timeout(
        Duration::from_secs(5),
        rejected.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("rejection sent promptly")
    .expect("read rejection frame");
    let HubFrame::RegisterRejected { reason } = reply else {
        panic!("expected RegisterRejected, got {reply:?}");
    };
    assert!(reason.contains("session_name"), "{reason}");
    drop(rejected);

    let mut idle = connect_raw_node(&server, &node_key).await;
    let idle_hub_id = derive_hub_session_id(&node_fp, "idle-node");
    write_frame(
        &mut idle,
        &HubFrame::Register(sample_registration("idle-node")),
    )
    .await;
    expect_register_accepted(&mut idle).await;

    let text = wait_for_log(&logs, |text| {
        text.contains("hub node registration rejected")
            && text.contains("hub node connection idle timeout")
            && text.contains(&idle_hub_id)
    })
    .await;
    assert!(
        text.contains("reason=invalid registration: session_name exceeds"),
        "missing safe rejection reason:\n{text}"
    );
    for secret in [
        token.as_str(),
        "TOP-SECRET-REGISTRATION",
        &node_key.public_key_b64(),
        &node_key.noise_keypair().public_key_b64(),
    ] {
        assert!(
            !text.contains(secret),
            "logs leaked key material or token {secret:?}:\n{text}"
        );
    }
    drop(idle);
    server.shutdown(Duration::from_secs(1)).await;
}

#[test]
fn http_access_log_sanitizes_controls_and_truncates_path() {
    let mut access = HttpAccessLog::new(None);
    assert_eq!(access.method, "-");
    assert_eq!(access.path, "-");
    assert_eq!(access.status, None);
    let long_path = format!("/{}", "a".repeat(HUB_ACCESS_LOG_PATH_MAX_CHARS * 2));
    access.set_request_line("GET\r\n", &format!("/bad\npath\t{long_path}"));
    assert_eq!(access.method, "GET??");
    assert_eq!(access.path.chars().count(), HUB_ACCESS_LOG_PATH_MAX_CHARS);
    assert!(access.path.starts_with("/bad?path?/"));
    assert!(access.path.chars().all(|ch| !ch.is_control()));
}

#[test]
fn a_log_capture_sees_events_whose_callsite_another_thread_hit_first() {
    fn emit_probe() {
        tracing::warn!("log capture probe event");
    }

    let logs = CaptureLogs::default();
    let _guard = install_capture_subscriber(&logs);
    std::thread::spawn(emit_probe).join().expect("probe thread");
    emit_probe();
    let text = logs.contents();
    assert_eq!(
        text.matches("log capture probe event").count(),
        1,
        "capture must see this thread's event and only that one:\n{text}"
    );
}

#[test]
fn http_access_log_does_not_log_a_response_status_when_none_was_sent() {
    let logs = CaptureLogs::default();
    let _guard = install_capture_subscriber(&logs);
    let access = HttpAccessLog::new(None);
    access.warn_early_failure();
    drop(access);
    let text = logs.contents();
    assert!(
        text.contains("hub http request failed before request line with no response"),
        "missing early failure warning:\n{text}"
    );
    assert!(
        !text.contains("status="),
        "fabricated status in log:\n{text}"
    );
    assert!(
        !text.contains("duration_ms="),
        "no-response failure must not emit an access log:\n{text}"
    );
}
