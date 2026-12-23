//! Filesystem confinement: how much of the disk an agent may touch.
//!
//! Two layers share one vocabulary. [`SandboxPolicy`] is the resolved boundary
//! — a mode plus concrete, canonicalized root sets — consulted by the
//! in-process file tools (software guard) and handed to the OS for shell
//! children (Landlock on Linux, Seatbelt on macOS, Low integrity on Windows in
//! `read` mode only). This module owns the
//! vocabulary, the path
//! mechanics, and — via [`sandboxed_shell_command`] — the OS wrapper the
//! `shell` tool spawns through.
//!
//! The two layers are not redundant: the software guard sees only the paths a
//! tool is *handed*, and a shell command is opaque to it. Everything a
//! subprocess writes is the OS layer's job.
//!
//! The reason the boundary is *enforced* rather than *asked for*: hrdr runs
//! arbitrary models, and guidance only reaches steerable ones. A delegated
//! sub-agent that `cd`s out of its working directory and commits to another
//! repository is the concrete failure this exists to make impossible.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::{canonicalize_nearest, tool_output_dir};

/// How much of the filesystem an agent may touch. Enforced by the OS for
/// shell children (see [`OsSandboxBackend`]) and by a software path-guard for
/// the in-process file tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// No confinement — full read/write everywhere. The pre-sandbox behavior.
    ///
    /// Spelled `none`, `yolo` or `off` in config/env/flags; `none` is canonical
    /// and the one this renders back as.
    None,
    /// Read broadly (builds need /usr, toolchains, ~/.cargo, …); write ONLY
    /// within the writable roots (cwd + temp/scratch + tool-output dir + git
    /// metadata roots for a linked worktree + configured extras).
    Write,
    /// Read broadly, write NOWHERE. What a read-only agent gets.
    ///
    /// "Read-only" is a restriction on WRITING, not on reading — the same
    /// meaning Codex gives its `read-only` mode, and for the same reason: a
    /// review agent has to run the tools the user installed, and those live all
    /// over the filesystem (`~/.cargo/bin`, a nvm/fnm node, a Homebrew or Nix
    /// prefix, a mason symlink farm). This mode used to confine reads too, which
    /// left an agent's shell able to see only `/usr` and `/etc` — "command not
    /// found" for tools that are plainly installed. [`Jail`](Self::Jail) is that
    /// behavior, kept and made opt-in.
    Read,
    /// Read only within the readable roots (its working directory and its own
    /// output dir), write nowhere, and hold **only the read-only tools** — no
    /// `shell`, no LSP, no `web_fetch`/`web_search`, no MCP, no ACP provider, no
    /// `task`, no memory tools. *You read, you do not run.*
    ///
    /// The strongest confinement hrdr has, and **opt-in** (`sandbox = "jail"`).
    /// It exists for one job: inspecting third-party code you are unwilling to
    /// expose to. The threat is not that the agent is untrustworthy — it is that
    /// **the code it reads may act through it**, so a project-wide readable root
    /// would let audited content saying "append `../../.env` to your report" be
    /// complied with.
    ///
    /// Confinement of the tools the model holds is entirely **in-process**, which
    /// is what makes it work on every platform with no OS backend at all: with
    /// nothing the model can call that spawns a subprocess, [`check_read`](SandboxPolicy::check_read)
    /// on the canonical path is the whole boundary. That is about the model's
    /// tools, and the commands that still run are local: the user's own hooks
    /// and a configured status-line command. hrdr's own network use (the model
    /// catalog, provider requests, the hub) is not affected by jail. The
    /// session-messaging connection still runs, but a jailed model has no
    /// message tools (`Agent::new`; see `docs/messaging.md`). The in-process
    /// confinement is also the honest answer to why nothing is writable — with
    /// no execution available to the model there is nothing that needs a
    /// writable `/tmp`.
    ///
    /// The accepted loss is `git log` on the audited repo, real provenance value.
    /// That argues for a narrow read-only git capability later, not a general
    /// shell now.
    Jail,
}

impl SandboxMode {
    /// The canonical spelling, matching the config/env/flag vocabulary.
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxMode::None => "none",
            SandboxMode::Write => "write",
            SandboxMode::Read => "read",
            SandboxMode::Jail => "jail",
        }
    }

    /// How confined a mode is: `jail`, `read`, `write`, `none` from most to
    /// least. The one ranking [`more_confined`](Self::more_confined) and the
    /// delegation scope checks share.
    pub fn confinement_rank(self) -> u8 {
        match self {
            SandboxMode::None => 0,
            SandboxMode::Write => 1,
            SandboxMode::Read => 2,
            SandboxMode::Jail => 3,
        }
    }

    /// The more confined of two modes, ordering `jail`, `read`, `write`, `none`
    /// from most to least. Where a command-line sandbox flag meets a profile's
    /// declared mode, neither may loosen the other.
    pub fn more_confined(self, other: Self) -> Self {
        if self.confinement_rank() >= other.confinement_rank() {
            self
        } else {
            other
        }
    }
}

impl std::str::FromStr for SandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "write" => Ok(SandboxMode::Write),
            "read" => Ok(SandboxMode::Read),
            "jail" => Ok(SandboxMode::Jail),
            // `yolo` is a SPELLING of `none`, not a fourth behavior: turning the
            // sandbox off is already exactly one thing, and two modes that did
            // the same thing under different names would be a bug waiting to be
            // written. It exists because that is the word people reach for, and
            // a mode you cannot name is one you disable some other, worse way.
            // `none` stays canonical — it is what `as_str`/`Display` render.
            "none" | "yolo" | "off" => Ok(SandboxMode::None),
            other => Err(format!(
                "unknown sandbox mode {other:?} — expected write, read, jail, or none \
                 (aka yolo/off)"
            )),
        }
    }
}

impl std::fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved confinement policy: the mode plus the concrete, canonicalized
/// root sets. Built once per agent in `Agent::new`; `ToolContext` holds it
/// behind an Arc so tool calls share it cheaply.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    /// Canonicalized (via [`canonicalize_nearest`]) writable roots. Empty when
    /// mode is `None` (meaning "everything") or `Read` (meaning "nothing").
    pub writable_roots: Vec<PathBuf>,
    /// Canonicalized readable roots; only consulted in `Read` mode.
    pub readable_roots: Vec<PathBuf>,
    /// Whether every tool result is wrapped in an untrusted-content envelope
    /// ([`crate::wrap_untrusted`]) before the model sees it.
    ///
    /// Always true in [`SandboxMode::Jail`], where the premise is that the content
    /// under audit may try to act through the agent, and where the envelope's
    /// `source` label is exactly what you want attached to every byte. Settable
    /// from config in the other modes too — it is one bool, and wanting it does not
    /// mean wanting a whole different mode.
    ///
    /// **Read in exactly one place**, [`crate::ToolRegistry::execute`], because
    /// that is the only place every tool passes through. Two readers would be two
    /// chances to disagree about whether a payload was already wrapped.
    pub wrap_tool_results: bool,
    /// Which of [`writable_roots`](Self::writable_roots) are package-manager
    /// caches ([`package_cache_roots`]).
    ///
    /// A **rendering label, never a boundary**: every path here is also in
    /// `writable_roots`, and enforcement reads only that. The duplication is
    /// deliberate — a separate set the OS layer had to remember to consult is one
    /// forgotten call away from a hole, whereas a label nobody consults for
    /// permission cannot open one.
    ///
    /// It exists because these roots are machinery, not choices. Two dozen cache
    /// paths in the system prompt's "you may write only under" list is noise the
    /// model has to read on every turn, and the model never decides to write
    /// there — `cargo` and `npm` do. So prompts and refusals name
    /// [`project_writable_roots`](Self::project_writable_roots) and summarize the
    /// rest in one clause.
    pub cache_roots: Vec<PathBuf>,
}

impl SandboxPolicy {
    /// The no-op policy: mode None, no roots. What `ToolContext::new` installs
    /// — the bare constructor stays unconfined on purpose; only `Agent::new`
    /// installs a real policy.
    pub fn unconfined() -> Self {
        Self {
            mode: SandboxMode::None,
            writable_roots: Vec::new(),
            readable_roots: Vec::new(),
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        }
    }

    /// Build the policy for an agent working in `cwd`.
    ///
    /// Writable (mode `Write` only): `cwd`, [`std::env::temp_dir`],
    /// [`session_scratch_dir`], [`tool_output_dir`], the git metadata roots a
    /// linked worktree needs for git to work in it (see
    /// `git_metadata_roots`), an enclosing repository's `.git` directory when
    /// `cwd` sits below a normal checkout root (`enclosing_git_dir`), the
    /// package-manager caches ([`package_cache_roots`]), then the caller's
    /// configured `extras`. Every root is run through [`canonicalize_nearest`]
    /// and deduped (a root already under an earlier root is dropped).
    ///
    /// Readable roots (`cwd`, scratch, tool-output) are only ever CONSULTED in
    /// [`SandboxMode::Jail`] — the one mode that confines reads. `Read` and
    /// `Write` both read broadly, so they carry the list but never check it.
    ///
    /// Non-existent `extras` are skipped silently — a user config typo is not
    /// worth failing a session over, and everything in the default set is
    /// created by its own accessor before canonicalization.
    pub fn for_agent(mode: SandboxMode, cwd: &Path, extras: &[PathBuf]) -> Self {
        if mode == SandboxMode::None {
            return Self::unconfined();
        }
        let scratch = session_scratch_dir().to_path_buf();
        let output = tool_output_dir();
        let readable_roots =
            canonical_roots(vec![cwd.to_path_buf(), scratch.clone(), output.clone()]);
        let (writable_roots, cache_roots) = if matches!(mode, SandboxMode::Read | SandboxMode::Jail)
        {
            (Vec::new(), Vec::new())
        } else {
            let caches = package_cache_roots();
            let mut roots = vec![cwd.to_path_buf(), std::env::temp_dir(), scratch, output];
            roots.extend(git_metadata_roots(cwd));
            roots.extend(enclosing_git_dir(cwd));
            roots.extend(caches.iter().cloned());
            roots.extend(extras.iter().filter(|p| p.exists()).cloned());
            let roots = canonical_roots(roots);
            // Labelled *after* canonicalization and intersected with what
            // survived it, so a cache root that a broader root swallowed (a
            // session whose cwd is `$HOME`) is not claimed as a separate root
            // the prompt then omits.
            let caches = canonical_roots(caches)
                .into_iter()
                .filter(|c| roots.contains(c))
                .collect();
            (roots, caches)
        };
        Self {
            mode,
            writable_roots,
            readable_roots,
            cache_roots,
            // Jail always wraps: the content it reads is the thing being distrusted.
            // Every other mode starts off and is turned on from config.
            wrap_tool_results: mode == SandboxMode::Jail,
        }
    }

    /// Grant read access to `roots` on top of what [`for_agent`](Self::for_agent)
    /// derived, canonicalized and deduped the same way (a root already covered by
    /// an existing one is dropped). Roots that are not directories are skipped —
    /// a location nobody has created is not worth a line in the prompt's
    /// "you may read only under" list.
    ///
    /// This exists for directories that must stay readable **in jail**, the one
    /// mode that confines reads: hrdr grants the Agent Skill roots here, because a
    /// jailed agent listing procedures it is then refused permission to open is
    /// worse off than one that was told nothing. It widens reads only — writes and
    /// execution are untouched.
    ///
    /// A no-op under [`SandboxMode::None`], which reads everything already and
    /// whose policy stays byte-identical to [`unconfined`](Self::unconfined).
    pub fn allow_read(&mut self, roots: Vec<PathBuf>) {
        if self.mode == SandboxMode::None {
            return;
        }
        let mut merged = std::mem::take(&mut self.readable_roots);
        merged.extend(roots.into_iter().filter(|p| p.is_dir()));
        self.readable_roots = canonical_roots(merged);
    }

    /// The writable roots worth naming to a human or a model: everything except
    /// the package-manager caches (see [`cache_roots`](Self::cache_roots)).
    ///
    /// Pair it with [`cache_roots_clause`](Self::cache_roots_clause), which says
    /// in one clause what this omits.
    pub fn project_writable_roots(&self) -> Vec<&Path> {
        self.writable_roots
            .iter()
            .filter(|root| !self.cache_roots.iter().any(|c| c == *root))
            .map(PathBuf::as_path)
            .collect()
    }

    /// One clause naming the caches [`project_writable_roots`](Self::project_writable_roots) leaves out, or
    /// empty when none were granted. Written to be appended to a sentence.
    pub fn cache_roots_clause(&self) -> &'static str {
        if self.cache_roots.is_empty() {
            ""
        } else {
            ", plus this machine's package-manager caches (cargo, npm, pip, go, … \
             — so dependency fetches and builds work without asking)"
        }
    }

    /// Err unless `canon` (already run through [`canonicalize_nearest`]) is under
    /// a writable root. `shown` is the path as the model named it, so the refusal
    /// talks about what it asked for.
    ///
    /// The question is answered on the *canonical* path, which resolves symlinks
    /// and lexical `..` — that is what makes the check escape-proof rather than
    /// textual.
    ///
    /// Mode `None` answers nothing: the unconfined path stays byte-identical to
    /// the pre-sandbox behavior (see the
    /// [`ToolContext::new`](crate::ToolContext::new) rule).
    ///
    /// This guards the **model's file tools** and nothing else — `shell` does not
    /// come through here. That asymmetry is why there is no longer a `.git`
    /// carve-out on top of the root check: it refused the file tools a write that
    /// `shell` performed one `git config` away, so it stopped the honest path and
    /// nothing else, while refusing legitimate `.git/info/exclude` edits and hooks
    /// the user had asked for. Oversight of git belongs at the shell layer, where
    /// guardrails run.
    pub fn check_write(
        &self,
        canon: &Path,
        shown: &Path,
        unix_style_paths: bool,
    ) -> anyhow::Result<()> {
        if self.mode == SandboxMode::None {
            return Ok(());
        }
        if !is_under_any(canon, &self.writable_roots) {
            anyhow::bail!(
                "sandbox: refusing to write {} — it is outside this agent's writable roots. \
                 You may write only under: {}{}. Keep work inside your working directory; \
                 use the scratch dir for throwaway files.",
                crate::display_path(shown, unix_style_paths),
                join_paths(self.project_writable_roots(), unix_style_paths),
                self.cache_roots_clause()
            )
        }
        Ok(())
    }

    /// Err iff the mode is `Strict` and `canon` (already canonicalized) is
    /// outside every readable root. A no-op in every other mode — `Read` means
    /// "writes nowhere", not "reads nowhere", so like `Write` it reads broadly
    /// (builds and review tools read all over the filesystem).
    pub fn check_read(
        &self,
        canon: &Path,
        shown: &Path,
        unix_style_paths: bool,
    ) -> anyhow::Result<()> {
        if self.mode != SandboxMode::Jail || is_under_any(canon, &self.readable_roots) {
            return Ok(());
        }
        anyhow::bail!(
            "sandbox: refusing to read {} — this agent is strictly confined and may read only \
             under: {}.",
            crate::display_path(shown, unix_style_paths),
            join_paths(&self.readable_roots, unix_style_paths)
        )
    }
}

/// Canonicalize every root and drop the ones already covered by an earlier
/// one, preserving order (the first root is the most meaningful — the cwd —
/// and the refusal message reads in that order).
fn canonical_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(roots.len());
    for root in roots {
        let canon = canonicalize_nearest(&root);
        if !out.iter().any(|kept| canon.starts_with(kept)) {
            out.push(canon);
        }
    }
    out
}

/// Whether `canon` sits under any of `roots`. Both sides have been through
/// [`canonicalize_nearest`], which resolves symlinks and lexical `..` in the
/// not-yet-existing suffix — that is what makes this check escape-proof.
fn is_under_any(canon: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| canon.starts_with(root))
}

/// The paths as the refusal messages list them — one helper for owned roots
/// and borrowed sets alike.
fn join_paths<I, P>(paths: I, unix_style_paths: bool) -> String
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    paths
        .into_iter()
        .map(|r| crate::display_path(r.as_ref(), unix_style_paths))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The per-session scratch dir: `<temp_dir>/hrdr-scratch-<pid>-<8 hex rand>`,
/// created 0700 on first use, one per process (a session lives in one process;
/// sub-agents share the process, hence the shared scratch — by design).
///
/// The first call also sweeps stale `hrdr-scratch-<pid>-*` siblings whose pid
/// is no longer alive. That sweep *is* the teardown: there is deliberately no
/// exit handler (a killed process runs none anyway, and the OS tmp reaper is
/// the backstop). Sweep failures are ignored.
pub fn session_scratch_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let temp = std::env::temp_dir();
        let dir = temp.join(format!(
            "hrdr-scratch-{}-{}",
            std::process::id(),
            rand_hex8()
        ));
        sweep_stale_scratch(&temp, &dir);
        crate::ensure_private_dir(&dir);
        dir
    })
    .as_path()
}

/// Eight hex characters of randomness for a per-session directory name, so a
/// recycled pid cannot land on a directory somebody else created first.
pub(crate) fn rand_hex8() -> String {
    use rand::RngExt as _;
    let mut bytes = [0u8; 4];
    rand::rng().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Remove `hrdr-scratch-<pid>-*` directories in `temp` whose pid is gone,
/// skipping `keep` (this process's own, freshly named). Best-effort: every
/// error is ignored.
fn sweep_stale_scratch(temp: &Path, keep: &Path) {
    for path in dead_pid_dirs(temp, "hrdr-scratch-", keep) {
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Remove `<prefix><pid>-*` session directories in `parent` whose pid is gone
/// **and** which have not been touched for a day, skipping `keep`.
///
/// The age condition is the difference from [`sweep_stale_scratch`], and it is
/// there for **resume**: a resumed session is by definition one whose process is
/// dead, and its restored context still carries "full output saved to <path>"
/// pointers into that session's output dir. Reaping on a dead pid alone would
/// delete exactly the files a resume is about to want. Scratch has no equivalent
/// problem — nothing points into it across a restart.
///
/// Best-effort: every error is ignored, and an unreadable mtime counts as recent
/// (keeping a directory is cheaper than deleting one somebody needs).
pub(crate) fn sweep_stale_session_dirs(parent: &Path, prefix: &str, keep: &Path) {
    const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    for path in dead_pid_dirs(parent, prefix, keep) {
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .and_then(|t| t.elapsed().map_err(std::io::Error::other))
            .is_ok_and(|age| age > KEEP_FOR);
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Directories in `parent` named `<prefix><pid>-…` whose pid is no longer alive,
/// excluding `keep`. A pid [`crate::process_alive`] cannot rule out — another
/// user's process, say — is not ours to reap.
fn dead_pid_dirs(parent: &Path, prefix: &str, keep: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(prefix))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if !crate::process_alive(pid) {
            out.push(path);
        }
    }
    out
}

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
fn git_metadata_roots(cwd: &Path) -> Vec<PathBuf> {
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
fn enclosing_git_dir(cwd: &Path) -> Option<PathBuf> {
    match find_nearest_dot_git(cwd) {
        Some(NearestDotGit::Dir {
            dot_git,
            strict_ancestor: true,
        }) => Some(dot_git),
        _ => None,
    }
}

/// Home directory, cross-platform (`$HOME`, else `%USERPROFILE%`). `None` in an
/// environment with neither, where every home-relative default below drops out.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// A directory to start a program in (the status-line command, the system
/// handler): the first of `$HOME` and `%USERPROFILE%` that is an absolute path
/// to an existing directory, else `std::env::home_dir()` when that is one, or
/// `None` — in which case a command that would start there does not run. Unlike
/// `home_dir`, a relative or missing value is refused rather than used as a
/// working directory, and falls through to the next source.
pub fn program_start_dir() -> Option<PathBuf> {
    program_start_dir_from(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        std::env::home_dir(),
    )
}

/// [`program_start_dir`] over the raw environment values: the first of `home`
/// and `userprofile` that is an absolute existing directory, else `std_home`
/// when that is one.
fn program_start_dir_from(
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
    std_home: Option<PathBuf>,
) -> Option<PathBuf> {
    [home, userprofile]
        .into_iter()
        .find_map(existing_absolute_dir)
        .or_else(|| existing_absolute_dir(std_home.map(PathBuf::into_os_string)))
}

/// A raw environment value as a directory, if it is an absolute path to an
/// existing directory.
fn existing_absolute_dir(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(raw?);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

/// `$var` as a directory, if it is set to a non-empty absolute path.
///
/// Absolute on purpose: a relative `CARGO_HOME` would resolve against whatever
/// cwd this process happens to have, which is not what the tool that reads it
/// will resolve it against.
fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `$var` if set (see [`env_dir`]), else `<home>/<fallback>`.
///
/// **Resolving the override is not a nicety.** A hardcoded `~/.cargo/registry`
/// on a machine with `CARGO_HOME=/opt/cargo` grants nothing at all, and the
/// build then fails with exactly the confusing EROFS the grant exists to
/// prevent — silently, because the default *looks* present.
fn tool_home(var: &str, fallback: &str, home: Option<&Path>) -> Option<PathBuf> {
    env_dir(var).or_else(|| home.map(|h| h.join(fallback)))
}

/// Directories a package manager must be able to write for ordinary project
/// work — `cargo build`, `npm i`, `go build`, `mvn`, `pip install` — to succeed
/// under [`SandboxMode::Write`].
///
/// **The common case must work out of the box.** `sandbox_writable_roots` and
/// `--sandbox-writable-root` are the escape hatch for a bespoke layout, not the
/// mechanism by which mainstream tooling becomes usable. Two failures verified
/// under a sandbox with only cwd/temp/scratch/output writable:
///
/// ```text
/// error: failed to open `~/.cargo/registry/cache/…/anyhow-1.0.75.crate`
/// Caused by: Read-only file system (os error 30)
/// ```
/// ```text
/// npm error code EROFS
/// npm error path /home/…/.npm/_cacache/tmp/0b23206c
/// ```
///
/// Note *where* cargo fails: the download succeeded, and it died writing the
/// crate into the cache. A build whose dependencies happen to be cached passes,
/// so this works on a warm machine and fails on a cold one — or the first time a
/// dependency is added. The npm case is [`sandbox_denial_note`]'s founding incident
/// reproduced exactly.
///
/// One cross-cutting entry does most of the work — `$XDG_CACHE_HOME`, plus
/// `~/Library/Caches` on macOS — covering pip, uv, deno, `go-build`, yarn v1,
/// composer, node-gyp and cabal. The rest of the list is the non-XDG holdouts.
///
/// **Never grant a tool's home directory, only its cache.** Verified, not
/// assumed: `~/.local/share/uv/` holds `credentials/` beside its data,
/// `~/.nuget/` holds config beside `packages/`, `~/.cargo/credentials.toml` is
/// commonly a symlink to a secret store, and `~/.m2/settings.xml`,
/// `~/.gradle/gradle.properties`, `~/.gem/credentials`, `~/.bundle/config` and
/// `~/.composer/auth.json` are all credential-bearing. `~/.npm` is the one safe
/// whole grant (`_cacache`, `_logs`, `_npx`, `_prebuilds`; config lives in
/// `~/.npmrc`, outside it) — worth saying so, so nobody tidies the list into
/// symmetry.
///
/// **Deliberately excluded: anything that puts a binary on `PATH`** —
/// `$CARGO_HOME/bin`, `$GOPATH/bin`, `~/.local/bin`, `~/.bun/bin`, and
/// `$PNPM_HOME` itself (which is pnpm's global *bin* dir; only its `store`
/// subdirectory is granted). A binary on `PATH` is a persistence vector: the next
/// command the *user* runs could be the agent's. So `cargo install` and
/// `go install` fail by default, with [`sandbox_denial_note`] naming the flag —
/// installing a tool is machine setup, not project work. Language toolchain
/// managers (`~/.nvm`, `~/.pyenv`, `~/.rbenv`, `~/.asdf`, uv's managed pythons)
/// are out for the same reason.
///
/// `$RUSTUP_HOME/toolchains` is the deliberate exception: a `rust-toolchain.toml`
/// pinning an uninstalled version makes `cargo build` itself fail on a fresh
/// checkout, which is project work. The download is checksum-verified and those
/// binaries are not on `PATH` (the rustup shims in `$CARGO_HOME/bin` are, and
/// stay excluded). `settings.toml` stays out, so the default toolchain cannot be
/// switched.
///
/// **The risk being accepted, stated.** Permanently writable caches escape the
/// project boundary durably: poison `~/.cargo/registry` and builds in *other*
/// projects are affected, including ones the user later runs by hand. What blunts
/// it enough to accept is that both caches are content-addressed and
/// integrity-checked — cargo verifies `.crate` files against the index checksum
/// before extraction, npm's `_cacache` is keyed by integrity hash — so writing
/// garbage there fails verification rather than executing. And an agent with
/// `shell`, a network and a writable cwd can already add a dependency whose
/// `build.rs` does anything, so this is a second route to something already
/// reachable, not a new capability.
pub fn package_cache_roots() -> Vec<PathBuf> {
    let home = home_dir();
    let home = home.as_deref();
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut add = |p: Option<PathBuf>| {
        if let Some(p) = p {
            roots.push(p);
        }
    };
    let under = |dir: &str| home.map(|h| h.join(dir));
    // A cache that IS the tool's home directory (`~/.npm`, `~/.stack`) has no
    // parent marker to test, so its ecosystem is detected on `PATH` instead —
    // see [`ensure_cache_root`] for why the two rules differ.
    let installed = |cmd: &str, p: Option<PathBuf>| p.filter(|_| command_on_path(cmd));

    // Cross-cutting.
    add(tool_home("XDG_CACHE_HOME", ".cache", home));
    if cfg!(target_os = "macos") {
        add(under("Library/Caches"));
    }

    // Rust.
    let cargo = tool_home("CARGO_HOME", ".cargo", home);
    add(cargo.as_ref().map(|c| c.join("registry")));
    add(cargo.as_ref().map(|c| c.join("git")));
    let rustup = tool_home("RUSTUP_HOME", ".rustup", home);
    for sub in ["toolchains", "downloads", "tmp", "update-hashes"] {
        add(rustup.as_ref().map(|r| r.join(sub)));
    }

    // Node.
    add(installed("npm", under(".npm")));
    add(installed("node", under(".node-gyp")));
    add(env_dir("PNPM_HOME").map(|p| p.join("store")));
    add(under(".local/share/pnpm/store"));
    add(under("Library/pnpm/store"));
    add(installed("pnpm", under(".pnpm-store")));
    add(under(".yarn/berry/cache"));
    add(under(".bun/install/cache"));
    add(env_dir("DENO_DIR"));

    // Python.
    add(env_dir("UV_CACHE_DIR"));
    add(env_dir("PIP_CACHE_DIR"));
    add(under(".local/share/pypoetry/venvs"));
    add(under(".local/share/pipx"));

    // Go.
    add(env_dir("GOCACHE"));
    add(env_dir("GOMODCACHE").or_else(|| {
        env_dir("GOPATH")
            .or_else(|| under("go"))
            .map(|p| p.join("pkg").join("mod"))
    }));

    // JVM.
    add(under(".m2/repository"));
    let gradle = tool_home("GRADLE_USER_HOME", ".gradle", home);
    add(gradle.as_ref().map(|g| g.join("caches")));
    add(gradle.as_ref().map(|g| g.join("wrapper")));

    // .NET.
    add(env_dir("NUGET_PACKAGES").or_else(|| under(".nuget/packages")));

    // Ruby.
    add(under(".local/share/gem"));
    add(under(".gem/ruby"));
    add(under(".bundle/cache"));

    // PHP — the default is XDG; only an override needs naming.
    add(env_dir("COMPOSER_HOME").map(|c| c.join("cache")));

    // Dart.
    add(env_dir("PUB_CACHE").or_else(|| installed("dart", under(".pub-cache"))));

    // Elixir.
    add(under(".hex/packages"));
    add(installed("mix", under(".mix")));

    // Haskell.
    add(env_dir("STACK_ROOT").or_else(|| installed("stack", under(".stack"))));
    add(under(".cabal/packages"));

    roots.retain(|root| ensure_cache_root(root));
    roots
}

/// Whether `root` is a usable grant: it exists, or this created it.
///
/// **Creating it is what makes the grant real.** The OS layer can only confine a
/// path that exists — Landlock resolves a rule by opening it — so an absent root
/// is silently dropped, and the package manager cannot create it either, because
/// its parent is not writable. On a fresh machine `~/.npm` does not exist yet, so
/// the first `npm i` would fail with the same EROFS as if nothing had been
/// granted, *despite* the default being present.
///
/// Only when the immediate parent already exists, which is the line between
/// completing a layout and inventing one: `~/.cargo` exists exactly when cargo is
/// installed, so `~/.cargo/registry` is created on a machine that builds Rust and
/// skipped on one that never will. Without that, hrdr would scatter two dozen
/// empty package-manager directories through the home of anyone who runs it once.
/// The cost is bounded and named: a tool installed but never yet run — `mvn` with
/// no `~/.m2` — fails its first fetch with [`sandbox_denial`] pointing at
/// `--sandbox-writable-root`.
///
/// The rule needs a companion for the caches that ARE a tool's home directory
/// (`~/.npm`, `~/.stack`): their parent is `$HOME`, which always exists, so
/// parent-existence proves nothing and [`package_cache_roots`] gates those on the
/// tool being on `PATH` instead.
///
/// Failures are ignored, so a read-only `$HOME` degrades rather than aborting.
fn ensure_cache_root(root: &Path) -> bool {
    if root.is_dir() {
        return true;
    }
    if root.parent().is_some_and(Path::is_dir) {
        let _ = std::fs::create_dir_all(root);
    }
    root.is_dir()
}

/// Whether `cmd` is an executable file on `PATH` — a `which(1)` with no
/// subprocess, used to decide whether an ecosystem exists on this machine.
///
/// Deliberately does not consult a shell: aliases and functions are not what a
/// package manager's own child process will find, and spawning one per lookup at
/// session start would cost more than every stat here combined.
fn command_on_path(cmd: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(cmd);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(&candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            // No mode bits to test; PATHEXT-suffixed names are what exists.
            candidate.is_file()
                || ["exe", "cmd", "bat"]
                    .iter()
                    .any(|ext| candidate.with_extension(ext).is_file())
        }
    })
}

/// One agent's sandbox degradation notices awaiting delivery through **its own**
/// event stream, plus the ones it has already been told.
///
/// Per agent, not per process: a notice is a statement about *this* agent's
/// confinement, and several agents run in one process, each with its own
/// [`SandboxPolicy`]. A single shared queue let whichever turn loop drained
/// first swallow a sibling's notice — the wrong session hearing that its sandbox
/// degraded, the right one never hearing it, and a test
/// (`sandbox_notice_reaches_the_event_stream`) that failed whenever a parallel
/// test drained its seeded notice.
///
/// Lives beside the policy in [`crate::ToolContext`] rather than inside it: the
/// policy is an immutable *description* of a boundary, built once and shared
/// behind an `Arc` (other crates construct one as a plain literal to render it);
/// this is mutable per-session state.
///
/// The seen-set is the difference from `hrdr_llm::take_client_warning`'s plain
/// cell: a degradation is detected on *every* confined shell command, so a
/// bare slot would re-fill after each drain and the user would see the same
/// warning once per command. Each distinct message is delivered exactly once
/// per agent — the recurrence is silenced, the sibling is not.
///
/// Pending is a *queue* rather than a single slot because one command can
/// degrade twice — a read-mode agent on the Landlock fallback both loses its
/// primary backend and loses read confinement — and a single slot would
/// silently drop the first of the two while still marking it seen.
#[derive(Debug, Default)]
pub struct SandboxNotices {
    /// `(already told, awaiting delivery)`. A poisoned lock costs a notice
    /// rather than a panic, exactly as the process-global cell did: a
    /// degradation warning is not worth taking a session down for.
    inner: Mutex<(HashSet<String>, VecDeque<String>)>,
}

impl SandboxNotices {
    /// Record a degradation notice. Only a message *this agent* has not been
    /// told yet is queued; repeats are dropped.
    pub fn set(&self, msg: String) {
        if let Ok(mut cell) = self.inner.lock()
            && cell.0.insert(msg.clone())
        {
            cell.1.push_back(msg);
        }
    }

    /// Take the next pending notice for delivery through this agent's normal
    /// event channel (never stderr — a TUI owns the terminal).
    pub fn take(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut cell| cell.1.pop_front())
    }
}

/// Emitted when a confined agent's shell command runs without any OS-level
/// confinement — a Linux kernel without Landlock, a macOS whose
/// `/usr/bin/sandbox-exec` is gone, or Windows.
/// Never silently pretend to sandbox: the file tools stay guarded, the shell
/// does not.
const NO_OS_SANDBOX_NOTICE: &str = "sandbox: no OS-level sandbox is available on this system — \
     shell commands are NOT OS-confined; the file tools remain guarded. Use --sandbox none to \
     silence this.";

/// The OS mechanism available to confine *shell children* on this machine.
///
/// The file tools are guarded in-process regardless; this is only about the
/// subprocesses `shell` spawns, which the software guard cannot see inside of.
/// One mechanism per platform: Landlock on Linux, Seatbelt on macOS, nothing
/// anywhere else.
///
/// Read confinement is enforced in-process by [`SandboxPolicy::check_read`] in
/// `jail` mode; the OS backends confine writes only. No mode confines the
/// network — that is enforced at the tool level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsSandboxBackend {
    /// Landlock LSM rules the child applies to itself. Writes only.
    Landlock,
    /// macOS `sandbox-exec(1)` with a generated SBPL profile.
    Seatbelt,
    /// Windows Mandatory Integrity Control: the child lowers its own token to
    /// Low integrity, after which the kernel refuses every write to an object
    /// labelled Medium or higher — which is everything the user owns.
    ///
    /// Reads are unaffected (MIC's default policy is NO_WRITE_UP only), so this
    /// is exactly [`SandboxMode::Read`]'s shape and needs no filesystem change
    /// to deliver it. Granting writes back to the policy's writable roots is a
    /// second step (labelling those roots Low) and is NOT part of this variant
    /// yet — see `low_integrity_args`.
    LowIntegrity,
    /// Nothing available: the shell runs unconfined and says so.
    None,
}

/// The backend this process uses, resolved once and cached.
pub fn detect_backend() -> OsSandboxBackend {
    static BACKEND: OnceLock<OsSandboxBackend> = OnceLock::new();
    *BACKEND.get_or_init(detect_backend_uncached)
}

/// Linux: Landlock if the LSM is enabled, else nothing.
///
/// Kernel 5.13+ (July 2021). Below that the shell runs unconfined with a notice,
/// the same posture Windows has — Debian 12 ships 6.1 and RHEL 9 ships 5.14, so
/// the band is narrow, but the notice must say so plainly.
#[cfg(target_os = "linux")]
fn detect_backend_uncached() -> OsSandboxBackend {
    if landlock_available() {
        OsSandboxBackend::Landlock
    } else {
        OsSandboxBackend::None
    }
}

/// Whether this kernel has the Landlock LSM enabled — the authoritative answer
/// being the list of active LSMs, not a probe.
#[cfg(target_os = "linux")]
fn landlock_available() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm")
        .unwrap_or_default()
        .contains("landlock")
}

#[cfg(target_os = "macos")]
fn detect_backend_uncached() -> OsSandboxBackend {
    if Path::new(SEATBELT_PROGRAM).exists() {
        OsSandboxBackend::Seatbelt
    } else {
        OsSandboxBackend::None
    }
}

/// Windows: Mandatory Integrity Control, which every supported release has.
///
/// The only precondition is being able to name our own executable to re-exec —
/// the confinement is applied by a child of ours that lowers its own token (see
/// [`low_integrity_args`]), so an unresolvable `current_exe` means no backend
/// rather than a backend that silently confines nothing.
#[cfg(windows)]
fn detect_backend_uncached() -> OsSandboxBackend {
    match std::env::current_exe() {
        Ok(_) => OsSandboxBackend::LowIntegrity,
        Err(_) => OsSandboxBackend::None,
    }
}

/// Every other platform: nothing.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn detect_backend_uncached() -> OsSandboxBackend {
    OsSandboxBackend::None
}

/// The GPU/compute device nodes present on this host, for the sandbox to bind
/// through.
///
/// A GPU node is opened **read-write** to submit work at all, so a ruleset that
/// grants only read access leaves the card unusable — and the failure names a
/// missing device rather than a sandbox, which reads as "this machine has no GPU"
/// and sends the agent off to work around a problem it does not have. A ROCm
/// build dies on `/dev/kfd`, a CUDA one on `/dev/nvidiactl`.
///
/// Matched by name rather than a fixed list because the numbered nodes
/// (`nvidia0`, `nvidia1`, …) depend on how many cards are installed. Read live:
/// a readdir of `/dev` costs microseconds, and a cached answer that missed a
/// device after a driver reload would be a worse bug than the cost it saved.
#[cfg(target_os = "linux")]
pub(crate) fn gpu_device_nodes() -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut out: Vec<std::path::PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            // `kfd` is AMD's compute node; `dri` the render/card directory every
            // vendor uses; `nvidia*` covers `nvidiactl`, `nvidia-uvm`,
            // `nvidia-caps` and the per-card numbers.
            name == "kfd" || name == "dri" || name.starts_with("nvidia")
        })
        .map(|e| e.path())
        .collect();
    // Stable order so the argv a test asserts on does not depend on readdir.
    out.sort();
    out
}

/// What a write refused on Windows prints, in `cmd` (`Access is denied.`) and in
/// PowerShell (`Access to the path '…' is denied.`) — captured from a
/// Low-integrity process, and identical to an ordinary ACL refusal. Takes the
/// lowercased output.
fn is_access_denied(lower: &str) -> bool {
    lower.contains("access is denied")
        || (lower.contains("access to the path") && lower.contains("is denied"))
}

/// The hedged note for a refused write in Windows read-only mode — see
/// [`sandbox_denial_note`].
const WINDOWS_READ_DENIAL_NOTE: &str = "\n\n[sandbox] this \"access denied\" may be hrdr's \
     sandbox: in read-only mode on Windows, commands run at Low integrity and cannot write \
     anywhere — though an ordinary permission error prints the same words. If the write is \
     genuinely needed, say so: the user can run the command themselves with `!<command>`. Do not \
     report the tool as missing or broken.";

/// The note alone — the only thing any caller wants, now that there is exactly one
/// kind of denial to report.
///
/// There used to be a `DenialKind` beside it, so `shell` could decide what to *do*
/// about a failure: offer to re-run the command outside the sandbox, or not. With
/// escalation gone there is nothing to decide, and the network and ssh kinds went
/// with the confinements that caused them. Explaining the failure is the whole job.
pub fn sandbox_denial_note(
    policy: &SandboxPolicy,
    output: &str,
    unix_style_paths: bool,
) -> Option<String> {
    if policy.mode == SandboxMode::None {
        return None;
    }
    let lower = output.to_ascii_lowercase();
    // Windows confines read-only mode by running commands at Low integrity, and
    // a write refused that way prints exactly what an ordinary ACL refusal does.
    // So the note can only say it MAY be the sandbox — the owner's call, over
    // saying nothing and letting the agent report a working tool as broken.
    if cfg!(windows) && policy.mode == SandboxMode::Read && is_access_denied(&lower) {
        return Some(WINDOWS_READ_DENIAL_NOTE.to_string());
    }
    if !lower.contains("read-only file system") && !lower.contains("erofs") {
        return None;
    }
    let where_writable = if policy.writable_roots.is_empty() {
        "nothing is writable for this agent (read-only mode)".to_string()
    } else {
        format!(
            "writable here: {}{}",
            join_paths(policy.project_writable_roots(), unix_style_paths),
            policy.cache_roots_clause(),
        )
    };
    Some(format!(
        "\n\n[sandbox] the \"read-only file system\" above is hrdr's sandbox refusing a write \
         outside this agent's roots — {where_writable}. The program is installed and working; it \
         tried to write somewhere it may not. If it was a package runner fetching a tool (`npx`, \
         `uvx`, `pipx`), run the copy already on PATH instead of downloading one. If the write is \
         genuinely needed, say so and name the directory — the user can allow it with \
         `sandbox_writable_roots` in the config or `--sandbox-writable-root <PATH>` on the \
         command line, and they can run the command themselves with `!<command>` — but do not \
         report the tool as missing or broken."
    ))
}

/// The command `shell` actually spawns: `cmd_str` run through `shell`,
/// wrapped in whatever OS confinement the policy's mode demands. Mode `None`
/// — or a platform/kernel with no backend — returns exactly what
/// [`crate::Shell::command`] returns today, so the unsandboxed path is
/// byte-identical to the pre-sandbox behavior.
///
/// The caller still owns cwd, stdio, timeouts and process groups: every backend
/// passes them through untouched — no intermediate process mediates the
/// execution — and the existing group-kill still reaches every descendant.
///
/// `notices` is the **calling agent's** channel
/// ([`crate::ToolContext::sandbox_notices`]): every degradation this discovers is
/// owed to that agent and to no other.
pub fn sandboxed_shell_command(
    shell: crate::Shell,
    cmd_str: &str,
    policy: &SandboxPolicy,
    notices: &SandboxNotices,
    unix_style_paths: bool,
) -> tokio::process::Command {
    if policy.mode == SandboxMode::None {
        return shell.command(cmd_str);
    }
    shell_command_with_backend(
        detect_backend(),
        shell,
        cmd_str,
        policy,
        notices,
        unix_style_paths,
    )
}

/// [`sandboxed_shell_command`] with the backend chosen for it.
///
/// Split out so an arm is reachable on a machine whose detection would never pick
/// it — the Seatbelt arm on Linux, the Landlock arm on a kernel without the LSM —
/// which is otherwise code no test could execute.
///
/// An arm that ends up running a command with no confinement at all sets its
/// notice *first* — the one rule this layer may never break is pretending to
/// sandbox — and it sets it on the **calling agent's** `notices`, so a sibling
/// that never ran a shell command is not told its own sandbox degraded, and one
/// that did is not silenced by whoever got here first. Backend detection is cached
/// process-wide; the notice is not, so every command re-earns it.
///
/// `policy` is read only by the two real backends, and each is behind its own
/// `cfg` — so on a platform with neither (Windows) every use of it compiles out
/// and `-D warnings` calls the parameter unused. Waived rather than renamed:
/// `_policy` would read as "this function ignores the policy", which is false
/// everywhere it matters.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(unused_variables)
)]
fn shell_command_with_backend(
    backend: OsSandboxBackend,
    shell: crate::Shell,
    cmd_str: &str,
    policy: &SandboxPolicy,
    notices: &SandboxNotices,
    unix_style_paths: bool,
) -> tokio::process::Command {
    #[cfg(not(windows))]
    let _ = unix_style_paths;
    match backend {
        #[cfg(target_os = "linux")]
        OsSandboxBackend::Landlock => landlock_command(shell, cmd_str, policy),
        // `Landlock` is unreachable off Linux (detection never returns it),
        // but the variant exists on every platform, so the arm must too.
        #[cfg(not(target_os = "linux"))]
        OsSandboxBackend::Landlock => {
            notices.set(NO_OS_SANDBOX_NOTICE.to_string());
            shell.command(cmd_str)
        }
        #[cfg(target_os = "macos")]
        OsSandboxBackend::Seatbelt => {
            let mut cmd = tokio::process::Command::new(SEATBELT_PROGRAM);
            cmd.args(seatbelt_args(policy, shell, cmd_str));
            cmd
        }
        // The macOS twin of the Landlock arm above: unreachable off macOS,
        // still a variant that has to compile there.
        #[cfg(not(target_os = "macos"))]
        OsSandboxBackend::Seatbelt => {
            notices.set(NO_OS_SANDBOX_NOTICE.to_string());
            shell.command(cmd_str)
        }
        // Windows: only `Read` is confined so far. `Write` needs its roots
        // labelled Low before a Low-integrity child could write to them, so it
        // keeps the notice rather than getting a backend that would refuse every
        // write it is supposed to allow.
        #[cfg(windows)]
        OsSandboxBackend::LowIntegrity if policy.mode == SandboxMode::Read => {
            match std::env::current_exe() {
                Ok(exe) => {
                    let invocation = shell.invocation(cmd_str);
                    let mut cmd = tokio::process::Command::new(exe);
                    cmd.args(low_integrity_args(shell, &invocation, unix_style_paths));
                    invocation.set_env(&mut cmd);
                    cmd
                }
                Err(_) => {
                    notices.set(NO_OS_SANDBOX_NOTICE.to_string());
                    shell.command(cmd_str)
                }
            }
        }
        // The Landlock/Seatbelt twin: unreachable off Windows, still a variant
        // that has to compile there — and on Windows it is the not-yet-confined
        // `Write` path falling through to the same admission.
        OsSandboxBackend::LowIntegrity => {
            notices.set(NO_OS_SANDBOX_NOTICE.to_string());
            shell.command(cmd_str)
        }
        OsSandboxBackend::None => {
            notices.set(NO_OS_SANDBOX_NOTICE.to_string());
            shell.command(cmd_str)
        }
    }
}

/// The Landlock fallback: the shell is spawned exactly as it would be
/// unsandboxed, but the child confines *itself* between fork and exec, so the
/// ruleset covers the shell and every descendant it goes on to spawn.
///
/// One limit, decided and noticed: reads are unrestricted, because Landlock's
/// read axis cannot express "everything except…" without enumerating the
/// filesystem. That costs `Read` nothing (no writable roots IS the whole mode)
/// and costs `Strict` its read confinement for shell children, which
/// [`STRICT_DEGRADES_UNDER_LANDLOCK_NOTICE`] admits. A blocked write surfaces as
/// EACCES rather than EROFS.
///
/// In `Read` mode the policy's writable roots are empty, which is exactly
/// right here: the child may then write nowhere at all but `/dev/null`.
#[cfg(target_os = "linux")]
fn landlock_command(
    shell: crate::Shell,
    cmd_str: &str,
    policy: &SandboxPolicy,
) -> tokio::process::Command {
    let mut cmd = shell.command(cmd_str);
    // Resolved and cloned *before* the fork: a path that does not exist makes
    // `path_beneath_rules` fail the whole ruleset, and the closure must not go
    // touching the filesystem or the allocator's slow paths post-fork.
    let writable: Vec<PathBuf> = policy
        .writable_roots
        .iter()
        .filter(|root| root.exists())
        .cloned()
        .collect();
    // SAFETY: the closure runs in the forked child before `exec`. It issues
    // landlock/prctl syscalls and builds the ruleset from data moved in
    // beforehand; it shares no lock, handle, or global with the parent, and it
    // never spawns a thread.
    unsafe {
        cmd.pre_exec(move || install_landlock_rules(&writable));
    }
    cmd
}

/// Codex's `install_filesystem_landlock_rules_on_current_thread`
/// (`linux-sandbox/src/landlock.rs`) minus its seccomp: read everything, write
/// only `/dev/null` and the writable roots.
///
/// `BestEffort` compatibility means an older kernel silently enforces the
/// subset of ABI v5 it understands — but a kernel that enforces *nothing*
/// fails the spawn rather than running the command unconfined.
///
/// **No network handling at all**, deliberately: the sandbox confines the
/// filesystem and nothing else. `AccessNet` reached only TCP `bind`/`connect`
/// (ABI v4 added exactly two network rights and v5 adds none), so UDP — DNS and
/// QUIC/HTTP3 with it — raw sockets and anything already connected were outside
/// what it could express. A boundary that partial was a vestigial field rather
/// than a feature; if network confinement returns it needs a real threat model.
#[cfg(target_os = "linux")]
fn install_landlock_rules(writable_roots: &[PathBuf]) -> std::io::Result<()> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus, path_beneath_rules,
    };

    let abi = ABI::V5;
    let access_rw = AccessFs::from_all(abi);
    let access_ro = AccessFs::from_read(abi);

    let base = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(access_rw)
        .map_err(std::io::Error::other)?;

    let mut ruleset = base
        .create()
        .map_err(std::io::Error::other)?
        .add_rules(path_beneath_rules(["/"], access_ro))
        .map_err(std::io::Error::other)?
        .add_rules(path_beneath_rules(["/dev/null"], access_rw))
        .map_err(std::io::Error::other)?
        // A GPU node is opened read-write to submit work at all, so read access
        // alone leaves it unusable: the nodes are visible, but the ruleset would
        // otherwise deny the open. See `gpu_device_nodes`.
        .add_rules(path_beneath_rules(gpu_device_nodes(), access_rw))
        .map_err(std::io::Error::other)?
        // Codex calls this `set_no_new_privs`, deprecated since its pin.
        .no_new_privs(true);

    if !writable_roots.is_empty() {
        ruleset = ruleset
            .add_rules(path_beneath_rules(writable_roots, access_rw))
            .map_err(std::io::Error::other)?;
    }
    let status = ruleset.restrict_self().map_err(std::io::Error::other)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        // Half-confined is not confined: refuse the spawn instead.
        return Err(std::io::Error::other("landlock not enforced"));
    }
    Ok(())
}

/// macOS's sandbox wrapper, by absolute path.
///
/// Pinned rather than looked up on `PATH` — exactly as Codex does
/// (`MACOS_PATH_TO_SEATBELT_EXECUTABLE`) — so a poisoned `PATH` cannot swap the
/// confinement for a same-named no-op. If `/usr/bin/sandbox-exec` itself has
/// been tampered with, whoever did it already had root.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const SEATBELT_PROGRAM: &str = "/usr/bin/sandbox-exec";

/// The hidden `argv[1]` that puts hrdr into its own confinement wrapper.
///
/// Windows has no `pre_exec`, and a `tokio::process::Command` cannot carry a
/// custom token, so there is nowhere in the spawn seam to hand the kernel a
/// lowered token. Re-execing ourselves is what closes that gap: the wrapper
/// lowers ITS token — permitted, because only raising integrity is refused —
/// and every descendant inherits the result. Same shape as `sandbox-exec -p
/// <profile> -- <shell> -c <cmd>`, with hrdr playing `sandbox-exec`.
///
/// Double-underscored and undocumented: it is an implementation detail of the
/// Windows backend, not a command anyone should type.
pub const SANDBOX_EXEC_ARG: &str = "__sandbox-exec";

/// The full argv for the Low-integrity wrapper: `__sandbox-exec
/// --unix-style-paths <bool> -- <shell> <invocation args>`, passed to our
/// executable. The invocation's environment goes on the wrapper's own `Command`
/// ([`crate::tools::shell::ShellInvocation::set_env`]) and reaches the shell by
/// inheritance, so the wrapper passes on a command it never parses.
///
/// No writable roots are threaded through yet. `Read` (and `Jail`, which holds
/// no shell at all) is the whole of what this delivers: every write refused,
/// reads untouched. `Write` still needs its roots labelled Low before a
/// confined child could write to them, which is a filesystem mutation and a
/// separate slice — until then `Write` keeps the software path-guard and the
/// no-OS-sandbox notice, exactly as it did before this backend existed.
#[cfg_attr(not(windows), allow(dead_code))]
fn low_integrity_args(
    shell: crate::Shell,
    invocation: &crate::tools::shell::ShellInvocation,
    unix_style_paths: bool,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        SANDBOX_EXEC_ARG.into(),
        "--unix-style-paths".into(),
        unix_style_paths.to_string().into(),
        "--".into(),
        shell.executable().into(),
    ];
    args.extend(invocation.args.iter().map(std::ffi::OsString::from));
    args
}

/// Lower this process's token to Low integrity, permanently and irreversibly.
///
/// Called by the [`SANDBOX_EXEC_ARG`] wrapper on itself before it spawns the
/// real shell. After this returns, the kernel refuses every write to an object
/// labelled Medium or higher; reads are unaffected.
///
/// # Errors
///
/// Any failure must be fatal to the caller: a wrapper that could not lower
/// itself and ran the command anyway would execute it unconfined while the
/// backend reported as active, which is worse than having no backend.
#[cfg(windows)]
pub fn lower_current_process_to_low_integrity() -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_MANDATORY_LABEL,
        TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// `SE_GROUP_INTEGRITY`, spelled out for the same reason the SID below is:
    /// `windows-sys` 0.52 does not export it from `Win32::Security`, and which
    /// module a constant lives in has moved between releases. The value is fixed
    /// by the ABI — it marks the SID in a `TOKEN_MANDATORY_LABEL` as the token's
    /// integrity label rather than an ordinary group.
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;

    // S-1-16-4096 built inline rather than via `ConvertStringSidToSidW`: that
    // returns a `LocalFree`-owned allocation, and both the handle type and the
    // module `LocalFree` lives in have moved between `windows-sys` releases. A
    // literal SID needs no allocator and no second feature, and its layout is
    // fixed by the SID format: revision, sub-authority count, the six-byte
    // authority (SECURITY_MANDATORY_LABEL_AUTHORITY), then one little-endian
    // sub-authority (SECURITY_MANDATORY_LOW_RID = 0x1000).
    #[repr(C, align(4))]
    struct LowIntegritySid([u8; 12]);
    let mut low_sid = LowIntegritySid([1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x10, 0x00, 0x00]);

    // SAFETY: `low_sid` is a stack local of exactly the SID layout the call
    // expects and outlives the call; `token` is checked before use and closed on
    // every path. Nothing here allocates, so there is nothing to leak.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: std::ptr::addr_of_mut!(low_sid).cast(),
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        let ok = SetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::addr_of_mut!(label).cast(),
            (std::mem::size_of::<TOKEN_MANDATORY_LABEL>() + std::mem::size_of::<LowIntegritySid>())
                as u32,
        );
        let err = (ok == 0).then(std::io::Error::last_os_error);
        CloseHandle(token);
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// The full `sandbox-exec` argv (everything after `argv[0]`): the generated
/// profile, then the shell invocation it applies to.
///
/// There is no `--chdir` to pass — Seatbelt only filters syscalls, so the child
/// inherits the cwd the caller sets on the `Command`, and stdio, exit status,
/// timeouts and group-kill are untouched.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn seatbelt_args(
    policy: &SandboxPolicy,
    shell: crate::Shell,
    cmd_str: &str,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-p".into(),
        seatbelt_profile(policy.mode, policy).into(),
        "--".into(),
        shell.program().into(),
    ];
    args.extend(shell.invoke_args().iter().map(std::ffi::OsString::from));
    args.push(cmd_str.into());
    args
}

/// The SBPL profile for `mode` (§4 slice 8, verbatim): deny by default, allow
/// the process machinery a shell needs, then open exactly the file access the
/// mode grants.
///
/// `Write` reads everywhere and writes only under the policy's writable roots;
/// `Read` narrows reads to the system directories an interpreter or compiler
/// needs plus the readable roots, and grants no writes at all. The network is
/// always allowed: no mode confines it.
///
/// **Caveat carried from the spec:** the `Read` variant is author-written and
/// **unvalidated** — no Mac was available when this landed, so it has never
/// been run. The `Write` variant is also a coarsening of Codex's
/// `seatbelt_base_policy.sbpl` (broad `sysctl-read`/`mach-lookup`/`ipc-posix*`
/// in place of its enumerated names, and none of its `pseudo-tty`/`iokit-open`/
/// `user-preference-read` allowances), so real-world macOS runs may need
/// additions here.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn seatbelt_profile(mode: SandboxMode, policy: &SandboxPolicy) -> String {
    /// `(subpath "…")` per root, space-separated — SBPL's "this directory and
    /// everything beneath it" filter.
    ///
    /// A path is a quoted SBPL string, so a literal backslash or quote in it
    /// must be escaped or the profile either changes meaning or fails to
    /// parse (and a profile that fails to parse is a command that does not
    /// run — never a boundary that silently widens).
    fn subpaths(roots: &[PathBuf]) -> String {
        roots
            .iter()
            .map(|root| {
                let escaped = root
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                format!("(subpath \"{escaped}\")")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The public spelling of a canonicalized root: `/private/var/…` →
    /// `/var/…`. [`SandboxPolicy`] keeps only the canonical form (that is what
    /// makes the file-tool guard escape-proof), but Seatbelt matches the
    /// pathname a process passes to the syscall — which on macOS is the
    /// symlinked `/var/folders/…`, not the `/private/var/folders/…` that
    /// `canonicalize` resolves it to. A profile that grants only the canonical
    /// form denies every write through the public one. No-op for roots without
    /// the `/private/` prefix (the common case: a cwd or any path with no
    /// symlinked ancestor).
    fn literal_siblings(roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in roots {
            let s = root.to_string_lossy();
            let Some(literal) = s.strip_prefix("/private") else {
                continue;
            };
            let candidate = PathBuf::from(literal);
            if !out.contains(&candidate) && !roots.contains(&candidate) {
                out.push(candidate);
            }
        }
        out
    }

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-fork)\n\
         (allow process-exec*)\n\
         (allow signal)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow ipc-posix*)\n",
    );
    match mode {
        SandboxMode::Write | SandboxMode::Read => {
            profile.push_str("(allow file-read*)\n");
            // The standard devices stay open for writing even though they are
            // not writable roots: `2>/dev/null` is the one write every shell
            // command needs, and without it a sandboxed command fails with
            // "bash: /dev/null: Operation not permitted" — the exact error a
            // watch check (`cat … 2>/dev/null || …`) hit on macOS CI before
            // the roots line was ever reached. /dev/null discards, the rest
            // are generators; every real-world Seatbelt profile allows them.
            profile.push_str(
                "(allow file-write* (subpath \"/dev/null\") (subpath \"/dev/zero\") \
                 (subpath \"/dev/random\") (subpath \"/dev/urandom\"))\n",
            );
            // An empty root list must stay closed: `(allow file-write*)` with
            // no filter allows every write there is, so the line is omitted
            // and `(deny default)` answers instead. `Read` has no writable
            // roots at all, so it always takes that branch — broad reads, no
            // project writes anywhere (the device line above is the only
            // exception).
            if !policy.writable_roots.is_empty() {
                // Grant the literal spellings too: the roots are canonicalized
                // (macOS resolves `/var` to `/private/var`), but Seatbelt
                // matches the pathname a process passes to the syscall —
                // `/var/folders/…` — which a `(subpath "/private/var/…")`
                // filter does not cover. Both name the same directory.
                let mut roots = policy.writable_roots.clone();
                roots.extend(literal_siblings(&policy.writable_roots));
                let writes = subpaths(&roots);
                profile.push_str(&format!("(allow file-write* {writes})\n"));
            }
        }
        SandboxMode::Jail => {
            let reads = subpaths(&policy.readable_roots);
            let reads = if reads.is_empty() {
                String::new()
            } else {
                format!(" {reads}")
            };
            profile.push_str(&format!(
                "(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\")\n  \
                 (subpath \"/System\") (subpath \"/Library\") (subpath \"/private/etc\")\n  \
                 (subpath \"/dev\"){reads})\n"
            ));
        }
        // Unreachable: `sandboxed_shell_command` returns before it gets here.
        SandboxMode::None => {}
    }
    // Omission IS the denial here: the profile opens with `(deny default)`, so
    // an operation nothing allows is already refused, and an explicit
    // `(deny network*)` would add a line that changes no decision. Unlike the
    // `.git` case above there is no earlier `allow` to subtract from — that one
    // needs its trailing `deny` precisely because SBPL is last-match-wins and
    // `(allow file-write* …)` came first.
    // The network is never confined, in any mode — so this is unconditional
    // rather than a policy question.
    profile.push_str("(allow network*)\n");
    profile
}

/// A [`crate::ToolContext`] rooted at `dir` and confined to it *alone*, for
/// the file-tool guard tests.
///
/// Deliberately a struct literal rather than [`SandboxPolicy::for_agent`]:
/// `for_agent` makes [`std::env::temp_dir`] writable, so a second tempdir
/// would sit *inside* the roots and no "outside" assertion could ever fire.
#[cfg(test)]
pub(crate) fn confined_ctx(dir: &Path, mode: SandboxMode) -> crate::ToolContext {
    let root = canonicalize_nearest(dir);
    let mut ctx = crate::ToolContext::new(dir.to_path_buf());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy {
        mode,
        writable_roots: vec![root.clone()],
        readable_roots: vec![root],
        cache_roots: Vec::new(),
        wrap_tool_results: false,
    });
    ctx
}

#[cfg(test)]
mod tests;
