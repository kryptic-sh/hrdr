/// The workspace map handed to a spawned sub-agent names the real
/// directories and the real cargo crate paths (that is the whole point — a
/// sub-agent that guesses `crates/keymap` for `crates/hjkl-keymap` burns a
/// run on empty greps), and it is hard-capped so it can never crowd out the
/// brief itself.
#[test]
fn workspace_map_names_dirs_and_crates_within_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for crate_dir in ["hjkl-keymap", "hjkl-vim"] {
        std::fs::create_dir_all(root.join("crates").join(crate_dir).join("src")).unwrap();
        std::fs::write(
            root.join("crates").join(crate_dir).join("Cargo.toml"),
            format!("[package]\nname = \"{crate_dir}\"\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();

    let policy = hrdr_tools::SandboxPolicy::unconfined();
    let map = crate::delegation::workspace_map(root, &policy).expect("a project has a layout");
    assert!(
        map.starts_with("Workspace layout (verified"),
        "labelled plainly: {map}"
    );
    assert!(
        map.contains("crates/") && map.contains("docs/"),
        "names the top-level dirs: {map}"
    );
    assert!(
        map.contains("crates/hjkl-keymap") && map.contains("crates/hjkl-vim"),
        "names the verified crate paths: {map}"
    );
    assert!(
        map.len() <= crate::delegation::WORKSPACE_MAP_MAX,
        "within the cap: {} bytes",
        map.len()
    );

    // A wide tree is elided, not shipped whole — the cap holds regardless.
    for n in 0..400 {
        std::fs::create_dir_all(root.join(format!("dir-{n:03}"))).unwrap();
    }
    let big = crate::delegation::workspace_map(root, &policy).unwrap();
    assert!(
        big.len() <= crate::delegation::WORKSPACE_MAP_MAX,
        "a wide tree is still capped: {} bytes",
        big.len()
    );
    assert!(
        big.contains("more top-level dir(s)"),
        "and says it elided some: {big}"
    );
    assert!(
        big.contains("crates/hjkl-keymap"),
        "the crate paths survive the elision: {big}"
    );

    // Nothing worth saying → no section at all.
    let empty = tempfile::tempdir().unwrap();
    assert!(crate::delegation::workspace_map(empty.path(), &policy).is_none());
}
