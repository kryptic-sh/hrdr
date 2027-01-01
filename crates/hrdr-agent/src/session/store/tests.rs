use super::*;
use crate::paths::{
    CWD_SLUG_HASH_HEX_CHARS,
    CWD_SLUG_MAX_BYTES,
    cwd_slug,
};
use crate::session::{
    child_transcript_dir,
    journal_file,
    session_dir,
    session_file_path,
    session_transcript_path,
    sessions_dir,
    writer_start_lock_path,
};
use hrdr_test_support::with_test_env;

/// A store rooted at a temp directory lays every session file out under that
/// root, in the same per-cwd shape the default store uses.
#[test]
fn a_store_at_a_root_lays_out_every_session_file_under_that_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let cwd = "/home/me/proj";
    let dir = tmp.path().join(cwd_slug(cwd));

    assert_eq!(store.root(), tmp.path());
    assert_eq!(store.cwd_dir(cwd), dir);
    assert_eq!(
        store.session_json(cwd, "My Session"),
        dir.join("my-session.json")
    );
    assert_eq!(
        store.session_jsonl(cwd, "My Session"),
        dir.join("my-session.jsonl")
    );
    assert_eq!(
        store.journal(cwd, "My Session"),
        dir.join("my-session.rounds")
    );
    assert_eq!(
        store.subagent_dir(cwd, "My Session"),
        dir.join("subagents").join("my-session")
    );
    assert_eq!(store.writer_start_lock(cwd), dir.join(".writer-start.lock"));
    // Every one of them is under the root the store was given, not the local
    // sessions directory.
    for path in [
        store.cwd_dir(cwd),
        store.session_json(cwd, "My Session"),
        store.session_jsonl(cwd, "My Session"),
        store.journal(cwd, "My Session"),
        store.subagent_dir(cwd, "My Session"),
        store.writer_start_lock(cwd),
    ] {
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
    }
}

/// The default store is the sessions directory, and the still-free helpers are
/// its layout: one shape, spelled the same either way.
#[test]
fn default_store_paths_match_the_sessions_dir_layout() {
    // Both sides read `$XDG_DATA_HOME`, which other tests swap: derive them
    // under its lock so a swap cannot land between the two calls.
    with_test_env(|_| {
        let cwd = "/home/me/proj";
        let slug = cwd_slug(cwd);
        let root = sessions_dir();
        let dir = root.join(&slug);
        let store = SessionStore::at_default();

        assert_eq!(store.root(), root.as_path());
        assert_eq!(session_dir(cwd), dir);
        assert_eq!(
            session_file_path(cwd, "My Session"),
            dir.join("my-session.json")
        );
        assert_eq!(
            session_transcript_path(cwd, "My Session"),
            dir.join("my-session.jsonl")
        );
        assert_eq!(
            child_transcript_dir(cwd, "My Session"),
            dir.join("subagents").join("my-session")
        );
        assert_eq!(writer_start_lock_path(cwd), dir.join(".writer-start.lock"));
        assert_eq!(
            journal_file(&session_dir(cwd), "My Session"),
            dir.join("my-session.rounds")
        );
    });
}

/// A store slugs its cwds in the platform style it carries: a Windows node's
/// tree is laid out with the Windows slug on any host, and the plain store
/// keeps this host's style.
#[test]
fn a_store_slugs_cwds_for_the_platform_style_it_carries() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = r"C:\Users\Me\Proj";
    let windows_dir = tmp.path().join("c-users-me-proj-c798652c0c5c2beb");
    let unix_dir = tmp.path().join("c-users-me-proj-2eaf83d438752acd");

    let windows = SessionStore::new(tmp.path()).with_windows_slugs(true);
    assert_eq!(windows.cwd_dir(cwd), windows_dir);
    // Both spellings of the Windows path land in one folder.
    assert_eq!(windows.cwd_dir(r"c:\users\me\proj"), windows_dir);
    assert_eq!(
        windows.session_json(cwd, "My Session"),
        windows_dir.join("my-session.json")
    );

    let unix = SessionStore::new(tmp.path()).with_windows_slugs(false);
    assert_eq!(unix.cwd_dir(cwd), unix_dir);
    assert_eq!(
        unix.subagent_dir(cwd, "My Session"),
        unix_dir.join("subagents").join("my-session")
    );

    // The plain store keeps this host's style.
    let local_slug = if cfg!(windows) {
        "c-users-me-proj-c798652c0c5c2beb"
    } else {
        "c-users-me-proj-2eaf83d438752acd"
    };
    let local = SessionStore::new(tmp.path());
    assert_eq!(local.cwd_dir(cwd), tmp.path().join(local_slug));
}

fn store_state(cwd: &str, name: &str) -> crate::SessionState {
    crate::SessionState {
        name: name.to_string(),
        model: "local://model".parse().unwrap(),
        base_url: "http://x/v1".to_string(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        ..Default::default()
    }
}

/// Every session entry point takes the store it is given: saving, loading,
/// listing, resolving, locking and forking all stay under that root and leave
/// the default sessions directory untouched.
#[test]
fn store_entry_points_write_read_and_lock_under_the_given_root() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = "/home/me/proj";
        let default_store = SessionStore::at_default();

        let mut saved = crate::save_session_in(&store, &store_state(cwd, "Temp"), true)
            .unwrap()
            .expect("a saveable session");
        assert!(saved.first_save);
        // Release the mint's open-lock so the session can be opened here.
        drop(saved.open_lock.take());
        let path = store.session_json(cwd, &saved.id);
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
        assert!(
            !default_store.session_json(cwd, &saved.id).exists(),
            "the default sessions dir must not hold a store-rooted session"
        );
        assert!(!default_store.root().starts_with(tmp.path()));
        assert!(
            crate::list_sessions_in(&store, true)
                .iter()
                .any(|m| m.id == saved.id)
        );
        assert!(!crate::list_sessions(true).iter().any(|m| m.id == saved.id));
        assert_eq!(
            crate::resolve_session_in(&store, cwd, "Temp", true).map(|(id, _)| id),
            Some(saved.id.clone())
        );
        assert!(crate::resolve_session(cwd, "Temp", true).is_none());
        assert_eq!(
            crate::Session::load_in(&store, cwd, &saved.id, true)
                .unwrap()
                .state
                .name,
            "Temp"
        );

        // The open-lock and its listing live in the store's cwd directory.
        let (_, lock) = crate::Session::open_in(&store, cwd, &saved.id, true).unwrap();
        let lock_path = store.cwd_dir(cwd).join(format!(".{}.open.lock", saved.id));
        assert!(lock_path.exists());
        assert!(
            crate::list_live_session_locks_in(&store, cwd)
                .iter()
                .any(|lock| lock.session_id == saved.id)
        );
        assert!(
            crate::list_live_session_locks(cwd)
                .iter()
                .all(|lock| lock.session_id != saved.id)
        );
        let second = crate::acquire_session_lock_in(&store, cwd, &saved.id);
        assert!(second.is_err(), "the held lock must refuse a second holder");
        drop(lock);

        // Id minting reserves under the store's directory.
        let (next, reservation) = crate::unique_session_id_in(&store, cwd, "Temp");
        assert_eq!(next, "temp-2");
        assert!(store.cwd_dir(cwd).join(format!(".{next}.lock")).exists());
        drop(reservation);

        // Forking files the copy under the same root.
        let (fork_id, _, fork_lock) = crate::Session::fork_in(&store, cwd, &path, true).unwrap();
        assert!(store.session_json(cwd, &fork_id).starts_with(tmp.path()));
        drop(fork_lock);

        // A journal append lands beside the snapshot and replays on load.
        let journal_id = "journaled";
        crate::Session::new(store_state(cwd, "Journaled"))
            .save_in(&store, journal_id, true)
            .unwrap();
        crate::Session::append_journal_in(
            &store,
            cwd,
            journal_id,
            1,
            &crate::journal_anchor(&[crate::Message::user("hi")]),
            true,
            &[crate::Message::user("next")],
            true,
        )
        .unwrap();
        assert!(store.journal(cwd, journal_id).exists());
        assert_eq!(
            crate::Session::load_in(&store, cwd, journal_id, true)
                .unwrap()
                .state
                .messages
                .len(),
            2
        );
    });
}

/// A synthetic long cwd whose uncapped slug would exceed the filesystem's
/// per-component limit (`NAME_MAX`, 255 bytes), ending in `tail` so two of them
/// differ only well past the slug's cut.
fn long_cwd(tail: &str) -> String {
    let components = vec!["project-".repeat(7); 7].join("/");
    format!("/{}/{components}/x{tail}", "w".repeat(37))
}

/// A long cwd whose uncapped slug overflowed NAME_MAX still saves, lists,
/// resolves and loads through the store.
#[test]
fn a_long_cwd_round_trips_through_the_store() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = long_cwd("one");
        // The cwd really is long enough that the uncapped slug would overflow
        // NAME_MAX, and the cap really bit.
        let flattened = crate::paths::flatten_slug(&cwd);
        assert!(
            flattened.len() + 1 + CWD_SLUG_HASH_HEX_CHARS > 255,
            "the test cwd's uncapped slug still fits NAME_MAX"
        );
        assert!(flattened.len() > CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1);
        let slug = cwd_slug(&cwd);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);

        let mut saved = crate::save_session_in(&store, &store_state(&cwd, "Long"), true)
            .unwrap()
            .expect("a saveable session");
        assert!(saved.first_save);
        drop(saved.open_lock.take());
        let path = store.session_json(&cwd, &saved.id);
        assert!(path.exists(), "{path:?} was not written");
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
        let folder = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(
            folder.len() <= CWD_SLUG_MAX_BYTES,
            "session folder name is {} bytes: {folder}",
            folder.len()
        );
        assert!(
            crate::list_sessions_in(&store, true)
                .iter()
                .any(|m| m.id == saved.id)
        );
        assert_eq!(
            crate::resolve_session_in(&store, &cwd, "Long", true).map(|(id, _)| id),
            Some(saved.id.clone())
        );
        assert_eq!(
            crate::Session::load_in(&store, &cwd, &saved.id, true)
                .unwrap()
                .state
                .name,
            "Long"
        );
    });
}

/// Two different long cwds that share the slug's readable prefix keep their
/// session folders apart.
#[test]
fn two_long_cwds_get_distinct_session_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let a = long_cwd("one");
    let b = long_cwd("two");
    let a_dir = store.cwd_dir(&a);
    let b_dir = store.cwd_dir(&b);
    assert_ne!(a_dir, b_dir);
    for dir in [&a_dir, &b_dir] {
        let name = dir.file_name().unwrap().to_string_lossy();
        assert!(
            name.len() <= CWD_SLUG_MAX_BYTES,
            "folder name is {} bytes: {name}",
            name.len()
        );
    }
}

/// Retention sweeps only the root its store owns, leaving another root's
/// sessions alone.
#[test]
fn sweep_sessions_in_acts_only_on_the_given_root() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = "/home/me/proj";
        let old = crate::Session {
            version: 2,
            created: 1,
            updated: 1,
            state: store_state(cwd, "Old"),
        };
        old.save_in(&store, "old", true).unwrap();
        let default_old = crate::Session {
            version: 2,
            created: 1,
            updated: 1,
            state: store_state(cwd, "DefaultOld"),
        };
        default_old
            .save_in(&SessionStore::at_default(), "default-old", true)
            .unwrap();

        crate::sweep_sessions_in(&store, Some(1), None);

        assert!(store.cwd_dir(cwd).join("old.json.zst").exists());
        assert!(!store.cwd_dir(cwd).join("old.json").exists());
        assert!(
            SessionStore::at_default()
                .session_json(cwd, "default-old")
                .exists(),
            "a sweep of one store must not compress another root's sessions"
        );
    });
}
