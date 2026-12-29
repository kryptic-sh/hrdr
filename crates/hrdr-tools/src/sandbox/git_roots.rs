//! The git metadata directories a write policy adds, found by walking up from
//! the working directory.

use std::path::{
    Path,
    PathBuf,
};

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
    /// `<dir>/.git` is a regular file (a linked worktree pointer).
    File {
        repo_root: PathBuf,
        dot_git: PathBuf,
    },
    /// `<dir>/.git` exists as a dangling symlink or special entry: marks a
    /// boundary neither helper may climb past. `dir` is the entry's owner, so
    /// the tree identity a slot guard keys still names this tree.
    Other { dir: PathBuf },
}

/// Whether `<dir>/.git` is a symlink whose target lies outside `dir` — a
/// pointer leading out of its own repository is refused rather than followed.
fn dot_git_leads_out(dir: &Path, dot_git: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dot_git) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = std::fs::canonicalize(dot_git) else {
        return true; // dangling symlink: the boundary fallback below handles it
    };
    let Ok(base) = std::fs::canonicalize(dir) else {
        return true;
    };
    !target.starts_with(base)
}

/// Find the nearest `.git` entry walking from `cwd` through its ancestors,
/// stopping at the first one encountered regardless of kind.
fn find_nearest_dot_git(cwd: &Path) -> Option<NearestDotGit> {
    let start = canonical_walk_start(cwd);
    find_nearest_dot_git_in(&start, false)
}

/// [`find_nearest_dot_git`] for a starting path already validated and
/// canonicalized: walks its ancestors as given, without resolving the path
/// again, and stops at any ancestor whose `symlink_metadata` reports a symlink
/// so a swapped validated cwd cannot leak another repository's `.git`.
fn find_nearest_dot_git_resolved(resolved_cwd: &Path) -> Option<NearestDotGit> {
    find_nearest_dot_git_in(resolved_cwd, true)
}

fn find_nearest_dot_git_in(start: &Path, refuse_symlink_dirs: bool) -> Option<NearestDotGit> {
    if refuse_symlink_dirs
        && start.ancestors().any(|dir| {
            std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink())
        })
    {
        return None;
    }
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git_leads_out(dir, &dot_git) {
            return Some(NearestDotGit::Other {
                dir: dir.to_path_buf(),
            });
        }
        match std::fs::metadata(&dot_git) {
            Ok(meta) if meta.is_dir() => {
                return Some(NearestDotGit::Dir {
                    dot_git,
                    strict_ancestor: dir != start,
                });
            }
            Ok(meta) if meta.is_file() => {
                return Some(NearestDotGit::File {
                    repo_root: dir.to_path_buf(),
                    dot_git,
                });
            }
            Ok(_) => {
                return Some(NearestDotGit::Other {
                    dir: dir.to_path_buf(),
                });
            }
            Err(_) => {
                // A dangling symlink or unreadable `.git` entry still marks a
                // boundary: stop rather than climbing past it.
                if std::fs::symlink_metadata(&dot_git).is_ok() {
                    return Some(NearestDotGit::Other {
                        dir: dir.to_path_buf(),
                    });
                }
            }
        }
    }
    None
}

/// Extra writable roots a linked git worktree needs for git to work in it.
/// Walks `cwd` and its ancestors via [`find_nearest_dot_git`], stopping at the
/// first `.git` entry found. Empty when the nearest `.git` is a directory (a
/// normal checkout — either under `cwd` or handled by
/// [`enclosing_git_dir`], never walking past it into an enclosing worktree),
/// when no `.git` exists in any ancestor (not a repo), or when the `.git` file
/// does not describe a real worktree layout.
///
/// **The pointer is checked, not trusted:** a worktree pointer is accepted
/// only when its gitdir is a direct `<common>/worktrees/<name>` child, `common`
/// is a git directory (`HEAD`, `objects`, `refs`), and its back pointer names
/// this worktree's `.git` file; a crafted `.git` adds nothing.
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
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "test-only entry point: production calls git_metadata_roots_resolved (worktree_repair_notice uses find_nearest_dot_git directly)"
    )
)]
pub(super) fn git_metadata_roots(cwd: &Path) -> Vec<PathBuf> {
    git_metadata(cwd).0
}

/// [`git_metadata_roots`] for a cwd already validated and canonicalized: the
/// walk uses the path as given and never resolves it again.
pub(super) fn git_metadata_roots_resolved(resolved_cwd: &Path) -> Vec<PathBuf> {
    git_metadata_resolved(resolved_cwd).0
}

/// A worktree whose `.git` file has a stale back pointer, and the repository
/// git directory it points into.
struct StaleWorktree {
    worktree: PathBuf,
    common: PathBuf,
}

/// A notice for a moved worktree whose stale back pointer lost its git root.
pub(super) fn worktree_repair_notice(cwd: &Path) -> Option<String> {
    let (_, stale) = git_metadata(cwd);
    stale.map(|stale| {
        format!(
            "sandbox: the linked worktree at {} points to {}, whose gitdir back pointer names \
             another folder, so its git directory is not writable — if you moved this worktree, \
             run `git worktree repair` there",
            stale.worktree.display(),
            stale.common.display()
        )
    })
}

fn git_metadata(cwd: &Path) -> (Vec<PathBuf>, Option<StaleWorktree>) {
    git_metadata_from(find_nearest_dot_git(cwd))
}

fn git_metadata_resolved(resolved_cwd: &Path) -> (Vec<PathBuf>, Option<StaleWorktree>) {
    git_metadata_from(find_nearest_dot_git_resolved(resolved_cwd))
}

fn git_metadata_from(found: Option<NearestDotGit>) -> (Vec<PathBuf>, Option<StaleWorktree>) {
    let Some(NearestDotGit::File { repo_root, dot_git }) = found else {
        return (Vec::new(), None);
    };
    // Malformed pointers fail closed to "no extras": worse ergonomics for a
    // broken worktree, never a wider boundary or climbing past this `.git`.
    let Ok(text) = std::fs::read_to_string(&dot_git) else {
        return (Vec::new(), None);
    };
    let Some(target) = text
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return (Vec::new(), None);
    };
    // A plain join, not `resolve_under`: the pointer resolves where git resolves
    // it, and git never expands `~` in a `gitdir:` or `commondir` pointer.
    let gitdir = canonicalize_nearest(&repo_root.join(target));
    if !gitdir.is_dir() {
        return (Vec::new(), None);
    }
    let Ok(commondir) = std::fs::read_to_string(gitdir.join("commondir")) else {
        return (Vec::new(), None);
    };
    let commondir = commondir.trim();
    if commondir.is_empty() {
        return (Vec::new(), None);
    }
    let common = canonicalize_nearest(&gitdir.join(commondir));
    if !common.is_dir() {
        return (Vec::new(), None);
    }
    let worktrees = common.join("worktrees");
    if gitdir.parent() != Some(worktrees.as_path())
        || !common.join("HEAD").is_file()
        || !common.join("objects").is_dir()
        || !common.join("refs").is_dir()
    {
        return (Vec::new(), None);
    }
    if !worktree_back_pointer_matches(&gitdir, &dot_git) {
        return (
            Vec::new(),
            Some(StaleWorktree {
                worktree: repo_root,
                common,
            }),
        );
    }
    (vec![common, gitdir], None)
}

/// Whether the back pointer git writes in `<common>/worktrees/<name>/gitdir`
/// names `dot_git` (the worktree's `.git` file), resolved against the gitdir.
fn worktree_back_pointer_matches(gitdir: &Path, dot_git: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(gitdir.join("gitdir")) else {
        return false;
    };
    let Some(target) = text.lines().next().map(str::trim).filter(|t| !t.is_empty()) else {
        return false;
    };
    canonicalize_nearest(&gitdir.join(target)) == canonicalize_nearest(dot_git)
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
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "test-only entry point: production calls enclosing_git_dir_resolved (worktree_repair_notice uses find_nearest_dot_git directly)"
    )
)]
pub(super) fn enclosing_git_dir(cwd: &Path) -> Option<PathBuf> {
    enclosing_git_dir_from(find_nearest_dot_git(cwd))
}

/// [`enclosing_git_dir`] for a cwd already validated and canonicalized: the
/// walk uses the path as given and never resolves it again.
pub(super) fn enclosing_git_dir_resolved(resolved_cwd: &Path) -> Option<PathBuf> {
    enclosing_git_dir_from(find_nearest_dot_git_resolved(resolved_cwd))
}

/// The working tree that holds a cwd that is already validated and
/// canonicalized: the directory owning the nearest `.git` entry at or above it
/// — a normal checkout's root, or a linked worktree's root through its `.git`
/// file — or `None` when no `.git` exists in any ancestor, for which the
/// caller keys the cwd itself. `None` is also what `refuse_symlink_dirs`
/// returns: the walk does not start when any directory from the cwd upward is
/// a symlink, so a validated cwd swapped for a link never reaches another
/// repository's `.git`.
///
/// The identity is structural and never reads what a pointer names, so a stale
/// or malformed `.git` pointer can neither merge two trees (their roots are
/// different directories) nor split one (every subdirectory walks to the same
/// owner directory). Whether the pointer is *valid* decides what a worktree
/// may write, in `git_metadata_from`; it does not decide which tree it is.
pub fn git_tree_root_resolved(resolved_cwd: &Path) -> Option<PathBuf> {
    match find_nearest_dot_git_resolved(resolved_cwd) {
        Some(NearestDotGit::Dir { dot_git, .. }) => {
            dot_git.parent().map(std::path::Path::to_path_buf)
        }
        Some(NearestDotGit::File { repo_root, .. }) => Some(repo_root),
        Some(NearestDotGit::Other { dir }) => Some(dir),
        None => None,
    }
}

fn enclosing_git_dir_from(found: Option<NearestDotGit>) -> Option<PathBuf> {
    match found {
        Some(NearestDotGit::Dir {
            dot_git,
            strict_ancestor: true,
        }) => Some(dot_git),
        _ => None,
    }
}
