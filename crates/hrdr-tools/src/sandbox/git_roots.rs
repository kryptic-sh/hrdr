//! The git metadata directories a write policy adds, found by walking up from
//! the working directory.

use std::path::{Path, PathBuf};

use crate::canonicalize_nearest;

/// Canonical starting path for repository-boundary walks, resolving relative
/// paths against the process cwd so ancestor traversal never stops at `""`.
fn canonical_walk_start(cwd: &Path) -> PathBuf {
    if cwd.is_absolute() {
        canonicalize_nearest(cwd)
    } else if let Ok(cur) = std::env::current_dir() {
        canonicalize_nearest(&cur.join(cwd))
    } else {
        canonicalize_nearest(cwd)
    }
}

/// Classification of the nearest `.git` entry at or above `cwd`.
enum NearestDotGit {
    /// `<dir>/.git` is a directory (normal checkout). `strict_ancestor` is
    /// true when `dir` is strictly above `cwd`, false when `dir` is `cwd`.
    Dir {
        dot_git: PathBuf,
        strict_ancestor: bool,
    },
    /// `<dir>/.git` is a regular file (linked worktree or submodule pointer).
    File {
        repo_root: PathBuf,
        dot_git: PathBuf,
    },
    /// `<dir>/.git` exists as a dangling symlink or special entry: marks a
    /// boundary neither helper may climb past.
    Other,
}

/// Find the nearest `.git` entry walking from `cwd` through its ancestors,
/// stopping at the first one encountered regardless of kind.
fn find_nearest_dot_git(cwd: &Path) -> Option<NearestDotGit> {
    let start = canonical_walk_start(cwd);
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        match std::fs::metadata(&dot_git) {
            Ok(meta) if meta.is_dir() => {
                return Some(NearestDotGit::Dir {
                    dot_git,
                    strict_ancestor: dir != start.as_path(),
                });
            }
            Ok(meta) if meta.is_file() => {
                return Some(NearestDotGit::File {
                    repo_root: dir.to_path_buf(),
                    dot_git,
                });
            }
            Ok(_) => return Some(NearestDotGit::Other),
            Err(_) => {
                // A dangling symlink or unreadable `.git` entry still marks a
                // boundary: stop rather than climbing past it.
                if std::fs::symlink_metadata(&dot_git).is_ok() {
                    return Some(NearestDotGit::Other);
                }
            }
        }
    }
    None
}

/// Extra writable roots a linked git worktree needs for git to work in it.
/// Walks `cwd` and its ancestors via [`find_nearest_dot_git`], stopping at the
/// first `.git` entry found. Empty when the nearest `.git` is a directory (a
/// normal checkout — either under `cwd` or handled by [`enclosing_git_dir`],
/// never walking past it into an enclosing worktree), when no `.git` exists in
/// any ancestor (not a repo), or when the `.git` file is malformed or lacks a
/// valid `commondir`.
///
/// In a linked worktree `<root>/.git` is a *file* pointing at
/// `<repo>/.git/worktrees/<name>/` (resolved relative to `<root>`, not `cwd`),
/// and git keeps nearly everything — objects, refs, reflogs, `packed-refs`,
/// config, hooks — in the **parent** repo's `.git`. So the grant is that whole
/// directory (and the worktree's private gitdir, normally inside it): what an
/// agent in a plain checkout already has, its `.git` being under its cwd.
/// Committing, tagging, stashing, fetching and git's own maintenance then work
/// as they would there, in either ref format. That includes moving the branch
/// the parent checkout is on, and writing the hooks and config
/// (`core.fsmonitor`, filters, `diff.external`, …) that the user's next git
/// command there runs, unconfined — accepted on purpose: isolating a worktree
/// from its parent served the removed sub-agent worktrees, not a worktree the
/// user made. The parent's working tree is not granted. `common` comes first,
/// so the gitdir — normally inside it — is deduped away rather than listed
/// twice.
pub(super) fn git_metadata_roots(cwd: &Path) -> Vec<PathBuf> {
    let Some(NearestDotGit::File { repo_root, dot_git }) = find_nearest_dot_git(cwd) else {
        return Vec::new();
    };
    // Malformed pointers fail closed to "no extras": worse ergonomics for a
    // broken worktree, never a wider boundary or climbing past this `.git`.
    let Ok(text) = std::fs::read_to_string(&dot_git) else {
        return Vec::new();
    };
    let Some(target) = text
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return Vec::new();
    };
    // A plain join, not `resolve_under`: the pointer resolves where git resolves
    // it, and git never expands `~` in a `gitdir:` or `commondir` pointer.
    let gitdir = canonicalize_nearest(&repo_root.join(target));
    if !gitdir.is_dir() {
        return Vec::new();
    }
    let Ok(commondir) = std::fs::read_to_string(gitdir.join("commondir")) else {
        return Vec::new();
    };
    let commondir = commondir.trim();
    if commondir.is_empty() {
        return Vec::new();
    }
    let common = canonicalize_nearest(&gitdir.join(commondir));
    if !common.is_dir() {
        return Vec::new();
    }
    vec![common, gitdir]
}

/// The `.git` directory of the repository `cwd` sits **inside**, when it is above
/// `cwd` rather than under it. Empty for a repo root (whose `.git` is already
/// covered by the cwd root) and for a directory in no repo at all.
///
/// Needed the moment a write agent's cwd can be *narrower* than the repository —
/// which `task`'s `cwd` argument introduced. Scope a write sub-agent to
/// `crates/foo` and the repo's `.git` is above its only writable root, so
/// `git add`/`commit` die on an EROFS deep inside git, about a path nobody
/// mentioned. Granting the metadata directory restores committing without
/// widening what the agent may *edit*: files outside its cwd stay read-only, which
/// is the entire point of scoping it.
///
/// Deliberately not the enclosing repo's whole worktree, and deliberately the
/// resolved `.git` — shares [`find_nearest_dot_git`] with
/// [`git_metadata_roots`], so a nested repo root, linked worktree `.git` file,
/// or dangling `.git` symlink stops the walk rather than climbing to an outer
/// checkout.
pub(super) fn enclosing_git_dir(cwd: &Path) -> Option<PathBuf> {
    match find_nearest_dot_git(cwd) {
        Some(NearestDotGit::Dir {
            dot_git,
            strict_ancestor: true,
        }) => Some(dot_git),
        _ => None,
    }
}
