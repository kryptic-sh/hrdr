//! The two-writers guard: a second write-capable session in one working
//! directory is refused while another live write-capable session holds it.
//!
//! Only hrdr processes holding a `SessionLock` (shown by their open-lock file)
//! and live detached MCP owner records are visible. A live read-only owner or
//! read-only session in this process never blocks a writer, and a caller
//! resuming its own session id is never refused by its own lock/record.

use std::collections::BTreeMap;
use std::path::Path;

use super::host::LiveHosts;
use super::owner::list_live_owners;
use super::types::{
    SessionError,
    SessionId,
};

/// Cross-process advisory guard serialising writer-startup conflict checks for
/// one working directory. Dropping it releases the `.writer-start.lock` file
/// lock held for the session directory.
pub(super) struct WriterStartLock {
    file: std::fs::File,
}

impl Drop for WriterStartLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Take the per-cwd writer-start advisory lock in `store`'s layout, creating and
/// claiming the session directory when needed. Blocks until any other writer
/// start in the same canonical working directory has finished its conflict
/// check.
pub(super) fn lock_writer_start(
    store: &crate::SessionStore,
    cwd: &Path,
) -> Result<WriterStartLock, SessionError> {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cwd_text = canonical.display().to_string();
    store.ensure_cwd_dir(&cwd_text).map_err(|error| {
        SessionError::Io(format!(
            "creating session directory for {cwd_text}: {error}"
        ))
    })?;
    let path = store.writer_start_lock(&cwd_text);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| {
            SessionError::Io(format!(
                "opening writer-start lock {}: {error}",
                path.display()
            ))
        })?;
    file.lock().map_err(|error| {
        SessionError::Io(format!(
            "locking writer-start lock {}: {error}",
            path.display()
        ))
    })?;
    Ok(WriterStartLock { file })
}

/// One live write-capable holder in a working directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct WriterHolder {
    session_id: Option<String>,
    pid: Option<u32>,
}

/// Refuse a new write-capable session when another live write-capable session
/// already holds `cwd`, reading the session locks under `store`.
///
/// `exclude_session_id` is the session being started/resumed (always allowed
/// to meet its own lock/record, never counted against itself).
pub(super) fn check_writer_conflict(
    store: &crate::SessionStore,
    cwd: &Path,
    exclude_session_id: &SessionId,
    read_only: bool,
    live_hosts: &LiveHosts,
) -> Result<(), SessionError> {
    if read_only {
        return Ok(());
    }
    let exclude_id = crate::sanitize_name(exclude_session_id.as_str());
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cwd_key =
        crate::normalize_cwd(&canonical.display().to_string(), cfg!(windows)).into_owned();
    let mut holders: BTreeMap<(Option<String>, Option<u32>), WriterHolder> = BTreeMap::new();
    let mut read_only_ids: Vec<String> = Vec::new();

    // Live detached owners for this working directory.
    for descriptor in list_live_owners(Some(&canonical)) {
        let session_id = crate::sanitize_name(descriptor.session_id().as_str());
        if session_id == exclude_id {
            continue;
        }
        if descriptor.read_only() {
            read_only_ids.push(session_id);
            continue;
        }
        let holder = WriterHolder {
            session_id: Some(session_id),
            pid: Some(descriptor.pid()),
        };
        holders.insert((holder.session_id.clone(), holder.pid), holder);
    }

    // Live in-process hosts for this working directory.
    {
        let hosts = live_hosts.lock().unwrap_or_else(|p| p.into_inner());
        for host in hosts.values() {
            let session_id = crate::sanitize_name(host.id.as_str());
            if host.is_closed() || session_id == exclude_id {
                continue;
            }
            if crate::normalize_cwd(&host.cwd.display().to_string(), cfg!(windows)) != cwd_key {
                continue;
            }
            if host.policy.read_only {
                read_only_ids.push(session_id);
                continue;
            }
            let holder = WriterHolder {
                session_id: Some(session_id),
                pid: Some(std::process::id()),
            };
            holders.insert((holder.session_id.clone(), holder.pid), holder);
        }
    }

    // Live open-lock holders (TUI, headless, other frontends, MCP owners whose
    // descriptor may not be visible). Read-only sessions are exempt when we
    // know their id is read-only from an owner descriptor or live host.
    let mut cwd_strings = vec![canonical.display().to_string()];
    let raw = cwd.display().to_string();
    if !cwd_strings.contains(&raw) {
        cwd_strings.push(raw);
    }
    for cwd_text in cwd_strings {
        for lock in crate::list_live_session_locks_in(store, &cwd_text) {
            let lock_id = crate::sanitize_name(&lock.session_id);
            if lock_id == exclude_id
                || read_only_ids.iter().any(|id| id == &lock_id)
                || crate::session::saved_session_is_read_only_in(store, &cwd_text, &lock_id)
            {
                continue;
            }
            // A lock held by a live descriptor/live host is already listed;
            // only its read-only status changes what we do with it.
            let holder = WriterHolder {
                session_id: Some(lock_id),
                pid: (lock.pid != 0).then_some(lock.pid),
            };
            holders.insert((holder.session_id.clone(), holder.pid), holder);
        }
    }

    if holders.is_empty() {
        return Ok(());
    }
    let names = holders
        .values()
        .map(|holder| match (&holder.session_id, holder.pid) {
            (Some(id), Some(pid)) => format!("session '{id}' (pid {pid})"),
            (Some(id), None) => format!("session '{id}'"),
            (None, Some(pid)) => format!("pid {pid}"),
            (None, None) => "a live session".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let hint_id = holders
        .values()
        .find_map(|holder| holder.session_id.as_deref())
        .unwrap_or("<session_id>");
    Err(SessionError::Refused(format!(
        "another write-capable session is live in {}: {names}; use session_resume with \
         session_id \"{hint_id}\" to continue that session, or start this one with \
         read_only: true",
        canonical.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::super::types::{
        AskPolicy,
        Narrowing,
        Persistence,
        SessionServiceConfig,
        SessionSpec,
        TrustMode,
    };
    use super::*;
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        Mutex,
    };

    fn empty_hosts() -> LiveHosts {
        Arc::new(Mutex::new(HashMap::new()))
    }

    fn temp_cwd() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let cwd = std::fs::canonicalize(dir.path()).expect("canonicalize temp cwd");
        (dir, cwd)
    }

    #[test]
    fn a_live_writer_lock_refuses_a_second_writer_and_allows_read_only_or_same_id() {
        hrdr_test_support::with_test_env(|_tmp| {
            let store = crate::SessionStore::at_default();
            let (_dir, cwd) = temp_cwd();
            let cwd_text = cwd.display().to_string();
            std::fs::create_dir_all(crate::sessions_dir().join(crate::cwd_slug(&cwd_text)))
                .expect("create session dir");
            let _lock = crate::acquire_session_lock(&cwd_text, "writer").expect("hold writer lock");
            let hosts = empty_hosts();

            let refused =
                check_writer_conflict(&store, &cwd, &SessionId::new("second"), false, &hosts)
                    .expect_err("a second writer must be refused");
            let message = refused.to_string();
            assert!(message.contains("writer"), "{message}");
            assert!(
                message.contains(&std::process::id().to_string()),
                "{message}"
            );
            assert!(message.contains("session_resume"), "{message}");

            check_writer_conflict(&store, &cwd, &SessionId::new("second"), true, &hosts)
                .expect("read-only sessions may share a directory with a writer");
            check_writer_conflict(&store, &cwd, &SessionId::new("writer"), false, &hosts)
                .expect("the session's own lock never refuses its resume");
            check_writer_conflict(&store, &cwd, &SessionId::new("Writer"), false, &hosts)
                .expect("an unsanitized spelling of the session's own id never refuses its resume");
        });
    }

    #[test]
    fn writer_start_lock_serialises_contention_until_released() {
        hrdr_test_support::with_test_env(|_tmp| {
            let store = crate::SessionStore::at_default();
            let (_dir, cwd) = temp_cwd();
            let first = lock_writer_start(&store, &cwd).expect("first writer-start lock");
            let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
            let (acquired_tx, acquired_rx) = std::sync::mpsc::channel::<()>();
            let waiter_cwd = cwd.clone();
            let waiter_store = store.clone();
            let waiter = std::thread::spawn(move || {
                started_tx.send(()).expect("signal thread started");
                let second = lock_writer_start(&waiter_store, &waiter_cwd)
                    .expect("second writer-start lock");
                acquired_tx.send(()).expect("signal acquisition");
                drop(second);
            });
            started_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("waiter thread started");
            assert!(
                acquired_rx
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .is_err(),
                "a second writer-start lock must wait while the first is held"
            );
            drop(first);
            acquired_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the second writer-start lock acquires after release");
            waiter.join().expect("waiter thread joins");
        });
    }

    #[test]
    fn a_live_read_only_saved_session_lock_does_not_block_a_writer() {
        hrdr_test_support::with_test_env(|_tmp| {
            let store = crate::SessionStore::at_default();
            let (_dir, cwd) = temp_cwd();
            let cwd_text = cwd.display().to_string();
            let session_dir = crate::sessions_dir().join(crate::cwd_slug(&cwd_text));
            std::fs::create_dir_all(&session_dir).expect("create session dir");
            std::fs::write(
                session_dir.join("reader.json"),
                r#"{"version":2,"created":0,"updated":0,"read_only":true}"#,
            )
            .expect("write read-only session file");
            let _reader_lock =
                crate::acquire_session_lock(&cwd_text, "reader").expect("hold reader lock");
            let hosts = empty_hosts();
            check_writer_conflict(&store, &cwd, &SessionId::new("writer"), false, &hosts)
                .expect("a read-only saved session lock must not block a writer");

            std::fs::write(
                session_dir.join("writer.json"),
                r#"{"version":2,"created":0,"updated":0,"read_only":false}"#,
            )
            .expect("write writable session file");
            let _writer_lock =
                crate::acquire_session_lock(&cwd_text, "writer").expect("hold writer lock");
            let refused =
                check_writer_conflict(&store, &cwd, &SessionId::new("second"), false, &hosts)
                    .expect_err("a writable saved session lock must block another writer");
            assert!(refused.to_string().contains("writer"), "{refused}");
        });
    }

    fn block_on<F: std::future::Future<Output = ()>>(future: F) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime builds");
        runtime.block_on(future);
    }

    fn service_config(cwd: &Path) -> SessionServiceConfig {
        let mut config = crate::mock_server::test_cfg("http://127.0.0.1:1/v1".to_string(), cwd);
        config.context_window = Some(8192);
        SessionServiceConfig {
            config,
            trust: TrustMode::Trusted,
            ask_policy: AskPolicy::FailClosed,
        }
    }

    fn owner_request(cwd: &Path, name: &str, read_only: bool) -> super::super::owner::OwnerRequest {
        super::super::owner::OwnerRequest::Start {
            spec: SessionSpec {
                cwd: cwd.to_path_buf(),
                model: None,
                name: Some(name.to_string()),
                profile: None,
                persistence: Persistence::Save,
                narrowing: Narrowing {
                    read_only,
                    ..Default::default()
                },
                wait_for_subagents: false,
            },
            trust: TrustMode::Trusted,
            max_cost: None,
        }
    }

    async fn wait_owner(cwd: &Path, session_id: &str) -> super::super::owner::OwnerDescriptor {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(descriptor) = list_live_owners(Some(cwd))
                .into_iter()
                .find(|descriptor| descriptor.session_id().as_str() == session_id)
            {
                return descriptor;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "owner did not publish its record"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn close_owner(descriptor: super::super::owner::OwnerDescriptor) {
        let client = super::super::OwnerClient::attach(descriptor)
            .await
            .expect("attach owner");
        client.close().await.expect("close owner");
    }

    /// A spawned `run_owner` task and its descriptor, cleaned up on drop so a
    /// panicking test never leaves a live owner task or metadata record behind.
    struct OwnerHarness {
        task: Option<tokio::task::JoinHandle<Result<(), SessionError>>>,
        descriptor: Option<super::super::owner::OwnerDescriptor>,
    }

    impl OwnerHarness {
        async fn spawn(cwd: &Path, name: &str, read_only: bool) -> Self {
            let task = tokio::spawn(super::super::owner::run_owner(
                service_config(cwd),
                owner_request(cwd, name, read_only),
                std::time::Duration::from_secs(30),
            ));
            // Hold the guard from the moment the task exists so a panic in
            // `wait_owner` drops it and aborts the task.
            let mut harness = Self {
                task: Some(task),
                descriptor: None,
            };
            harness.descriptor = Some(wait_owner(cwd, name).await);
            harness
        }

        async fn close(mut self) {
            if let Some(descriptor) = self.descriptor.clone() {
                close_owner(descriptor).await;
                self.descriptor = None;
            }
            if let Some(task) = self.task.take() {
                task.await.expect("owner task").expect("owner closes");
            }
        }
    }

    impl Drop for OwnerHarness {
        fn drop(&mut self) {
            if let Some(task) = self.task.take() {
                task.abort();
            }
            if let Some(descriptor) = self.descriptor.take() {
                super::super::reap_owner_descriptor(&descriptor);
            }
        }
    }

    #[test]
    fn a_live_read_only_owner_does_not_block_a_writer() {
        hrdr_test_support::with_test_env(|_tmp| {
            block_on(async {
                let store = crate::SessionStore::at_default();
                let (_dir, cwd) = temp_cwd();
                let owner = OwnerHarness::spawn(&cwd, "reader", true).await;
                let hosts = empty_hosts();
                check_writer_conflict(&store, &cwd, &SessionId::new("writer"), false, &hosts)
                    .expect("a live read-only owner must not block a writer");
                owner.close().await;
            });
        });
    }
}
