use super::super::*;

/// Run `git` in `dir`. Returns `false` when git is not installed, so the
/// calling test can skip — the gate `hrdr-tools`' git tests use, in one helper
/// rather than a copy per test.
fn git(dir: &std::path::Path, args: &[&str]) -> bool {
    let out = match std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
    {
        Ok(out) => out,
        Err(_) => return false,
    };
    assert!(out.status.success(), "git {args:?}: {out:?}");
    true
}

/// A write slot is exclusive per working tree: a second writer in the same
/// tree is refused with the tree as the reason while the cap has room, and
/// writers in different trees both get through. Once the cap is full its
/// refusal comes first — the same tree and another tree alike.
#[test]
fn one_writer_per_tree_and_other_trees_admitted() {
    let slots = Arc::new(SubagentSlots::default());
    let tree_a = PathBuf::from("/tree-a");
    let tree_b = PathBuf::from("/tree-b");
    let key_a = slot_tree(&tree_a);
    let key_b = slot_tree(&tree_b);

    let w1 = slots
        .acquire(true, Some(2), &key_a)
        .expect("the first writer");
    let refusal = slots
        .acquire(true, Some(2), &key_a)
        .expect_err("a second writer in the same tree");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: tree_a.clone()
        }
    );

    let w2 = slots
        .acquire(true, Some(2), &key_b)
        .expect("another tree's writer is admitted");
    assert_eq!(slots.live(true), 2, "the total cap counts both trees");

    // The cap is full, so its refusal comes first even in a tree that is
    // already held — the busy-tree advice would name a worktree the cap
    // would refuse next.
    let refusal = slots
        .acquire(true, Some(2), &key_a)
        .expect_err("the cap holds in a held tree too");
    assert_eq!(refusal, SlotRefusal::Cap { live: 2, cap: 2 });

    // The tree is free but the cap counts every tree, so a third writer is
    // refused by the cap rather than by a busy tree.
    let refusal = slots
        .acquire(true, Some(2), &slot_tree(&PathBuf::from("/tree-c")))
        .expect_err("the cap holds across trees");
    assert_eq!(refusal, SlotRefusal::Cap { live: 2, cap: 2 });

    drop(w1);
    let w3 = slots
        .acquire(true, Some(2), &key_a)
        .expect("the tree came free");
    drop(w2);
    drop(w3);
    assert_eq!(slots.live(true), 0, "dropping frees every count");
}

/// A write-capable sub-agent scoped to a subdirectory is keyed to its git
/// worktree's root, so a writer at the root and one at `crates/foo` refuse
/// each other — they would both edit the same tree.
#[test]
fn a_subdirectory_of_a_repo_is_keyed_to_its_worktree_root() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    if !git(&repo, &["init", "-q"]) {
        return;
    }
    let root = hrdr_tools::canonicalize_nearest(&repo);
    let scoped = hrdr_tools::canonicalize_nearest(&repo.join("crates").join("foo"));
    std::fs::create_dir_all(&scoped).unwrap();

    let slots = Arc::new(SubagentSlots::default());
    let w_root = slots
        .acquire(true, Some(2), &slot_tree(&root))
        .expect("root writer");
    let refusal = slots
        .acquire(true, Some(2), &slot_tree(&scoped))
        .expect_err("the subdirectory is the same tree");
    assert_eq!(refusal, SlotRefusal::TreeBusy { tree: root.clone() });
    drop(w_root);
}

/// A linked worktree is another tree than its main checkout: both admit their
/// own writer, and its root (not the main repo's) is the key.
#[test]
fn a_linked_worktree_is_its_own_tree() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    if !git(&repo, &["init", "-q"]) {
        return;
    }
    git(
        &repo,
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let wt = dir.path().join("wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ],
    );
    let root = hrdr_tools::canonicalize_nearest(&repo);
    let wt_root = hrdr_tools::canonicalize_nearest(&wt);

    let slots = Arc::new(SubagentSlots::default());
    let w_repo = slots
        .acquire(true, Some(2), &slot_tree(&root))
        .expect("main checkout");
    let w_wt = slots
        .acquire(true, Some(2), &slot_tree(&wt_root))
        .expect("the linked worktree is another tree");
    assert_eq!(slots.live(true), 2);
    // The key of a cwd INSIDE the worktree is the worktree's root too — not
    // the cwd itself and not the main checkout's root. Without this the test
    // would not notice a walk that stopped finding the worktree's `.git`.
    let scoped = wt_root.join("crates").join("foo");
    std::fs::create_dir_all(&scoped).unwrap();
    assert_eq!(
        slot_tree(&scoped).root,
        wt_root,
        "a subdirectory of the worktree keys to the worktree's root"
    );
    drop(w_repo);
    drop(w_wt);
}

/// A linked worktree inside its main checkout is still a tree of its own:
/// both roots are git trees with different roots, so both writers run.
#[test]
fn a_linked_worktree_inside_its_main_checkout_is_admitted_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    if !git(&repo, &["init", "-q"]) {
        return;
    }
    git(
        &repo,
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let wt = repo.join("wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inside",
            wt.to_str().unwrap(),
        ],
    );
    let root = hrdr_tools::canonicalize_nearest(&repo);
    let wt_root = hrdr_tools::canonicalize_nearest(&wt);

    let slots = Arc::new(SubagentSlots::default());
    let w_main = slots
        .acquire(true, Some(2), &slot_tree(&root))
        .expect("the main checkout's writer");
    let w_wt = slots
        .acquire(true, Some(2), &slot_tree(&wt_root))
        .expect("the worktree inside the checkout is another tree");
    assert_eq!(slots.live(true), 2);
    drop(w_main);
    // The main checkout's writer back with its cwd in a folder beside the
    // worktree: the deeper root (the worktree) does not contain that cwd, so
    // it is admitted beside the worktree's writer too.
    let sibling = repo.join("sibling");
    std::fs::create_dir(&sibling).unwrap();
    let w_sibling = slots
        .acquire(
            true,
            Some(2),
            &slot_tree(&hrdr_tools::canonicalize_nearest(&sibling)),
        )
        .expect("the main writer in a folder beside the worktree");
    assert_eq!(slots.live(true), 2);
    drop(w_wt);
    drop(w_sibling);
}

/// A `.git` that appears inside a held tree while its writer runs: the new
/// root differs from the held one, but the deeper root contains the held run's
/// cwd, so the second writer in that cwd is still refused.
#[test]
fn a_git_that_appears_inside_a_held_tree_still_refuses_its_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().join("outer");
    let nested = outer.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    if !git(&outer, &["init", "-q"]) {
        return;
    }
    let outer_root = hrdr_tools::canonicalize_nearest(&outer);
    let nested_root = hrdr_tools::canonicalize_nearest(&nested);

    let slots = Arc::new(SubagentSlots::default());
    // A runs before the inner `.git` exists: its tree is the outer root and
    // its cwd the nested folder.
    let w_a = slots
        .acquire(true, Some(2), &slot_tree(&nested_root))
        .expect("the first writer");
    // The `.git` appears; B in the same cwd now keys to the nested root.
    if !git(&nested, &["init", "-q"]) {
        return;
    }
    let refusal = slots
        .acquire(true, Some(2), &slot_tree(&nested_root))
        .expect_err("the new root holds the held run's cwd");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: outer_root.clone()
        }
    );
    drop(w_a);
}

/// The mirror: a `.git` that goes away inside a held tree. B's key walks out
/// to the outer root, whose deeper half — the held nested root — contains B's
/// cwd, so the two are one tree from either side.
#[test]
fn a_git_that_vanishes_inside_a_held_tree_still_refuses_its_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().join("outer");
    let nested = outer.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    if !git(&outer, &["init", "-q"]) {
        return;
    }
    if !git(&nested, &["init", "-q"]) {
        return;
    }
    let nested_root = hrdr_tools::canonicalize_nearest(&nested);

    let slots = Arc::new(SubagentSlots::default());
    // A runs with the inner `.git` present: its tree is the nested root.
    let w_a = slots
        .acquire(true, Some(2), &slot_tree(&nested_root))
        .expect("the first writer");
    // The inner `.git` goes away; B in the same cwd now keys to the outer
    // root, which contains A's cwd below it.
    std::fs::remove_dir_all(nested.join(".git")).unwrap();
    let refusal = slots
        .acquire(true, Some(2), &slot_tree(&nested_root))
        .expect_err("the held nested run's cwd sits under the outer root");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: nested_root.clone()
        }
    );
    drop(w_a);
}

/// Outside git, the resolved cwd itself is the tree, so two sibling folders
/// are distinct trees and a subdirectory of the folder is the same tree.
#[test]
fn outside_git_the_cwd_itself_is_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = hrdr_tools::canonicalize_nearest(dir.path());
    let subdir = hrdr_tools::canonicalize_nearest(&dir.path().join("sub"));
    std::fs::create_dir(&subdir).unwrap();
    let sibling = tempfile::tempdir().unwrap();
    let sibling_root = hrdr_tools::canonicalize_nearest(sibling.path());

    let slots = Arc::new(SubagentSlots::default());
    let w1 = slots
        .acquire(true, Some(2), &slot_tree(&root))
        .expect("first writer");
    let refusal = slots
        .acquire(true, Some(2), &slot_tree(&subdir))
        .expect_err("the subdirectory keys to the cwd itself outside git");
    assert_eq!(refusal, SlotRefusal::TreeBusy { tree: root.clone() });
    let w2 = slots
        .acquire(true, Some(2), &slot_tree(&sibling_root))
        .expect("a sibling folder is a different tree");
    drop(w1);
    drop(w2);
}

/// Nested plain folders are one tree from either side: whichever folder the
/// second writer asks for, the holder's root is the tree in the way.
#[test]
fn nested_plain_folders_refuse_the_second_writer_both_ways_round() {
    let dir = tempfile::tempdir().unwrap();
    let outer = hrdr_tools::canonicalize_nearest(dir.path());
    let inner = hrdr_tools::canonicalize_nearest(&dir.path().join("inner"));
    std::fs::create_dir(&inner).unwrap();
    let key_outer = slot_tree(&outer);
    let key_inner = slot_tree(&inner);

    let slots = Arc::new(SubagentSlots::default());
    let w = slots
        .acquire(true, Some(2), &key_outer)
        .expect("the outer writer");
    let refusal = slots
        .acquire(true, Some(2), &key_inner)
        .expect_err("the inner folder is inside the outer tree");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: outer.clone()
        }
    );
    drop(w);

    let w = slots
        .acquire(true, Some(2), &key_inner)
        .expect("the inner writer");
    let refusal = slots
        .acquire(true, Some(2), &key_outer)
        .expect_err("the outer folder contains the inner tree");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: inner.clone()
        }
    );
    drop(w);
}

/// Two sibling folders touch nothing of each other, so both writers run.
#[test]
fn sibling_plain_folders_admit_both_writers() {
    let dir = tempfile::tempdir().unwrap();
    let one = hrdr_tools::canonicalize_nearest(&dir.path().join("one"));
    let two = hrdr_tools::canonicalize_nearest(&dir.path().join("two"));
    std::fs::create_dir(&one).unwrap();
    std::fs::create_dir(&two).unwrap();

    let slots = Arc::new(SubagentSlots::default());
    let w1 = slots
        .acquire(true, Some(2), &slot_tree(&one))
        .expect("the first sibling's writer");
    let w2 = slots
        .acquire(true, Some(2), &slot_tree(&two))
        .expect("a sibling folder is another tree");
    assert_eq!(slots.live(true), 2);
    drop(w1);
    drop(w2);
}

/// A plain folder contains a git tree rooted inside it, so a writer in either
/// could reach the other's files — both ways round refuse, each naming the
/// holder's root.
#[test]
fn a_plain_folder_containing_a_git_tree_refuses_both_ways_round() {
    let dir = tempfile::tempdir().unwrap();
    let plain = hrdr_tools::canonicalize_nearest(dir.path());
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    if !git(&repo, &["init", "-q"]) {
        return;
    }
    let repo_root = hrdr_tools::canonicalize_nearest(&repo);
    let key_plain = slot_tree(&plain);
    let key_repo = slot_tree(&repo_root);

    let slots = Arc::new(SubagentSlots::default());
    let w = slots
        .acquire(true, Some(2), &key_plain)
        .expect("the plain folder's writer");
    let refusal = slots
        .acquire(true, Some(2), &key_repo)
        .expect_err("the git tree sits inside the plain folder");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: plain.clone()
        }
    );
    drop(w);

    let w = slots
        .acquire(true, Some(2), &key_repo)
        .expect("the git tree's writer");
    let refusal = slots
        .acquire(true, Some(2), &key_plain)
        .expect_err("the plain folder contains the git tree");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: repo_root.clone()
        }
    );
    drop(w);
}

/// `Path::starts_with` compares whole path components: `/a/b` is not inside
/// `/a/bc`, so the two plain trees do not collide.
#[test]
fn path_prefix_lookalikes_do_not_collide() {
    let slots = Arc::new(SubagentSlots::default());
    let one = PathBuf::from("/a/b");
    let two = PathBuf::from("/a/bc");
    let w1 = slots
        .acquire(true, Some(2), &slot_tree(&one))
        .expect("the first folder's writer");
    let w2 = slots
        .acquire(true, Some(2), &slot_tree(&two))
        .expect("a name sharing a string prefix is another tree");
    assert_eq!(slots.live(true), 2);
    drop(w1);
    drop(w2);
}

/// The read-only pool only ever sees the total cap, in any tree.
#[test]
fn a_reader_is_keyed_only_by_its_cap() {
    let slots = Arc::new(SubagentSlots::default());
    let key_a = slot_tree(&PathBuf::from("/tree-a"));
    let key_b = slot_tree(&PathBuf::from("/tree-b"));
    let r1 = slots.acquire(false, Some(1), &key_a).expect("first reader");
    let refusal = slots.acquire(false, Some(1), &key_b).expect_err("cap");
    assert_eq!(refusal, SlotRefusal::Cap { live: 1, cap: 1 });
    drop(r1);
    slots
        .acquire(false, Some(1), &key_b)
        .expect("the freed slot is per capability, not per tree");
}

/// A reader is never refused a tree a writer holds — only the cap counts for
/// it, so a reader runs beside the tree's own writer.
#[test]
fn a_reader_is_admitted_into_a_tree_a_writer_holds() {
    let slots = Arc::new(SubagentSlots::default());
    let key = slot_tree(&PathBuf::from("/tree"));
    let w = slots
        .acquire(true, Some(1), &key)
        .expect("the tree's writer");
    let r = slots
        .acquire(false, Some(1), &key)
        .expect("a reader is admitted into the writer's tree");
    drop(w);
    drop(r);
    assert_eq!(slots.live(true), 0);
    assert_eq!(slots.live(false), 0);
}

/// A zero cap refuses outright, whether a tree is free or not.
#[test]
fn a_zero_cap_refuses_even_a_free_tree() {
    let slots = Arc::new(SubagentSlots::default());
    let key = slot_tree(&PathBuf::from("/tree"));
    let refusal = slots
        .acquire(true, Some(0), &key)
        .expect_err("zero admits no writer");
    assert_eq!(refusal, SlotRefusal::Cap { live: 0, cap: 0 });
    let refusal = slots
        .acquire(false, Some(0), &key)
        .expect_err("zero admits no reader");
    assert_eq!(refusal, SlotRefusal::Cap { live: 0, cap: 0 });
}

/// With no cap (`None`) both pools are unlimited: multiple readers and one
/// writer per tree run concurrently, and only the second writer in a held tree
/// is refused.
#[test]
fn an_unset_cap_admits_many_readers_and_one_writer_per_tree() {
    let slots = Arc::new(SubagentSlots::default());
    let tree_a = PathBuf::from("/tree-a");
    let tree_b = PathBuf::from("/tree-b");
    let key_a = slot_tree(&tree_a);
    let key_b = slot_tree(&tree_b);

    let r1 = slots.acquire(false, None, &key_a).expect("first reader");
    let r2 = slots
        .acquire(false, None, &key_a)
        .expect("a second reader in the same tree");
    let r3 = slots
        .acquire(false, None, &key_b)
        .expect("a reader in another tree");
    assert_eq!(slots.live(false), 3, "readers have no total cap");

    let w1 = slots.acquire(true, None, &key_a).expect("tree a's writer");
    let w2 = slots.acquire(true, None, &key_b).expect("tree b's writer");
    assert_eq!(slots.live(true), 2, "writers in distinct trees both run");

    let refusal = slots
        .acquire(true, None, &key_a)
        .expect_err("a second writer in the same tree");
    assert_eq!(
        refusal,
        SlotRefusal::TreeBusy {
            tree: tree_a.clone()
        }
    );

    drop(w1);
    let w3 = slots.acquire(true, None, &key_a).expect("tree a came free");
    drop(w2);
    drop(w3);
    drop(r1);
    drop(r2);
    drop(r3);
    assert_eq!(slots.live(true), 0, "dropping frees every count");
    assert_eq!(slots.live(false), 0, "dropping frees every count");
}

/// A slot survives a panicking sub-agent: the guard is dropped as its stack
/// unwinds, so the per-tree count and the cap don't leak a slot per crash.
#[test]
fn a_panicking_subagent_releases_its_slot() {
    let slots = Arc::new(SubagentSlots::default());
    let key = slot_tree(&PathBuf::from("/tree"));
    let held = Arc::clone(&slots);
    let key_for_panic = key.clone();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _slot = held
            .acquire(true, Some(1), &key_for_panic)
            .expect("acquired");
        panic!("sub-agent exploded");
    }));
    assert_eq!(slots.live(true), 0, "the slot came back");
    slots
        .acquire(true, Some(1), &key)
        .expect("and the tree can be taken again");
}
