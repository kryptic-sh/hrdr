//! Tests for the detached session owner, owner metadata and IPC protocol.

use std::path::{
    Path,
    PathBuf,
};
use std::time::{
    Duration,
    SystemTime,
};

use hrdr_tools::local_ipc::Connection;
use hrdr_tools::mcp::protocol::MAX_MCP_MESSAGE_BYTES;
use serde_json::Value;

use super::ipc::{
    self,
    IpcResponse,
};
use super::owner::{
    OwnerDescriptor,
    OwnerRequest,
    STALE_FAILURE_AGE,
    all_records_at,
    find_live_owner,
    find_owner_started_by,
    list_live_owners,
    read_owner_record,
    run_owner,
    take_owner_failure,
    write_owner_failure,
};
use super::types::{
    AskPolicy,
    Narrowing,
    Persistence,
    ResumeOptions,
    SessionError,
    SessionId,
    SessionServiceConfig,
    SessionSpec,
    TrustMode,
};
use super::{
    OwnerClient,
    SessionClient,
    SessionService,
};
use crate::mock_server::MockServer;

fn block_on<F: std::future::Future<Output = ()>>(future: F) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime builds");
    runtime.block_on(future);
}

async fn empty_server() -> MockServer {
    MockServer::start_with_body_hook(Vec::new(), |_, _| {}).await
}

fn config_for(base_url: String, cwd: &Path) -> crate::AgentConfig {
    let mut config = crate::mock_server::test_cfg(base_url, cwd);
    config.context_window = Some(8192);
    config
}

fn service_config(config: crate::AgentConfig) -> SessionServiceConfig {
    SessionServiceConfig {
        config,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::FailClosed,
    }
}

fn spec(cwd: &Path, name: Option<&str>) -> SessionSpec {
    SessionSpec {
        cwd: cwd.to_path_buf(),
        model: None,
        name: name.map(str::to_string),
        profile: None,
        persistence: Persistence::Save,
        narrowing: Narrowing::default(),
        wait_for_subagents: false,
    }
}

async fn wait_for_owner(cwd: &Path, id: Option<&SessionId>) -> OwnerDescriptor {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(descriptor) = list_live_owners(Some(cwd))
            .into_iter()
            .find(|descriptor| id.is_none_or(|id| descriptor.session_id() == id))
        {
            return descriptor;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "owner for {} did not publish metadata",
            cwd.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn owner_record_path(session_id: &SessionId, pid: u32) -> PathBuf {
    let directory = ipc::owner_directory().expect("owner directory");
    for entry in std::fs::read_dir(&directory).expect("read owner directory") {
        let entry = entry.expect("owner record entry");
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("owner-") && name.ends_with(".json"))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if value["session_id"] == session_id.as_str() && value["pid"] == pid {
            return path;
        }
    }
    panic!(
        "no owner record for session {} pid {pid}",
        session_id.as_str()
    );
}

async fn raw_request(
    directory: &hrdr_tools::local_ipc::UserDirectory,
    descriptor: &OwnerDescriptor,
    bytes: &[u8],
) -> IpcResponse {
    let mut connection =
        Connection::connect(directory, &descriptor.endpoint, Duration::from_secs(5))
            .await
            .expect("connect");
    connection
        .write_frame_bounded(bytes, Duration::from_secs(5), MAX_MCP_MESSAGE_BYTES)
        .await
        .expect("write request");
    let reply = connection
        .read_frame_bounded(Duration::from_secs(5), MAX_MCP_MESSAGE_BYTES)
        .await
        .expect("read response");
    serde_json::from_slice(&reply).expect("response JSON")
}

#[test]
fn owner_refuses_tokenless_and_wrong_token_requests_and_serves_authorized_client() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(dir.path()).unwrap();
            let request = OwnerRequest::Start {
                spec: spec(&cwd, Some("owner-auth")),
                trust: TrustMode::Trusted,
                max_cost: None,
            };
            let task = tokio::spawn(run_owner(
                service_config(config_for(server.base_url(), &cwd)),
                request,
                Duration::from_secs(30),
            ));
            let descriptor = wait_for_owner(&cwd, None).await;
            let session_id = descriptor.session_id().clone();

            let record_path = owner_record_path(&session_id, descriptor.pid());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&record_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "owner metadata must be owner-only");
            }
            let record: Value =
                serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
            assert_eq!(record["token"].as_str().unwrap().len(), 64);
            assert!(record["started_ms"].as_i64().unwrap() > 0);

            let directory = ipc::session_user_directory().unwrap();
            for payload in [
                br#"{"op":"snapshot"}"#.to_vec(),
                format!(r#"{{"op":"snapshot","token":"{}"}}"#, "ff".repeat(32)).into_bytes(),
            ] {
                let response = raw_request(&directory, &descriptor, &payload).await;
                match response {
                    IpcResponse::Error {
                        error: SessionError::Refused(reason),
                    } => assert!(
                        reason.contains("unauthorized"),
                        "expected an authorization refusal, got {reason}"
                    ),
                    other => panic!("expected an unauthorized error response, got {other:?}"),
                }
            }

            let valid = format!(r#"{{"op":"snapshot","token":"{}"}}"#, descriptor.token);
            match raw_request(&directory, &descriptor, valid.as_bytes()).await {
                IpcResponse::Snapshot { snapshot } => assert_eq!(snapshot.id, session_id),
                other => panic!("authorized snapshot failed: {other:?}"),
            }

            let client = OwnerClient::attach(descriptor).await.expect("attach");
            assert_eq!(client.snapshot().id, session_id);
            client.close().await.expect("close");
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("owner exits after close")
                .expect("owner task")
                .expect("owner result");
            assert!(read_owner_record(&cwd, &session_id).unwrap().is_none());
        });
    });
}

#[test]
fn owner_lingers_while_attached_then_exits_cleanly_and_releases_lock() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(dir.path()).unwrap();
            let request = OwnerRequest::Start {
                spec: spec(&cwd, Some("owner-linger")),
                trust: TrustMode::Trusted,
                max_cost: None,
            };
            let task = tokio::spawn(run_owner(
                service_config(config_for(server.base_url(), &cwd)),
                request,
                Duration::from_millis(800),
            ));
            let descriptor = wait_for_owner(&cwd, None).await;
            let session_id = descriptor.session_id().clone();
            let lock_path = crate::sessions_dir()
                .join(crate::cwd_slug(&cwd.display().to_string()))
                .join(format!(".{}.open.lock", session_id.as_str()));

            let client = OwnerClient::attach(descriptor.clone())
                .await
                .expect("attach");
            assert!(lock_path.exists(), "the live owner holds SessionLock");
            tokio::time::sleep(Duration::from_millis(1000)).await;
            assert!(
                !task.is_finished(),
                "an attached client keeps the owner alive past the linger window"
            );
            drop(client);

            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("owner exits after linger")
                .expect("owner task")
                .expect("owner result");
            assert!(read_owner_record(&cwd, &session_id).unwrap().is_none());
            assert!(!lock_path.exists(), "owner exit released SessionLock");
            let directory = ipc::session_user_directory().unwrap();
            assert!(
                Connection::connect(&directory, &descriptor.endpoint, Duration::from_millis(500))
                    .await
                    .is_err(),
                "owner exit removed its IPC endpoint"
            );
        });
    });
}

#[test]
fn stale_owner_record_from_dead_pid_is_reaped() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(dir.path()).unwrap();
            let request = OwnerRequest::Start {
                spec: spec(&cwd, Some("owner-stale-record")),
                trust: TrustMode::Trusted,
                max_cost: None,
            };
            let task = tokio::spawn(run_owner(
                service_config(config_for(server.base_url(), &cwd)),
                request,
                Duration::from_secs(30),
            ));
            let descriptor = wait_for_owner(&cwd, None).await;
            let session_id = descriptor.session_id().clone();
            let record_path = owner_record_path(&session_id, descriptor.pid());
            let mut record: Value =
                serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
            record["pid"] = Value::from(4_294_967_294u64);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut options = std::fs::OpenOptions::new();
                options.write(true).truncate(true).mode(0o600);
                let mut file = options.open(&record_path).unwrap();
                std::io::Write::write_all(&mut file, &serde_json::to_vec(&record).unwrap())
                    .unwrap();
            }
            #[cfg(not(unix))]
            std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();

            assert!(
                find_live_owner(&cwd, &session_id).unwrap().is_none(),
                "a dead owner pid must not read as live"
            );
            assert!(
                !record_path.exists(),
                "reaping a stale owner record removes its metadata file"
            );

            let client = OwnerClient::attach(descriptor).await.expect("attach");
            client.close().await.expect("close");
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("owner exits after close")
                .expect("owner task")
                .expect("owner result");
        });
    });
}

#[test]
fn resume_owner_reaps_a_stale_lock_and_loads_the_saved_session() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cwd = std::fs::canonicalize(dir.path()).unwrap();
            crate::trust::trust_for_process(&cwd);
            let service = SessionService::new(service_config(config_for(server.base_url(), &cwd)));
            let handle = service
                .start_with_trust(spec(&cwd, Some("saved-owner")), TrustMode::Trusted)
                .await
                .expect("start saved session");
            let session_id = handle.snapshot().id.clone();
            handle.close().await.expect("close saved session");
            drop(handle);
            drop(service);

            let lock_path = crate::sessions_dir()
                .join(crate::cwd_slug(&cwd.display().to_string()))
                .join(format!(".{}.open.lock", session_id.as_str()));
            assert!(!lock_path.exists());
            std::fs::write(&lock_path, "4294967294 1").expect("stale lock written");

            let options = ResumeOptions {
                model: None,
                profile: None,
                narrowing: Narrowing::default(),
                trust: Some(TrustMode::Trusted),
                wait_for_subagents: false,
            };
            let request = OwnerRequest::Resume {
                session_id: session_id.clone(),
                cwd: cwd.clone(),
                options,
                max_cost: None,
            };
            let task = tokio::spawn(run_owner(
                service_config(config_for(server.base_url(), &cwd)),
                request,
                Duration::from_secs(30),
            ));
            let descriptor = wait_for_owner(&cwd, Some(&session_id)).await;
            assert_eq!(descriptor.session_id(), &session_id);
            let client = OwnerClient::attach(descriptor).await.expect("attach");
            assert_eq!(client.snapshot().id, session_id);
            client.close().await.expect("close");
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("owner exits after close")
                .expect("owner task")
                .expect("owner result");
            assert!(!lock_path.exists(), "resumed owner released SessionLock");
        });
    });
}

#[test]
fn fresh_owner_failure_for_exited_pid_survives_owner_scan() {
    hrdr_test_support::with_test_env(|_tmp| {
        const DEAD_PID: u32 = 4_294_967_294;
        assert!(!hrdr_tools::process_alive(DEAD_PID));
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let expected = SessionError::Refused("another write-capable session is live".to_string());
        write_owner_failure(DEAD_PID, &expected);

        assert!(find_owner_started_by(DEAD_PID, &cwd).unwrap().is_none());
        let _ = list_live_owners(Some(&cwd));

        assert_eq!(take_owner_failure(DEAD_PID), Some(expected));
        assert_eq!(take_owner_failure(DEAD_PID), None);
    });
}

#[test]
fn stale_owner_failure_for_exited_pid_is_reaped_past_grace_window() {
    hrdr_test_support::with_test_env(|_tmp| {
        const DEAD_PID: u32 = 4_294_967_294;
        assert!(!hrdr_tools::process_alive(DEAD_PID));
        write_owner_failure(DEAD_PID, &SessionError::Refused("orphaned".to_string()));
        let path = ipc::owner_directory()
            .unwrap()
            .join(format!("fail-{DEAD_PID}.json"));
        assert!(path.exists(), "write_owner_failure created fail record");

        all_records_at(SystemTime::now() + STALE_FAILURE_AGE + Duration::from_secs(1)).unwrap();

        assert!(!path.exists(), "stale fail record must be reaped");
        assert_eq!(take_owner_failure(DEAD_PID), None);
    });
}
