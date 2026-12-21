use super::super::*;

// ---- in_git_repo ----

#[test]
fn in_git_repo_detects_git_dir() {
    let dir = tempfile::tempdir().unwrap();
    // Without .git: not a git repo.
    assert!(!in_git_repo(dir.path()));
    // With .git directory: detected.
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    assert!(in_git_repo(dir.path()));
}

#[test]
fn in_git_repo_detected_via_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let subdir = dir.path().join("a").join("b");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    // A nested subdirectory should also be considered inside the repo.
    assert!(in_git_repo(&subdir));
}
