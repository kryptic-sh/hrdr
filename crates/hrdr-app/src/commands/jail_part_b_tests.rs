//! Jail Part B: jailed-session resume policy and `/export` symlink safety.

use super::*;

/// The jailed-resume decision table: interactive asks (default stay jailed);
/// non-interactive stays jailed unless a typed flag says otherwise.
#[test]
fn jailed_resume_decision_table() {
    use JailedResumeAction::{
        Ask,
        Proceed,
        StayJailed,
    };
    assert_eq!(jailed_resume_action(false, false, true, false), Proceed);
    assert_eq!(jailed_resume_action(true, true, true, false), Proceed);
    assert_eq!(jailed_resume_action(true, false, true, false), Ask);
    assert_eq!(jailed_resume_action(true, false, false, false), StayJailed);
    assert_eq!(jailed_resume_action(true, false, false, true), Proceed);
}

#[test]
fn export_refuses_a_dangling_symlink_and_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let msgs = vec![
        hrdr_agent::Message::user("hi"),
        hrdr_agent::Message::assistant("hello"),
    ];
    // Existing regular file: same clear refusal as before.
    let existing = dir.path().join("existing.md");
    std::fs::write(&existing, "keep").unwrap();
    let err = export_conversation(&msgs, dir.path(), "existing.md", true).unwrap_err();
    assert!(err.contains("refusing to overwrite existing file"), "{err}");
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep");
    // New file works.
    let (path, _) = export_conversation(&msgs, dir.path(), "new.md", true).unwrap();
    assert!(path.exists());
    // A dangling symlink planted in the folder must not be written through.
    let target = dir.path().join("target.md");
    let link = dir.path().join("link.md");
    if hrdr_test_support::symlink_or_skip(&target, &link) {
        let err = export_conversation(&msgs, dir.path(), "link.md", true).unwrap_err();
        assert!(err.contains("refusing to overwrite existing file"), "{err}");
        assert!(!target.exists(), "the symlink target must not be created");
    }
}
