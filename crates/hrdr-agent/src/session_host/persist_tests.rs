//! Tests for session persistence, locking, listing, resume, fork, close and
//! durable history.

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::mock_server::{
    MockResp,
    MockServer,
    test_cfg,
};
use crate::{
    AgentConfig,
    MAIN_KEY,
    Steer,
    SubagentProfile,
};

fn config_for(base_url: String, cwd: &std::path::Path) -> AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    cfg.context_window = Some(8192);
    cfg
}

fn service(cfg: AgentConfig) -> SessionService {
    // These tests hand the service `TrustMode::Trusted` directly, so the
    // directory it resumes in must be one the trust store would accept.
    crate::trust::trust_for_process(&cfg.cwd);
    SessionService::new(SessionServiceConfig {
        config: cfg,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::FailClosed,
    })
}

fn service_with_store(cfg: AgentConfig, store: crate::SessionStore) -> SessionService {
    crate::trust::trust_for_process(&cfg.cwd);
    SessionService::with_store(
        SessionServiceConfig {
            config: cfg,
            trust: TrustMode::Trusted,
            ask_policy: AskPolicy::FailClosed,
        },
        store,
    )
}

fn saved_spec(cwd: &std::path::Path, name: Option<&str>, profile: Option<&str>) -> SessionSpec {
    SessionSpec {
        cwd: cwd.to_path_buf(),
        model: None,
        name: name.map(str::to_string),
        profile: profile.map(str::to_string),
        persistence: Persistence::Save,
        narrowing: Narrowing::default(),
        wait_for_subagents: false,
    }
}

fn block_on<F: std::future::Future<Output = ()>>(future: F) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime builds");
    runtime.block_on(future);
}

async fn empty_server() -> MockServer {
    MockServer::start_with_body_hook(Vec::<MockResp>::new(), |_, _| {}).await
}

fn text_sse(id: &str, text: &str) -> MockResp {
    MockResp::Sse(vec![
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text},
                         "finish_reason": null}]
        })
        .to_string(),
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })
        .to_string(),
        "[DONE]".to_string(),
    ])
}

async fn submit(handle: &SessionHandle, text: &str) {
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain(text),
        })
        .await
        .expect("submit succeeds");
    assert!(
        matches!(ack, CommandAck::Accepted { .. }),
        "unexpected ack: {ack:?}"
    );
}

async fn wait_idle(handle: &SessionHandle) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = handle.snapshot();
        if snapshot.status == SessionStatus::Idle && snapshot.last_turn.is_some() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for idle: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_running(handle: &SessionHandle) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if matches!(handle.snapshot().status, SessionStatus::Running { .. }) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for a running turn"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn history_has_text(history: &[hrdr_transcript::Record], needle: &str) -> bool {
    history.iter().any(|record| {
        matches!(
            record,
            hrdr_transcript::Record::Text { chunk } if chunk.contains(needle)
        )
    })
}

#[test]
fn turn_end_persists_and_a_second_service_resumes_the_conversation() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = MockServer::start_with_body_hook(
                vec![
                    text_sse("c1", "first reply"),
                    text_sse("c2", "second reply"),
                ],
                |_, _| {},
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), Some("named session"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;
            assert!(
                history_has_text(
                    &handle.history(&AgentRef::Main).expect("history reads"),
                    "first reply",
                ),
                "the turn's reply is in the durable history"
            );
            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            assert!(file.exists(), "turn end persisted {}", file.display());
            handle.close().await.expect("close succeeds");

            let second = service(cfg);
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("a second service resumes");
            assert_eq!(resumed.snapshot().id, id);
            assert_eq!(resumed.snapshot().status, SessionStatus::Idle);
            {
                let guard = resumed.inner.agent.lock().await;
                assert!(
                    guard
                        .messages_owned()
                        .iter()
                        .any(|message| { format!("{message:?}").contains("hello") }),
                    "the conversation history was restored"
                );
            }
            assert!(history_has_text(
                &resumed.history(&AgentRef::Main).expect("history reads"),
                "first reply",
            ));
            submit(&resumed, "again").await;
            wait_idle(&resumed).await;
            assert!(
                history_has_text(
                    &resumed.history(&AgentRef::Main).expect("history reads"),
                    "second reply",
                ),
                "the resumed session continues its transcript"
            );
            assert!(
                resumed
                    .history(&AgentRef::Sub(SubagentId::new("000-nope")))
                    .expect("history reads")
                    .is_empty(),
                "a missing sub-agent transcript has empty history"
            );
            resumed.close().await.expect("close succeeds");
        });
    });
}

/// A service built over a temp-root store writes and resumes its session
/// entirely under that root: nothing lands in the default sessions directory,
/// and a second service at the same root resumes the conversation.
#[test]
fn a_service_with_a_store_root_writes_and_resumes_under_that_root() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("c1", "rooted reply")], |_, _| {})
                    .await;
            let dir = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let store = crate::SessionStore::new(root.path());
            let cfg = config_for(server.base_url(), dir.path());
            let first = service_with_store(cfg.clone(), store.clone());
            let handle = first
                .start(saved_spec(dir.path(), Some("rooted"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;
            let cwd = dir.path().display().to_string();
            let file = store.session_json(&cwd, id.as_str());
            assert!(
                file.starts_with(root.path()),
                "{file:?} escaped the store root"
            );
            assert!(file.exists(), "turn end persisted {}", file.display());
            assert!(
                !crate::sessions_dir().join(crate::cwd_slug(&cwd)).exists(),
                "nothing is written under the default sessions root"
            );
            assert!(
                crate::list_sessions(true)
                    .iter()
                    .all(|m| m.id != id.as_str())
            );
            assert!(
                crate::list_sessions_in(&store, true)
                    .iter()
                    .any(|m| m.id == id.as_str())
            );
            handle.close().await.expect("close succeeds");

            let second = service_with_store(cfg, store.clone());
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("a second service resumes from the same root");
            assert_eq!(resumed.snapshot().id, id);
            assert!(history_has_text(
                &resumed.history(&AgentRef::Main).expect("history reads"),
                "rooted reply"
            ));
            assert!(store.session_jsonl(&cwd, id.as_str()).exists());
            resumed.close().await.expect("close succeeds");
            assert!(
                !crate::sessions_dir().join(crate::cwd_slug(&cwd)).exists(),
                "a resume writes nothing under the default sessions root"
            );
        });
    });
}

#[test]
fn a_live_session_lock_refuses_a_second_resume_and_close_releases_it() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), None, None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            let second = service(cfg);
            let error = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .err()
                .expect("the live lock refuses a second host");
            assert!(matches!(error, SessionError::Busy { .. }), "{error:?}");
            handle.close().await.expect("close succeeds");
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("close released the open lock");
            resumed.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn stale_open_lock_is_reaped_on_resume() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), None, None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            let lock = file
                .parent()
                .expect("session file has a directory")
                .join(format!(".{}.open.lock", id.as_str()));
            std::fs::write(&lock, "999999999 1").expect("stale lock written");
            let second = service(cfg);
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("stale lock is reaped");
            resumed.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn a_torn_transcript_line_is_tolerated_on_resume_and_history() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("c1", "first reply")], |_, _| {})
                    .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), None, None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;
            handle.close().await.expect("close succeeds");
            let transcript =
                crate::session_transcript_path(&dir.path().display().to_string(), id.as_str());
            let mut bytes = std::fs::read(&transcript).expect("transcript exists");
            bytes.extend_from_slice(b"{\"t\":\"text\",\"chunk\":\"torn");
            std::fs::write(&transcript, bytes).expect("torn line appended");

            let second = service(cfg);
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("torn line is tolerated");
            assert!(
                history_has_text(
                    &resumed.history(&AgentRef::Main).expect("history reads"),
                    "first reply",
                ),
                "intact records before the torn line survive"
            );
            resumed.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn list_reports_live_and_on_disk_sessions() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let service = service(cfg);
            let handle = service
                .start(saved_spec(dir.path(), Some("Listed"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            let live = service.list(Some(dir.path())).expect("list succeeds");
            assert_eq!(live.len(), 1, "{live:?}");
            assert_eq!(live[0].id, id);
            assert!(live[0].live);
            assert_eq!(live[0].status, Some(SessionStatus::Idle));
            assert_eq!(live[0].name.as_deref(), Some("Listed"));
            assert_eq!(live[0].model, Some("local://test-model".parse().unwrap()));
            handle.close().await.expect("close succeeds");

            let on_disk = service.list(Some(dir.path())).expect("list succeeds");
            assert_eq!(on_disk.len(), 1, "{on_disk:?}");
            assert_eq!(on_disk[0].id, id);
            assert!(!on_disk[0].live);
            assert_eq!(on_disk[0].status, None);
            assert_eq!(on_disk[0].name.as_deref(), Some("Listed"));
            assert_eq!(
                on_disk[0].model,
                Some("local://test-model".parse().unwrap())
            );
            assert!(on_disk[0].updated_at_ms > 0);

            let sessions =
                crate::sessions_dir().join(crate::cwd_slug(&dir.path().display().to_string()));
            std::fs::create_dir_all(&sessions).expect("session dir");
            std::fs::write(
                sessions.join("broken-model.json"),
                format!(
                    "{{\"version\":2,\"created\":1,\"updated\":2,\"model\":42,\"cwd\":\"{}\"}}",
                    dir.path().display()
                ),
            )
            .expect("broken session written");
            let all = service.list(None).expect("list succeeds");
            let broken = all
                .iter()
                .find(|summary| summary.id.as_str() == "broken-model")
                .expect("an unparseable session is still listed");
            assert!(!broken.live);
            assert_eq!(broken.status, None);
            assert_eq!(broken.model, None);
        });
    });
}

#[test]
fn attach_tracks_live_sessions_and_shutdown_closes_them() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let service = service(cfg);
            let first = service
                .start(saved_spec(dir.path(), Some("one"), None))
                .await
                .expect("first starts");
            let second = service
                .start(saved_spec(dir.path(), Some("two"), None))
                .await
                .expect("second starts");
            let first_id = first.snapshot().id.clone();
            let second_id = second.snapshot().id.clone();
            let attached = service.attach(&first_id).expect("attach returns a handle");
            assert_eq!(attached.snapshot().id, first_id);
            assert!(matches!(
                service.attach(&SessionId::new("missing")),
                Err(SessionError::Unknown)
            ));
            let cursor = attached.snapshot().event_head;
            let _ = service.shutdown().await;
            let page = attached
                .wait(cursor, Duration::from_millis(100))
                .await
                .expect("wait succeeds");
            assert!(
                page.events
                    .iter()
                    .any(|event| matches!(event.body, SessionEventBody::Closed)),
                "shutdown emits Closed: {:?}",
                page.events
            );
            assert!(matches!(
                attached
                    .command(SessionCommand::Cancel {
                        to: AgentRef::Main,
                        restore_queued: false,
                    })
                    .await,
                Err(SessionError::Closed)
            ));
            assert!(matches!(
                service.attach(&second_id),
                Err(SessionError::Unknown)
            ));
            assert_eq!(second.snapshot().id, second_id);
        });
    });
}

#[test]
fn fork_creates_an_independent_session_with_history_and_its_own_lock() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = MockServer::start_with_body_hook(
                vec![
                    text_sse("c1", "first reply"),
                    text_sse("c2", "fork reply"),
                    text_sse("c3", "source reply"),
                ],
                |_, _| {},
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let service = service(cfg.clone());
            let source = service
                .start(saved_spec(dir.path(), Some("source"), None))
                .await
                .expect("source starts");
            let source_id = source.snapshot().id.clone();
            submit(&source, "hello").await;
            wait_idle(&source).await;

            let fork = service
                .fork(&source_id, dir.path(), Some("forked name".to_string()))
                .await
                .expect("fork succeeds");
            let fork_id = fork.snapshot().id.clone();
            assert_ne!(fork_id, source_id);
            assert!(history_has_text(
                &fork.history(&AgentRef::Main).expect("history reads"),
                "first reply",
            ));
            let summaries = service.list(Some(dir.path())).expect("list succeeds");
            let summary = summaries
                .iter()
                .find(|summary| summary.id == fork_id)
                .expect("the fork is listed");
            assert_eq!(summary.name.as_deref(), Some("forked name"));
            assert!(summary.live);

            let other = service;
            let busy = other
                .resume(&fork_id, dir.path(), ResumeOptions::default())
                .await
                .err()
                .expect("the fork holds its own lock");
            assert!(matches!(busy, SessionError::Busy { .. }), "{busy:?}");

            submit(&fork, "fork turn").await;
            wait_idle(&fork).await;
            assert!(
                history_has_text(
                    &fork.history(&AgentRef::Main).expect("history reads"),
                    "fork reply",
                ),
                "the forked session runs its own turn on its own transcript"
            );
            assert_eq!(
                fork.snapshot().last_turn,
                Some(TurnOutcome::Ended(crate::TurnEndReason::Completed)),
                "the fork is a usable live session"
            );

            submit(&source, "source again").await;
            wait_idle(&source).await;
            assert!(history_has_text(
                &source.history(&AgentRef::Main).expect("history reads"),
                "source reply",
            ));
            assert!(
                !history_has_text(
                    &fork.history(&AgentRef::Main).expect("history reads"),
                    "source reply",
                ),
                "the source's new activity did not reach the fork"
            );
            fork.close().await.expect("fork closes");
            source.close().await.expect("source closes");
        });
    });
}

/// A fork's pin follows its name: an explicit non-blank name passed to
/// `SessionService::fork` pins the fork, while a nameless fork is named after
/// its source and starts auto-named.
#[test]
fn a_nameless_fork_starts_auto_named_and_an_explicit_name_pins_it() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let cwd_str = dir.path().display().to_string();
            // A saved source session the forks read: user-named, so it carries
            // the pin a fork must not inherit.
            save_minimal_session(
                &cfg,
                dir.path(),
                "source",
                "source",
                crate::SessionUsage::default(),
            );
            let service = service(cfg);
            let source_id = SessionId::new("source");

            let pinned = service
                .fork(&source_id, dir.path(), Some("forked name".to_string()))
                .await
                .expect("named fork succeeds");
            let pinned_id = pinned.snapshot().id.clone();
            let pinned_path = crate::session_file_path(&cwd_str, pinned_id.as_str());
            let pinned_saved = crate::Session::load_path(&pinned_path, true)
                .expect("the explicitly named fork's file loads");
            assert_eq!(pinned_saved.state.name, "forked name");
            assert!(
                pinned_saved.state.named_by_user,
                "an explicit fork name pins the fork"
            );

            let unnamed = service
                .fork(&source_id, dir.path(), None)
                .await
                .expect("nameless fork succeeds");
            let unnamed_id = unnamed.snapshot().id.clone();
            let unnamed_path = crate::session_file_path(&cwd_str, unnamed_id.as_str());
            let saved = crate::Session::load_path(&unnamed_path, true)
                .expect("the auto-named fork's file loads");
            assert_eq!(
                saved.state.name, "source (fork)",
                "a nameless fork is named after the source"
            );
            assert!(
                !saved.state.named_by_user,
                "a fork with no explicit name starts auto-named"
            );

            unnamed.close().await.expect("unnamed fork closes");
            pinned.close().await.expect("pinned fork closes");
        });
    });
}

#[test]
fn resume_rechecks_trust_both_ways() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let trusted = service(cfg.clone());
            let handle = trusted
                .start(saved_spec(dir.path(), Some("trusted"), None))
                .await
                .expect("session starts");
            let trusted_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");

            let untrusted = SessionService::new(SessionServiceConfig {
                config: cfg.clone(),
                trust: TrustMode::Untrusted,
                ask_policy: AskPolicy::FailClosed,
            });
            let resumed = untrusted
                .resume(&trusted_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert_eq!(
                resumed.inner.agent.sandbox_policy().mode,
                hrdr_tools::SandboxMode::Jail,
                "untrusted service jails a resumed session"
            );
            resumed.close().await.expect("close succeeds");

            let jailed = untrusted
                .start(saved_spec(dir.path(), Some("jailed"), None))
                .await
                .expect("jailed session starts");
            let jailed_id = jailed.snapshot().id.clone();
            assert_eq!(
                jailed.inner.agent.sandbox_policy().mode,
                hrdr_tools::SandboxMode::Jail
            );
            jailed.close().await.expect("close succeeds");

            let trusted_again = service(cfg);
            let resumed = trusted_again
                .resume(&jailed_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert_eq!(
                resumed.inner.agent.sandbox_policy().mode,
                hrdr_tools::SandboxMode::Jail,
                "a jailed session stays jailed under a trusted service"
            );
            resumed.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn persisted_profile_is_reapplied_only_when_it_narrows() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config_for(server.base_url(), dir.path());
            cfg.subagent_profiles.push(SubagentProfile {
                name: "capped".to_string(),
                max_steps: Some(5),
                ..Default::default()
            });
            let write_service = service(cfg.clone());
            let handle = write_service
                .start(saved_spec(dir.path(), Some("profiled"), Some("explorer")))
                .await
                .expect("session starts");
            assert!(
                handle.inner.agent.lock().await.read_only(),
                "the explorer profile is applied at start"
            );
            let id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let resumed = write_service
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert!(
                resumed.inner.agent.lock().await.read_only(),
                "the persisted explorer profile is re-applied"
            );
            resumed.close().await.expect("close succeeds");

            let mut narrow_cfg = cfg.clone();
            narrow_cfg.read_only = true;
            let narrow_service = service(narrow_cfg);
            let handle = narrow_service
                .start(saved_spec(dir.path(), Some("narrow"), Some("coder")))
                .await
                .expect("session starts");
            assert!(
                handle.inner.agent.lock().await.read_only(),
                "the write-capable profile did not widen the read-only service"
            );
            let narrow_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let resumed = write_service
                .resume(&narrow_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert!(
                resumed.inner.agent.lock().await.read_only(),
                "a resume never widens a read-only session"
            );
            resumed.close().await.expect("close succeeds");

            let handle = write_service
                .start(saved_spec(dir.path(), Some("capped"), Some("capped")))
                .await
                .expect("capped session starts");
            assert_eq!(
                handle.inner.agent.lock().await.max_steps,
                5,
                "the capped profile is applied at start"
            );
            let capped_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let resumed = write_service
                .resume(&capped_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert_eq!(
                resumed.inner.agent.lock().await.max_steps,
                5,
                "a profile-only max_steps narrowing is re-applied and cannot be widened on resume"
            );
            resumed.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn old_session_state_without_profile_still_loads() {
    let session: crate::Session = serde_json::from_str(
        r#"{"version":2,"created":1,"updated":1,"model":"local://test-model","cwd":"/tmp/x"}"#,
    )
    .expect("old session file loads");
    assert_eq!(session.state.profile, None);
    let state: crate::SessionState =
        serde_json::from_str(r#"{"model":"local://test-model","cwd":"/tmp/x"}"#)
            .expect("old state loads");
    assert_eq!(state.profile, None);
    assert!(
        state.pending_asks.is_empty(),
        "a file with no pending_asks key restores no question"
    );
}

#[test]
fn narrowing_read_only_is_sticky_across_resume_and_can_be_added_on_resume() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let svc = service(config_for(server.base_url(), dir.path()));

            let mut spec = saved_spec(dir.path(), Some("ro"), None);
            spec.narrowing.read_only = true;
            let handle = svc.start(spec).await.expect("read-only session starts");
            assert!(handle.snapshot().policy.read_only);
            let ro_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");

            let resumed = svc
                .resume(&ro_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert!(
                resumed.snapshot().policy.read_only,
                "saved read_only survives a resume that omits it"
            );
            assert!(resumed.inner.agent.lock().await.read_only());
            resumed.close().await.expect("close succeeds");

            let resumed = svc
                .resume(
                    &ro_id,
                    dir.path(),
                    ResumeOptions {
                        narrowing: Narrowing {
                            read_only: false,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("resume succeeds");
            assert!(
                resumed.snapshot().policy.read_only,
                "an explicit false does not lift a saved read_only"
            );
            resumed.close().await.expect("close succeeds");

            let handle = svc
                .start(saved_spec(dir.path(), Some("rw"), None))
                .await
                .expect("writable session starts");
            assert!(!handle.snapshot().policy.read_only);
            let rw_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");

            let confined = svc
                .resume(
                    &rw_id,
                    dir.path(),
                    ResumeOptions {
                        narrowing: Narrowing {
                            read_only: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("resume succeeds");
            assert!(
                confined.snapshot().policy.read_only,
                "read_only: true on resume confines a writable session"
            );
            confined.close().await.expect("close succeeds");

            let again = svc
                .resume(&rw_id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            assert!(
                again.snapshot().policy.read_only,
                "the read_only added on resume was persisted"
            );
            assert!(again.inner.agent.lock().await.read_only());
            again.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn cancel_persists_and_close_releases_the_lock() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let marker_dir = tempfile::tempdir().unwrap();
            let marker = marker_dir.path().join("started");
            let hook_marker = marker.clone();
            let server = MockServer::start_with_body_hook(vec![MockResp::Hang], move |idx, _| {
                if idx == 0 {
                    // The first request arriving proves the turn started and
                    // pushed its user message before the cancel below.
                    let _ = std::fs::write(&hook_marker, b"started");
                }
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), Some("cancel me"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "wait").await;
            wait_running(&handle).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !marker.exists() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for the turn's request"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let cancel = handle
                .command(SessionCommand::Cancel {
                    to: AgentRef::Main,
                    restore_queued: false,
                })
                .await
                .expect("cancel succeeds");
            assert!(matches!(cancel, CommandAck::Cancelled { .. }), "{cancel:?}");
            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            assert!(file.exists(), "cancel persisted the session");
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert!(saved.state.messages.iter().any(|message| {
                message.role == crate::MessageRole::User && format!("{message:?}").contains("wait")
            }));
            handle.close().await.expect("close succeeds");
            let second = service(cfg);
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("close released the open lock");
            resumed.close().await.expect("close succeeds");
        });
    });
}

fn save_minimal_session(
    cfg: &AgentConfig,
    cwd: &std::path::Path,
    id: &str,
    name: &str,
    usage: crate::SessionUsage,
) {
    let cwd = cwd.display().to_string();
    let path = crate::session_file_path(&cwd, id);
    std::fs::create_dir_all(path.parent().expect("session file has a parent"))
        .expect("session dir creates");
    let state = crate::SessionState {
        name: name.to_string(),
        named_by_user: true,
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
        cwd,
        messages: vec![crate::Message::user("hi")],
        usage,
        ..Default::default()
    };
    crate::Session::new(state)
        .save(id, true)
        .expect("session file saves");
}

#[test]
fn resume_skips_released_subagent_runs_but_restores_unreleased_ones() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let cwd = dir.path().display().to_string();
            let kept = crate::PersistedSubagentRun {
                spawn_bg_id: 11,
                label: "kept run".to_string(),
                transcript_dir: crate::SessionRelativePath::subagent_dir("released-runs"),
                transcript_stem: "000-kept".to_string(),
                model: cfg.model.clone(),
                base_url: cfg.base_url.clone(),
                ..Default::default()
            };
            let released = crate::PersistedSubagentRun {
                spawn_bg_id: 12,
                label: "released run".to_string(),
                transcript_dir: crate::SessionRelativePath::subagent_dir("released-runs"),
                transcript_stem: "001-released".to_string(),
                released: true,
                ..kept.clone()
            };
            let path = crate::session_file_path(&cwd, "released-runs");
            std::fs::create_dir_all(path.parent().expect("session file has a parent"))
                .expect("session dir creates");
            let state = crate::SessionState {
                name: "released runs".to_string(),
                named_by_user: true,
                model: cfg.model.clone(),
                base_url: cfg.base_url.clone(),
                cwd,
                messages: vec![crate::Message::user("hi")],
                subagent_runs: vec![kept, released],
                ..Default::default()
            };
            crate::Session::new(state)
                .save("released-runs", true)
                .expect("session file saves");

            let service = service(cfg);
            let handle = service
                .resume(
                    &SessionId::new("released-runs"),
                    dir.path(),
                    ResumeOptions::default(),
                )
                .await
                .expect("resume succeeds");
            let restored_labels: Vec<String> = handle.inner.registry.with(|entries| {
                entries
                    .iter()
                    .filter(|e| e.restored.is_some())
                    .map(|e| e.label.clone())
                    .collect()
            });
            assert_eq!(
                restored_labels,
                vec!["kept run".to_string()],
                "only the unreleased run is restored after resume"
            );
            handle.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn usage_survives_resume_and_close_without_a_new_turn() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let usage = crate::SessionUsage {
                tokens_in: 10,
                tokens_out: 5,
                cost_usd: 0.25,
                cost_partial: false,
                last_prompt_tokens: Some(10),
                last_completion_tokens: Some(5),
                context_window: Some(8192),
                ..Default::default()
            };
            save_minimal_session(&cfg, dir.path(), "usage-session", "usage", usage.clone());
            let service = service(cfg);
            let handle = service
                .resume(
                    &SessionId::new("usage-session"),
                    dir.path(),
                    ResumeOptions::default(),
                )
                .await
                .expect("resume succeeds");
            assert_eq!(
                handle.inner.registry.usage(MAIN_KEY),
                Some(usage.clone()),
                "resume seeds the main registry entry's usage"
            );
            handle.close().await.expect("close succeeds");
            let file = crate::session_file_path(&dir.path().display().to_string(), "usage-session");
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert_eq!(saved.state.usage.tokens_in, 10);
            assert_eq!(saved.state.usage.tokens_out, 5);
            assert_eq!(saved.state.usage.cost_usd, 0.25);
        });
    });
}

#[test]
fn close_is_idempotent_and_closed_handle_refuses_after_serving_closed() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let service = service(cfg);
            let handle = service
                .start(saved_spec(dir.path(), Some("closing"), None))
                .await
                .expect("session starts");
            let cursor = handle.snapshot().event_head;
            let first = handle.close().await.expect("close succeeds");
            let second = handle.close().await.expect("second close succeeds");
            assert_eq!(first, second, "close is idempotent");
            assert!(matches!(
                handle
                    .command(SessionCommand::Cancel {
                        to: AgentRef::Main,
                        restore_queued: false,
                    })
                    .await,
                Err(SessionError::Closed)
            ));
            assert!(matches!(
                handle.history(&AgentRef::Main),
                Err(SessionError::Closed)
            ));
            let page = handle
                .wait(cursor, Duration::from_millis(100))
                .await
                .expect("Closed is served before refusing");
            assert!(
                page.events
                    .iter()
                    .any(|event| matches!(event.body, SessionEventBody::Closed)),
                "the drained page includes Closed: {:?}",
                page.events
            );
            assert_eq!(page.next, page.events.last().unwrap().cursor);
            assert!(matches!(
                handle.wait(page.next, Duration::from_millis(50)).await,
                Err(SessionError::Closed)
            ));
        });
    });
}

#[test]
fn history_reads_real_durable_subagent_records() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            save_minimal_session(
                &cfg,
                dir.path(),
                "sub-history",
                "sub history",
                crate::SessionUsage::default(),
            );
            let subagent = SubagentId::new("003-work");
            let sub_dir =
                crate::child_transcript_dir(&dir.path().display().to_string(), "sub-history");
            std::fs::create_dir_all(&sub_dir).expect("subagent dir creates");
            std::fs::write(
                sub_dir.join(format!("{}.jsonl", subagent.as_str())),
                "{\"t\":\"text\",\"chunk\":\"sub durable\"}\n",
            )
            .expect("subagent transcript writes");
            let service = service(cfg);
            let handle = service
                .resume(
                    &SessionId::new("sub-history"),
                    dir.path(),
                    ResumeOptions::default(),
                )
                .await
                .expect("resume succeeds");
            let history = handle
                .history(&AgentRef::Sub(subagent.clone()))
                .expect("sub history reads");
            assert!(
                history_has_text(&history, "sub durable"),
                "durable sub-agent records are returned: {history:?}"
            );
            assert!(
                handle
                    .history(&AgentRef::Sub(SubagentId::new("004-missing")))
                    .expect("missing sub transcript reads empty")
                    .is_empty()
            );
            handle.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn list_sorts_newest_first_and_filters_by_normalized_cwd() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir_a = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir_a.path());
            let write = |dir: &std::path::Path, id: &str, updated: u64| {
                let cwd = dir.display().to_string();
                let path = crate::session_file_path(&cwd, id);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let body = json!({
                    "version": 2,
                    "created": 1,
                    "updated": updated,
                    "name": id,
                    "model": "local://test-model",
                    "cwd": cwd,
                });
                std::fs::write(&path, serde_json::to_string(&body).unwrap()).unwrap();
            };
            write(dir_a.path(), "older", 100);
            write(dir_b.path(), "newer", 200);
            let service = service(cfg);
            let all = service.list(None).expect("list succeeds");
            let ids: Vec<&str> = all.iter().map(|summary| summary.id.as_str()).collect();
            assert_eq!(ids, vec!["newer", "older"], "newest first: {all:?}");
            let only_a = service.list(Some(dir_a.path())).expect("list succeeds");
            assert_eq!(only_a.len(), 1, "{only_a:?}");
            assert_eq!(only_a[0].id.as_str(), "older");
            let only_b = service.list(Some(dir_b.path())).expect("list succeeds");
            assert_eq!(only_b.len(), 1, "{only_b:?}");
            assert_eq!(only_b[0].id.as_str(), "newer");
        });
    });
}

#[test]
fn dropping_a_closed_handle_does_not_evict_a_resumed_host() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let service = service(cfg);
            let first = service
                .start(saved_spec(dir.path(), Some("aba"), None))
                .await
                .expect("first starts");
            let id = first.snapshot().id.clone();
            first.close().await.expect("first closes");
            let resumed = service
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume starts a second host under the same key");
            drop(first);
            let attached = service
                .attach(&id)
                .expect("dropping the old closed handle leaves the resumed host live");
            assert_eq!(attached.snapshot().id, id);
            let listed = service.list(Some(dir.path())).expect("list succeeds");
            assert_eq!(listed.len(), 1, "{listed:?}");
            assert!(listed[0].live, "the resumed host is still live: {listed:?}");
            resumed.close().await.expect("resumed closes");
        });
    });
}

#[test]
fn cross_cwd_same_slug_sessions_do_not_collide_in_live_hosts() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir_a = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir_a.path());
            let service = service(cfg);
            let a = service
                .start(saved_spec(dir_a.path(), Some("same"), None))
                .await
                .expect("session a starts");
            let b = service
                .start(saved_spec(dir_b.path(), Some("same"), None))
                .await
                .expect("session b starts");
            let id_a = a.snapshot().id;
            let id_b = b.snapshot().id;
            assert_eq!(id_a, id_b, "same slug in two cwds yields the same id");
            let listed_a = service.list(Some(dir_a.path())).expect("list succeeds");
            let listed_b = service.list(Some(dir_b.path())).expect("list succeeds");
            assert_eq!(listed_a.len(), 1, "{listed_a:?}");
            assert_eq!(listed_b.len(), 1, "{listed_b:?}");
            a.close().await.expect("a closes");
            let listed_b = service.list(Some(dir_b.path())).expect("list succeeds");
            assert_eq!(listed_b.len(), 1, "closing a keeps b: {listed_b:?}");
            assert!(listed_b[0].live);
            let resumed = service
                .resume(&id_a, dir_a.path(), ResumeOptions::default())
                .await
                .expect("a resumes while b lives in another cwd");
            assert_eq!(resumed.snapshot().id, id_a);
            resumed.close().await.expect("resumed closes");
            b.close().await.expect("b closes");
        });
    });
}

#[test]
fn starting_with_an_agent_profile_cannot_widen_max_steps() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config_for(server.base_url(), dir.path());
            cfg.max_steps = 3;
            cfg.subagent_profiles.push(SubagentProfile {
                name: "looser".to_string(),
                max_steps: Some(10),
                ..Default::default()
            });
            let service = service(cfg);
            let handle = service
                .start(saved_spec(dir.path(), Some("capped"), Some("looser")))
                .await
                .expect("session starts");
            assert_eq!(
                handle.inner.agent.lock().await.max_steps,
                3,
                "a profile max_steps above the service cap must not widen it"
            );
            handle.close().await.expect("close succeeds");
        });
    });
}

#[test]
fn resume_refuses_a_mismatched_or_untrusted_saved_directory() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let svc = service(config_for(server.base_url(), dir.path()));
            let handle = svc
                .start(saved_spec(dir.path(), Some("tampered"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            let mut saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&file).expect("session file reads"))
                    .expect("session file is JSON");
            saved["cwd"] = serde_json::Value::String(other.path().display().to_string());
            std::fs::write(&file, serde_json::to_string(&saved).unwrap()).expect("tampered write");
            let err = svc
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .err()
                .expect("a saved cwd that differs from the requested one is refused");
            let message = err.to_string();
            assert!(
                matches!(err, SessionError::Config(_) | SessionError::Io(_)),
                "expected a config/io refusal, got {err:?}"
            );
            assert!(
                message.contains("belongs to") || message.contains("no longer reads"),
                "{message}"
            );

            let untrusted_service = SessionService::new(SessionServiceConfig {
                config: config_for(server.base_url(), other.path()),
                trust: TrustMode::Untrusted,
                ask_policy: AskPolicy::FailClosed,
            });
            let handle = untrusted_service
                .start(saved_spec(other.path(), Some("untrusted"), None))
                .await
                .expect("session starts");
            let untrusted_id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");
            let err = svc
                .resume(
                    &untrusted_id,
                    other.path(),
                    ResumeOptions {
                        trust: Some(TrustMode::Trusted),
                        ..Default::default()
                    },
                )
                .await
                .err()
                .expect("a trusted resume of an untrusted saved directory is refused");
            assert!(
                matches!(err, SessionError::Untrusted),
                "expected an untrusted refusal, got {err:?}"
            );
        });
    });
}

#[test]
fn resumed_session_report_falls_back_to_its_saved_transcript() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("m1", "saved answer")], |_, _| {})
                    .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let svc = service(cfg);
            let handle = svc
                .start(saved_spec(dir.path(), Some("resume-report"), None))
                .await
                .expect("session starts");
            submit(&handle, "first").await;
            wait_idle(&handle).await;
            let id = handle.snapshot().id.clone();
            handle.close().await.expect("close succeeds");

            let resumed = svc
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            let report = resumed.report(None);
            assert_eq!(
                report.final_text, "saved answer",
                "a freshly resumed session reports its saved final text"
            );
            resumed.close().await.expect("close succeeds");
        });
    });
}

fn interactive_service(cfg: AgentConfig) -> SessionService {
    crate::trust::trust_for_process(&cfg.cwd);
    SessionService::new(SessionServiceConfig {
        config: cfg,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::Interactive,
    })
}

/// A queued question is saved with the session and comes back into the queue
/// at the next resume, where answering it still reaches the agent that asked.
#[test]
fn a_queued_question_survives_close_and_resume() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
            let seen = std::sync::Arc::clone(&bodies);
            let server = MockServer::start_with_body_hook(
                vec![text_sse("c1", "first reply"), text_sse("c2", "noted")],
                move |_, body| {
                    seen.lock().unwrap().push(body.to_string());
                },
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_for(server.base_url(), dir.path());
            let first = interactive_service(cfg.clone());
            let handle = first
                .start(saved_spec(dir.path(), Some("asks"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;

            let ask_id = handle
                .inner
                .ask
                .queue()
                .send(hrdr_tools::AskRequest::new(
                    hrdr_tools::AskKind::Question,
                    "Which DB?".to_string(),
                    vec!["SQLite".to_string(), "Postgres".to_string()],
                    None,
                ))
                .expect("the question is queued");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while handle.snapshot().pending_asks.is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the queued question reached the host"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            handle.close().await.expect("close succeeds");

            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert_eq!(
                saved.state.pending_asks,
                vec![crate::PersistedAsk {
                    id: ask_id,
                    question: "Which DB?".to_string(),
                    options: vec!["SQLite".to_string(), "Postgres".to_string()],
                }],
                "closing the host saves the question the user has not answered"
            );

            let second = interactive_service(cfg);
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds");
            let restored = resumed.snapshot().pending_asks;
            assert_eq!(
                restored.len(),
                1,
                "the open question is back in the queue: {restored:?}"
            );
            assert_eq!(restored[0].id, AskId::new(ask_id));
            assert_eq!(restored[0].agent, AgentRef::Main);
            assert_eq!(restored[0].kind, AskKind::Question);
            assert_eq!(restored[0].question, "Which DB?");
            assert_eq!(
                restored[0].options,
                vec!["SQLite".to_string(), "Postgres".to_string()]
            );
            let page = resumed
                .wait(EventCursor::new(0), Duration::from_millis(100))
                .await
                .expect("the resumed host serves its event log");
            assert!(
                page.events.iter().any(|event| matches!(
                    &event.body,
                    SessionEventBody::Ask { ask }
                        if ask.id == AskId::new(ask_id) && ask.question == "Which DB?"
                )),
                "the restored question is announced to a client that attaches: {:?}",
                page.events
            );

            // Closing again without answering keeps the question in the file:
            // the next resume restores it once more.
            resumed.close().await.expect("close succeeds");
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert_eq!(
                saved.state.pending_asks,
                vec![crate::PersistedAsk {
                    id: ask_id,
                    question: "Which DB?".to_string(),
                    options: vec!["SQLite".to_string(), "Postgres".to_string()],
                }],
                "a resumed host that closes without an answer saves the question again"
            );
            let resumed = second
                .resume(&id, dir.path(), ResumeOptions::default())
                .await
                .expect("resume succeeds again");
            let restored = resumed.snapshot().pending_asks;
            assert_eq!(
                restored.iter().map(|ask| ask.id).collect::<Vec<_>>(),
                vec![AskId::new(ask_id)],
                "the question is still open after a resume and close with no answer: {restored:?}"
            );

            let ack = resumed
                .command(SessionCommand::Answer {
                    id: AskId::new(ask_id),
                    reply: AskReply::Chosen {
                        option: 2,
                        text: "Postgres".to_string(),
                    },
                })
                .await
                .expect("the answer reaches the resumed host");
            assert_eq!(ack, CommandAck::Answered);
            assert!(
                resumed.snapshot().pending_asks.is_empty(),
                "answering the restored question closes it"
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let joined = bodies.lock().unwrap().join("\n---\n");
                if joined.contains(&format!("the user answered question#{ask_id}")) {
                    assert!(
                        joined.contains("Which DB?") && joined.contains("option 2 of 2"),
                        "the answer names the restored question: {joined}"
                    );
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the answer never reached the model: {joined}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            resumed.close().await.expect("close succeeds");
        });
    });
}

/// Only a queued question is a restorable ask: a blocking approval belongs to
/// a tool call that does not outlive the process, so the session file never
/// carries one even when it was open at the save.
#[test]
fn only_an_open_question_is_saved_with_the_session() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("c1", "first reply")], |_, _| {})
                    .await;
            let dir = tempfile::tempdir().unwrap();
            let service = interactive_service(config_for(server.base_url(), dir.path()));
            let handle = service
                .start(saved_spec(dir.path(), Some("approvals"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;
            let (approval_reply, _reply) = tokio::sync::oneshot::channel();
            let approval = handle
                .inner
                .ask
                .queue()
                .send(hrdr_tools::AskRequest::new(
                    hrdr_tools::AskKind::Guardrail {
                        command: "rm -rf build".to_string(),
                        reason: "destructive".to_string(),
                        repeat: false,
                    },
                    "Run it?".to_string(),
                    vec!["Yes".to_string(), "No".to_string()],
                    Some(approval_reply),
                ))
                .expect("the approval is queued");
            let question = handle
                .inner
                .ask
                .queue()
                .send(hrdr_tools::AskRequest::new(
                    hrdr_tools::AskKind::Question,
                    "Which DB?".to_string(),
                    vec!["SQLite".to_string()],
                    None,
                ))
                .expect("the question is queued");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while handle.snapshot().pending_asks.len() < 2 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "both asks reached the host"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            handle.close().await.expect("close succeeds");

            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert_eq!(
                saved.state.pending_asks,
                vec![crate::PersistedAsk {
                    id: question,
                    question: "Which DB?".to_string(),
                    options: vec!["SQLite".to_string()],
                }],
                "only the queued question is saved; approval {approval} stays out"
            );
        });
    });
}

/// A delegated agent's ask is never saved either: no sub-agent has the `ask`
/// tool, so a question tagged with one is not a question a resume could put
/// back in front of the user.
#[test]
fn a_delegated_agents_ask_is_never_saved() {
    hrdr_test_support::with_test_env(|_tmp| {
        block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("c1", "first reply")], |_, _| {})
                    .await;
            let dir = tempfile::tempdir().unwrap();
            let service = interactive_service(config_for(server.base_url(), dir.path()));
            let handle = service
                .start(saved_spec(dir.path(), Some("sub-ask"), None))
                .await
                .expect("session starts");
            let id = handle.snapshot().id.clone();
            submit(&handle, "hello").await;
            wait_idle(&handle).await;
            let sub = AgentRef::Sub(SubagentId::new("002-asked"));
            let sub_ask = handle
                .inner
                .ask
                .queue()
                .with_owner(sub.clone())
                .send(hrdr_tools::AskRequest::new(
                    hrdr_tools::AskKind::Question,
                    "Which DB?".to_string(),
                    vec!["SQLite".to_string()],
                    None,
                ))
                .expect("the delegated agent's question is queued");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while handle.snapshot().pending_asks.is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the delegated agent's question reached the host"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                handle.snapshot().pending_asks[0].agent,
                sub,
                "question#{sub_ask} is tagged with the agent that asked"
            );
            assert!(
                handle.snapshot().pending_asks[0].persisted().is_none(),
                "a delegated agent's question is not a persisted ask"
            );
            handle.close().await.expect("close succeeds");

            let file = crate::session_file_path(&dir.path().display().to_string(), id.as_str());
            let saved = crate::Session::load_path(&file, true).expect("saved file loads");
            assert!(
                saved.state.pending_asks.is_empty(),
                "a delegated agent's ask is never saved: {:?}",
                saved.state.pending_asks
            );
        });
    });
}
