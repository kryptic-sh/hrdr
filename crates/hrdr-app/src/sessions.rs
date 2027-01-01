//! Session listing + auto-save shared by hrdr's frontends. The listing text
//! (the `/resume` picker's text fallback) and the auto-save policy (when to
//! write, how the file id is assigned) are representation-independent, so a
//! frontend's session listing + continuous auto-save build them from here.
//! Resuming itself is per-frontend (it swaps in the saved
//! [`crate::SessionState`]), so that stays in the frontends.

use crate::Session;

/// The most recent resumable session for `cwd`, **opened under its open-lock**
/// so the resumed session is owned exclusively — the locked counterpart used by
/// startup auto-resume.
///
/// Selection: newest readable session for the cwd, more than a bare system
/// prompt. A corrupt file lists with no cwd, so it is never the candidate — the
/// newest readable one behind it is. Returns:
/// * `Ok(Some((id, session, lock)))` — resume this and hold the guard;
/// * `Ok(None)` — nothing worth resuming here (no candidate, a candidate that no
///   longer loads when opened, or content too thin);
/// * `Err(SessionBusy)` — the newest session is already open in another live
///   instance. Startup auto-resume treats this the same as `None` (start fresh)
///   rather than surfacing a jarring error; only an explicit `/resume` refuses.
pub fn open_latest_session_for_cwd(
    cwd: &str,
    unix_style_paths: bool,
) -> Result<Option<(String, Session, crate::SessionLock)>, crate::SessionBusy> {
    open_latest_session_for_cwd_in(&crate::SessionStore::at_default(), cwd, unix_style_paths)
}

/// [`open_latest_session_for_cwd`] in `store`'s layout: the candidate is listed
/// and opened under `store`'s root.
///
/// # Errors
///
/// Returns [`crate::SessionBusy`] when the newest session is held open by
/// another live instance.
pub fn open_latest_session_for_cwd_in(
    store: &crate::SessionStore,
    cwd: &str,
    unix_style_paths: bool,
) -> Result<Option<(String, Session, crate::SessionLock)>, crate::SessionBusy> {
    // Resolve this cwd's folder first: resolving adopts an old-scheme folder
    // for the cwd into it, and the list only shows sessions already in their
    // cwd's folder.
    let _ = store.cwd_dir(cwd);
    let cur = hrdr_agent::normalize_cwd(cwd, cfg!(windows));
    let Some(meta) = crate::list_sessions_in(store, unix_style_paths)
        .into_iter()
        .find(|m| hrdr_agent::normalize_cwd(&m.cwd, cfg!(windows)) == cur)
    else {
        return Ok(None);
    };
    match Session::open_path_in(store, &meta.path, unix_style_paths) {
        Ok((session, lock)) => {
            if session.state.messages.len() > 1 {
                Ok(Some((meta.id, session, lock)))
            } else {
                // Not worth resuming — release the lock we just took.
                drop(lock);
                Ok(None)
            }
        }
        Err(crate::OpenError::Busy { pid, started }) => Err(crate::SessionBusy { pid, started }),
        Err(crate::OpenError::Load(_)) => Ok(None),
    }
}

/// Result tuple returned by [`open_latest_session_for_cwd_tail_first`]: the
/// session id, loaded session (with its newest turns), held open-lock, and an
/// optional [`crate::BackfillSpec`] for the skipped older transcript prefix.
pub type TailFirstSessionOpen = (
    String,
    Session,
    crate::SessionLock,
    Option<crate::BackfillSpec>,
);

/// Tail-first counterpart to [`open_latest_session_for_cwd`]: opens the most
/// recent resumable session for `cwd` under its open-lock, decoding only the
/// newest `target_turns` turns synchronously when an uncompressed sibling
/// `.jsonl` exists and returning an optional [`crate::BackfillSpec`] for
/// background prefix backfilling.
pub fn open_latest_session_for_cwd_tail_first(
    cwd: &str,
    unix_style_paths: bool,
    target_turns: usize,
) -> Result<Option<TailFirstSessionOpen>, crate::SessionBusy> {
    open_latest_session_for_cwd_tail_first_in(
        &crate::SessionStore::at_default(),
        cwd,
        unix_style_paths,
        target_turns,
    )
}

/// [`open_latest_session_for_cwd_tail_first`] in `store`'s layout.
///
/// # Errors
///
/// Returns [`crate::SessionBusy`] when the newest session is held open by
/// another live instance.
pub fn open_latest_session_for_cwd_tail_first_in(
    store: &crate::SessionStore,
    cwd: &str,
    unix_style_paths: bool,
    target_turns: usize,
) -> Result<Option<TailFirstSessionOpen>, crate::SessionBusy> {
    // See `open_latest_session_for_cwd_in`: resolve/adopt the folder first.
    let _ = store.cwd_dir(cwd);
    let cur = hrdr_agent::normalize_cwd(cwd, cfg!(windows));
    let Some(meta) = crate::list_sessions_in(store, unix_style_paths)
        .into_iter()
        .find(|m| hrdr_agent::normalize_cwd(&m.cwd, cfg!(windows)) == cur)
    else {
        return Ok(None);
    };
    match Session::open_path_tail_first_in(store, &meta.path, unix_style_paths, target_turns) {
        Ok((session, lock, backfill)) => {
            if session.state.messages.len() > 1 {
                Ok(Some((meta.id, session, lock, backfill)))
            } else {
                // Not worth resuming — release the lock we just took.
                drop(lock);
                Ok(None)
            }
        }
        Err(crate::OpenError::Busy { pid, started }) => Err(crate::SessionBusy { pid, started }),
        Err(crate::OpenError::Load(_)) => Ok(None),
    }
}

/// Every saved session as a display string, newest first, each row tagged with
/// its cwd — the text fallback for frontends without the `/resume` picker
/// modal. Returns a friendly empty-state message when there are none.
///
/// Corrupt/unreadable sessions are shown with an `[error]` tag in place of
/// the name and cwd, so they are visible rather than silently skipped.
pub fn session_list_text(unix_style_paths: bool) -> String {
    session_list_text_in(&crate::SessionStore::at_default(), unix_style_paths)
}

/// [`session_list_text`] in `store`'s layout.
pub fn session_list_text_in(store: &crate::SessionStore, unix_style_paths: bool) -> String {
    let sessions = crate::list_sessions_in(store, unix_style_paths);
    if sessions.is_empty() {
        return format!(
            "no saved sessions in {}",
            hrdr_tools::display_path(store.root(), unix_style_paths)
        );
    }
    let mut s = String::from("saved sessions (newest first; resume by id or name):");
    let mut corrupt = 0;
    for m in sessions {
        if let Some(err) = &m.error {
            corrupt += 1;
            s.push_str(&format!("\n  {} — [unreadable: {err}]", m.id));
        } else {
            s.push_str(&format!(
                "\n  {} — {}  [{}]",
                m.id,
                m.name,
                hrdr_tools::display_path(std::path::Path::new(&m.cwd), unix_style_paths)
            ));
        }
    }
    if corrupt > 0 {
        s.push_str(&format!(
            "\n{corrupt} corrupt/unreadable session file(s) — /doctor for details"
        ));
    }
    s
}

/// Return diagnostic information about every corrupt/unreadable session file
/// found in the sessions directory. Used by `/doctor` to report session health.
pub fn session_diagnostics(unix_style_paths: bool) -> Vec<(String, String)> {
    session_diagnostics_in(&crate::SessionStore::at_default(), unix_style_paths)
}

/// [`session_diagnostics`] in `store`'s layout.
pub fn session_diagnostics_in(
    store: &crate::SessionStore,
    unix_style_paths: bool,
) -> Vec<(String, String)> {
    crate::list_sessions_in(store, unix_style_paths)
        .into_iter()
        .filter_map(|m| {
            m.error
                .map(|err| (hrdr_tools::display_path(&m.path, unix_style_paths), err))
        })
        .collect()
}

/// The lowercase haystack [`filter_sessions`] matches against: the
/// space-joined `"id name cwd"`, precomputed once per picker open.
pub fn session_haystack(m: &crate::SessionMeta) -> String {
    format!("{} {} {}", m.id, m.name, m.cwd).to_lowercase()
}

/// Case-insensitive fuzzy filter over precomputed session haystacks (built by
/// [`session_haystack`]): the query's characters must appear in order somewhere
/// within the haystack. Returns matching indices in input order (callers pass
/// [`crate::list_sessions`]'s newest-first list); an empty query matches
/// everything.
pub fn filter_sessions(haystacks: &[String], query: &str) -> Vec<usize> {
    hrdr_agent::fuzzy_filter(haystacks, query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SessionState,
        save_session,
    };
    use hrdr_agent::Message;

    /// A saveable state: one user message, named, rooted at `cwd`.
    fn state(name: &str, cwd: &str) -> SessionState {
        SessionState {
            name: name.to_string(),
            model: "local://model".parse().unwrap(),
            base_url: "http://x/v1".to_string(),
            cwd: cwd.to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        }
    }

    /// A session from before `cwd_slug` was re-keyed sits in a folder named by
    /// the old slug; startup auto-resume must not pick it up (resuming it would
    /// save into the new folder and split it), while one in the cwd's own
    /// folder still resumes, plain and tail-first.
    #[test]
    fn auto_resume_skips_a_session_in_a_stale_slug_folder() {
        hrdr_test_support::with_test_env(|tmp| {
            let cwd = tmp.path().join("p").to_string_lossy().into_owned();
            let mut st = state("old", &cwd);
            st.messages.push(Message::assistant("hello"));
            let saved = Session::new(st.clone()).save("old", true).unwrap();
            let stale_dir = crate::sessions_dir().join("p-0123456789abcdef");
            std::fs::create_dir_all(&stale_dir).unwrap();
            std::fs::rename(&saved, stale_dir.join("old.json")).unwrap();

            assert!(open_latest_session_for_cwd(&cwd, true).unwrap().is_none());
            assert!(
                open_latest_session_for_cwd_tail_first(&cwd, true, 1)
                    .unwrap()
                    .is_none()
            );

            st.name = "new".to_string();
            Session::new(st).save("new", true).unwrap();
            let (id, _, lock) = open_latest_session_for_cwd(&cwd, true).unwrap().unwrap();
            assert_eq!(id, "new");
            drop(lock);
            let (id, ..) = open_latest_session_for_cwd_tail_first(&cwd, true, 1)
                .unwrap()
                .unwrap();
            assert_eq!(id, "new");
        });
    }

    /// A legacy-named session folder (`<flatten>-<16 hex>`) is adopted when its
    /// cwd is resolved: startup auto-resume finds it, the list shows it, and the
    /// `cwd` marker is not listed as a session.
    #[test]
    fn a_legacy_named_session_folder_is_adopted_and_resumes() {
        hrdr_test_support::with_test_env(|tmp| {
            let cwd = tmp.path().join("p").to_string_lossy().into_owned();
            let old_flatten = cwd
                .trim()
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { '-' })
                .collect::<String>();
            let old_flatten = old_flatten
                .split('-')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase();
            let mut st = state("old", &cwd);
            st.messages.push(Message::assistant("hello"));
            let saved = Session::new(st).save("old", true).unwrap();
            let plain_dir = saved.parent().unwrap().to_path_buf();
            let legacy_dir = crate::sessions_dir().join(format!("{old_flatten}-0123456789abcdef"));
            std::fs::create_dir_all(&legacy_dir).unwrap();
            std::fs::rename(&saved, legacy_dir.join("old.json")).unwrap();
            std::fs::remove_dir_all(&plain_dir).unwrap();

            let (id, session, lock) = open_latest_session_for_cwd(&cwd, true)
                .unwrap()
                .expect("the legacy folder is adopted and resumes");
            assert_eq!(id, "old");
            assert_eq!(session.state.name, "old");
            drop(lock);
            assert!(!legacy_dir.exists(), "the legacy folder moved");
            assert!(plain_dir.join("old.json").is_file());
            let text = session_list_text(true);
            assert!(text.contains("old — old  ["), "{text}");
            assert!(
                !text.contains(".cwd"),
                "the marker is not a session row: {text}"
            );
            assert!(
                crate::list_sessions(true).iter().all(|m| m.error.is_none()),
                "no error rows"
            );
        });
    }

    /// `session_diagnostics` returns only the corrupt entries. Relocated here
    /// from the session test module (`hrdr-agent/src/session/tests.rs`) because
    /// it exercises `session_diagnostics`, which stays in hrdr-app.
    #[test]
    fn session_diagnostics_returns_only_corrupt_files() {
        hrdr_test_support::with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();

            Session::new(state("valid", &cwd))
                .save("valid", true)
                .unwrap();
            // Derive the session directory from a public path helper (the private
            // `session_dir` used before the move now lives in hrdr-agent).
            let dir = crate::session_file_path(&cwd, "valid")
                .parent()
                .unwrap()
                .to_path_buf();
            std::fs::write(dir.join("broken.json"), "{{{").unwrap();

            let diags = session_diagnostics(true);
            assert_eq!(diags.len(), 1);
            assert!(diags[0].0.ends_with("broken.json"), "path: {}", diags[0].0);
        });
    }

    #[test]
    fn session_path_labels_follow_style_without_changing_identity() {
        hrdr_test_support::with_test_env(|tmp| {
            for style in [true, false] {
                assert_eq!(
                    session_list_text(style),
                    format!(
                        "no saved sessions in {}",
                        hrdr_tools::display_path(&crate::sessions_dir(), style)
                    )
                );
            }
            let cwd = tmp
                .path()
                .join(r"literal\name")
                .to_string_lossy()
                .into_owned();
            Session::new(state("valid", &cwd))
                .save("valid", true)
                .unwrap();
            let path = crate::session_file_path(&cwd, "valid");
            let broken = path.parent().unwrap().join("broken.json");
            let json = r#"{"version":"C:\\reason\\unchanged"}"#;
            std::fs::write(&broken, json).unwrap();
            let reason = serde_json::from_str::<Session>(json)
                .unwrap_err()
                .to_string();
            assert!(reason.contains(r"\\reason"));
            for style in [true, false, true] {
                let raw = crate::list_sessions(style);
                let error = format!(
                    "parsing {}: {reason}",
                    hrdr_tools::display_path(&broken, style)
                );
                assert_eq!(
                    raw.iter()
                        .find(|m| m.error.is_some())
                        .unwrap()
                        .error
                        .as_deref(),
                    Some(error.as_str())
                );
                assert!(
                    session_list_text(style).contains(&format!("broken — [unreadable: {error}]"))
                );
                assert!(session_list_text(style).contains(&format!(
                    "valid — valid  [{}]",
                    hrdr_tools::display_path(std::path::Path::new(&cwd), style)
                )));
                assert_eq!(
                    session_diagnostics(style),
                    vec![(hrdr_tools::display_path(&broken, style), error.clone())]
                );
                let valid = raw.iter().find(|m| m.id == "valid").unwrap();
                assert_eq!(valid.cwd, cwd);
                assert_eq!(
                    session_haystack(valid),
                    format!("valid valid {cwd}").to_lowercase()
                );
            }
        });
    }

    /// System/assistant-only histories aren't worth persisting → no id, and
    /// (importantly) no file is written.
    #[test]
    fn save_session_skips_conversations_with_no_user_message() {
        assert!(
            save_session(&SessionState::default(), true)
                .unwrap()
                .is_none()
        );
        let assistant_only = SessionState {
            messages: vec![hrdr_agent::Message::assistant("hi there")],
            ..Default::default()
        };
        assert!(save_session(&assistant_only, true).unwrap().is_none());
    }

    #[test]
    fn filter_sessions_matches_id_name_and_cwd() {
        let meta = |id: &str, name: &str, cwd: &str| crate::SessionMeta {
            id: id.to_string(),
            name: name.to_string(),
            cwd: cwd.to_string(),
            updated: 0,
            model: None,
            path: std::path::PathBuf::new(),
            error: None,
        };
        let sessions = [
            meta("fix-auth", "Fix the auth bug", "/home/u/proj-a"),
            meta("tui-work", "TUI polish", "/home/u/proj-b"),
        ];
        let hay = sessions.iter().map(session_haystack).collect::<Vec<_>>();
        let hits = |q: &str| filter_sessions(&hay, q);
        // Empty query keeps everything in input (newest-first) order.
        assert_eq!(hits(""), vec![0, 1]);
        // Matches on id, name (case-insensitive), and cwd.
        assert_eq!(hits("auth"), vec![0]);
        assert_eq!(hits("POLISH"), vec![1]);
        assert_eq!(hits("proj-b"), vec![1]);
        // Fuzzy subsequence across the combined text.
        assert_eq!(hits("fx bug"), vec![0]);
        assert!(hits("zzz").is_empty());
    }
}
