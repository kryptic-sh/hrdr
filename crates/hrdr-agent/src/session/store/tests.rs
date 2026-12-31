use super::*;
use crate::paths::cwd_slug;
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
