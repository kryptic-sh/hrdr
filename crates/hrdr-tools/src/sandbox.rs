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

#[cfg(target_os = "linux")]
mod backend_linux;
mod backend_macos;
mod backend_windows;
mod denial;
mod git_roots;
mod package_caches;
mod read_guard;
pub use read_guard::is_read_form_refusal;
#[cfg(any(windows, test))]
pub(crate) use read_guard::verbatim_prefix_is_local;
mod scratch;

#[cfg(target_os = "linux")]
use backend_linux::{detect_backend_uncached, landlock_abi, landlock_command};
#[cfg(target_os = "macos")]
use backend_macos::{SEATBELT_PROGRAM, detect_backend_uncached, seatbelt_args};
pub use backend_windows::SANDBOX_EXEC_ARG;
#[cfg(windows)]
pub use backend_windows::lower_current_process_to_low_integrity;
#[cfg(windows)]
use backend_windows::{detect_backend_uncached, low_integrity_args};
pub use denial::sandbox_denial_note;
#[cfg(test)]
use git_roots::{enclosing_git_dir, git_metadata_roots};
use git_roots::{enclosing_git_dir_resolved, git_metadata_roots_resolved, worktree_repair_notice};
pub use package_caches::package_cache_roots;
pub use scratch::{isolated_scratch_dir, session_scratch_dir};
pub(crate) use scratch::{rand_hex8, sweep_stale_session_dirs};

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
    /// Read broadly, write nowhere outside a private npm/temp scratch root
    /// (when one can be created). What a read-only agent gets.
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
    /// tools, and the commands that still run are local: a configured
    /// status-line command (starting in the home directory) and the user's
    /// editor. No hook runs in jail. hrdr's own network use (the model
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
    /// mode is `None` (meaning "everything") or `Jail` (meaning "nothing").
    /// In `Read` mode holds at most one entry: the private cache/scratch root
    /// (also in [`cache_roots`](Self::cache_roots)), or nothing when that
    /// directory could not be created.
    pub writable_roots: Vec<PathBuf>,
    /// Canonicalized default roots left out of [`writable_roots`](Self::writable_roots)
    /// for opening hrdr's own directories; kept for the notice and temp redirect.
    pub dropped_default_roots: Vec<PathBuf>,
    /// Canonicalized readable roots; only consulted in `Read` mode.
    pub readable_roots: Vec<PathBuf>,
    /// Whether tool results that do not wrap their own output are wrapped in an
    /// untrusted-content envelope ([`crate::wrap_untrusted`]) before the model
    /// sees them.
    ///
    /// Default `true` in every mode built by [`for_agent`](Self::for_agent) and
    /// [`for_agent_with_dirs`](Self::for_agent_with_dirs). Outside
    /// [`SandboxMode::Jail`], `Agent::new` and `set_cwd` may turn it off from
    /// `wrap_tool_results = false` in config; in `Jail` it is always forced on,
    /// where the premise is that the content under audit may try to act through
    /// the agent. Bare [`unconfined`](Self::unconfined) — the policy
    /// `ToolContext::new` installs for direct tool calls and tests — stays `false`.
    ///
    /// Checked in [`crate::ToolRegistry::execute`] for tools that do not wrap
    /// their own output, and by `shell` so its own payload is wrapped before its
    /// harness notes are appended outside the envelope.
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
    /// The bare no-op policy: mode None, no roots, no wrapping. What
    /// `ToolContext::new` installs — the bare constructor stays unconfined on
    /// purpose; only `Agent::new` installs an agent policy (see [`for_agent`],
    /// which wraps by default even in `None` mode).
    ///
    /// [`for_agent`]: Self::for_agent
    pub fn unconfined() -> Self {
        Self {
            mode: SandboxMode::None,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: Vec::new(),
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        }
    }

    /// Policy for [`SandboxMode::None`] on an agent: no confinement roots, but
    /// tool-result wrapping still on by default.
    fn unconfined_with_default_wrap() -> Self {
        Self {
            wrap_tool_results: true,
            ..Self::unconfined()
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
    /// configured `extras`. Every default root that would contain hrdr's own
    /// data, config or state directory is dropped — an `XDG_*` override must not
    /// open the trust store or credentials; `cwd` and `extras` are the user's
    /// choices and stay. Roots are canonicalized and deduped under earlier ones.
    ///
    /// Readable roots (`cwd`, scratch, tool-output) are only ever CONSULTED in
    /// [`SandboxMode::Jail`] — the one mode that confines reads. `Read` and
    /// `Write` both read broadly, so they carry the list but never check it.
    ///
    /// Non-existent `extras` are skipped silently — a user config typo is not
    /// worth failing a session over, and everything in the default set is
    /// created by its own accessor before canonicalization.
    ///
    /// [`wrap_tool_results`](Self::wrap_tool_results) starts `true` in every mode
    /// (including `None`); `Agent::new` and `set_cwd` apply config's opt-out
    /// outside `jail`.
    pub fn for_agent(mode: SandboxMode, cwd: &Path, extras: &[PathBuf]) -> Self {
        if mode == SandboxMode::None {
            return Self::unconfined_with_default_wrap();
        }
        let scratch = session_scratch_dir().to_path_buf();
        let output = tool_output_dir();
        Self::for_agent_with_dirs(mode, cwd, extras, &scratch, &output)
    }

    /// [`for_agent`](Self::for_agent) with explicit scratch and output roots.
    ///
    /// A jailed agent gets isolated per-agent directories here, so its readable
    /// roots never include a parent's or another agent's scratch or output.
    /// `None` mode carries no confinement roots and still wraps tool results.
    pub fn for_agent_with_dirs(
        mode: SandboxMode,
        cwd: &Path,
        extras: &[PathBuf],
        scratch: &Path,
        output: &Path,
    ) -> Self {
        Self::for_agent_with_dirs_resolved(
            mode,
            &canonicalize_nearest(cwd),
            extras,
            scratch,
            output,
        )
    }

    /// [`for_agent_with_dirs`](Self::for_agent_with_dirs) for a working directory
    /// the caller has already validated and canonicalized. `resolved_cwd` must be
    /// in [`canonicalize_nearest`] form — including the `\\?\` verbatim prefix on
    /// Windows — and is used as the cwd root as-is, never resolved again, so a
    /// directory swapped for a link between the caller's check and here cannot
    /// move the policy's root.
    pub fn for_agent_with_dirs_resolved(
        mode: SandboxMode,
        resolved_cwd: &Path,
        extras: &[PathBuf],
        scratch: &Path,
        output: &Path,
    ) -> Self {
        if mode == SandboxMode::None {
            return Self::unconfined_with_default_wrap();
        }
        let cwd = resolved_cwd;
        let scratch = scratch.to_path_buf();
        let output = output.to_path_buf();
        let readable_roots = canonical_roots_after(
            Some(cwd.to_path_buf()),
            vec![scratch.clone(), output.clone()],
        );
        let (writable_roots, dropped_default_roots, cache_roots) = match mode {
            SandboxMode::None | SandboxMode::Jail => (Vec::new(), Vec::new(), Vec::new()),
            SandboxMode::Read => match scratch::read_scratch_root(&scratch) {
                Some(root) => {
                    let private = hrdr_private_dirs();
                    if root_touches_private(&root, &private) || root_inside_private(&root, &private)
                    {
                        (Vec::new(), Vec::new(), Vec::new())
                    } else {
                        let canon = canonicalize_nearest(&root);
                        (vec![canon.clone()], Vec::new(), vec![canon])
                    }
                }
                None => (Vec::new(), Vec::new(), Vec::new()),
            },
            SandboxMode::Write => {
                let caches = package_cache_roots();
                let git_roots: Vec<PathBuf> = git_metadata_roots_resolved(cwd)
                    .into_iter()
                    .chain(enclosing_git_dir_resolved(cwd))
                    .collect();
                let private = hrdr_private_dirs();
                let mut dropped: Vec<PathBuf> = Vec::new();
                let mut defaults: Vec<PathBuf> = Vec::new();
                // The temp, scratch and tool-output roots only get the
                // contains check; a git or cache root can come from a model
                // file, so it is also dropped when inside a private directory.
                let sources = [
                    (std::env::temp_dir(), false),
                    (scratch.clone(), false),
                    (output.clone(), false),
                ]
                .into_iter()
                .chain(git_roots.into_iter().map(|root| (root, true)))
                .chain(caches.iter().cloned().map(|root| (root, true)));
                for (root, check_inside) in sources {
                    if root_touches_private(&root, &private)
                        || (check_inside && root_inside_private(&root, &private))
                    {
                        push_dropped(&mut dropped, &root);
                    } else {
                        defaults.push(root);
                    }
                }
                let mut roots = Vec::new();
                roots.extend(defaults);
                roots.extend(extras.iter().filter(|p| p.exists()).cloned());
                let roots = canonical_roots_after(Some(cwd.to_path_buf()), roots);
                let dropped = dropped
                    .into_iter()
                    .filter(|root| !roots.iter().any(|kept| root.starts_with(kept)))
                    .collect();
                // Labelled *after* canonicalization and intersected with what
                // survived it, so a cache root a broader root swallowed (cwd is
                // `$HOME`) is not claimed as a separate root the prompt omits.
                let caches = canonical_roots(caches)
                    .into_iter()
                    .filter(|c| roots.contains(c))
                    .collect();
                (roots, dropped, caches)
            }
        };
        Self {
            mode,
            writable_roots,
            dropped_default_roots,
            readable_roots,
            cache_roots,
            // Every agent mode starts wrapped; config can opt out outside jail,
            // while jail always forces wrapping back on in `Agent`.
            wrap_tool_results: true,
        }
    }

    /// Grant read access to `roots` on top of what [`for_agent`](Self::for_agent)
    /// derived: each incoming directory root is canonicalized and appended unless
    /// an existing readable root already covers it. Existing roots are kept
    /// verbatim — not resolved again — so a validated root cannot move with a
    /// link swapped into its place later. Roots that are not directories are
    /// skipped — a location nobody has created is not worth a line in the
    /// prompt's "you may read only under" list.
    ///
    /// This exists for directories that must stay readable **in jail**, the one
    /// mode that confines reads: hrdr grants the Agent Skill roots here, because a
    /// jailed agent listing procedures it is then refused permission to open is
    /// worse off than one that was told nothing. It widens reads only — writes and
    /// execution are untouched.
    ///
    /// A no-op under [`SandboxMode::None`], which reads everything already and
    /// carries no readable roots to render.
    pub fn allow_read(&mut self, roots: Vec<PathBuf>) {
        if self.mode == SandboxMode::None {
            return;
        }
        for root in roots.into_iter().filter(|p| p.is_dir()) {
            let canon = canonicalize_nearest(&root);
            if !self
                .readable_roots
                .iter()
                .any(|kept| canon.starts_with(kept))
            {
                self.readable_roots.push(canon);
            }
        }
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

    /// One clause naming Write mode's package-manager caches that
    /// [`project_writable_roots`](Self::project_writable_roots) leaves out, or
    /// empty in `Read`/`Jail`/`None` or in `Write` when none were granted.
    /// `Read` renders its private cache itself.
    /// Written to be appended to a sentence.
    pub fn cache_roots_clause(&self) -> &'static str {
        if self.mode == SandboxMode::Write && !self.cache_roots.is_empty() {
            ", plus this machine's package-manager caches (cargo, npm, pip, go, … \
             — so dependency fetches and builds work without asking)"
        } else {
            ""
        }
    }

    /// Whether the temp root was dropped, so the child gets the scratch dir in
    /// `TMPDIR`/`TMP`/`TEMP`.
    fn temp_root_dropped(&self) -> bool {
        let temp = canonicalize_nearest(&std::env::temp_dir());
        self.dropped_default_roots.iter().any(|root| root == &temp)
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
            if self.mode == SandboxMode::Read {
                if let Some(root) = self.cache_roots.first() {
                    anyhow::bail!(
                        "sandbox: refusing to write {} — read-only mode refuses writes outside \
                         this agent's private cache and temp directory. You may write only under: \
                         {}. Keep throwaway files in $TMPDIR and package-runner caches in \
                         $npm_config_cache.",
                        crate::display_path(shown, unix_style_paths),
                        crate::display_path(root, unix_style_paths)
                    );
                }
                anyhow::bail!(
                    "sandbox: refusing to write {} — this agent is in read-only mode and nothing \
                     is writable.",
                    crate::display_path(shown, unix_style_paths)
                );
            }
            if self.writable_roots.is_empty() {
                anyhow::bail!(
                    "sandbox: refusing to write {} — {} mode allows no writes.",
                    crate::display_path(shown, unix_style_paths),
                    self.mode.as_str()
                );
            }
            anyhow::bail!(
                "sandbox: refusing to write {} — it is outside this agent's writable roots. \
                 You may write only under: {}{}. Keep work inside your working directory; \
                 use the scratch dir for throwaway files.",
                crate::display_path(shown, unix_style_paths),
                join_paths(self.project_writable_roots(), unix_style_paths),
                self.cache_roots_clause()
            );
        }
        Ok(())
    }

    /// Err iff the mode is `Jail` and `canon` (already canonicalized) is
    /// outside every readable root. A no-op in every other mode — `Read` only
    /// restricts writing outside its private cache, so like `Write` it reads
    /// broadly (builds and review tools read all over the filesystem).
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
    canonical_roots_after(None, roots)
}

/// Canonicalize `roots` and drop any covered by `first` or an earlier root;
/// `first` is already canonical and is never resolved again.
fn canonical_roots_after(first: Option<PathBuf>, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = first.into_iter().collect();
    for root in roots {
        let canon = canonicalize_nearest(&root);
        if !out.iter().any(|kept| canon.starts_with(kept)) {
            out.push(canon);
        }
    }
    out
}

/// A private directory as the environment spells it and as it resolves, so an
/// existing ancestor of either spelling can be matched by identity too.
#[derive(Clone, Debug)]
struct PrivateDir {
    spelled: PathBuf,
    resolved: PathBuf,
}

/// Hrdr's own data, config and state directories — what a `write`-mode shell
/// must not reach by default.
fn hrdr_private_dirs() -> Vec<PrivateDir> {
    [
        hjkl_xdg::data_dir("hrdr"),
        hjkl_xdg::config_dir("hrdr"),
        hjkl_xdg::state_dir("hrdr"),
    ]
    .into_iter()
    .filter_map(Result::ok)
    .map(|spelled| PrivateDir {
        resolved: canonicalize_nearest(&spelled),
        spelled,
    })
    .collect()
}

/// A file's device and inode on Unix, or `None` where absent or off Unix.
#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Whether `reachable` is the same file as an existing ancestor of `private`
/// (spelled or resolved) — catches aliases `canonicalize` does not fold.
fn aliases_private_ancestor(reachable: &Path, private: &PrivateDir) -> bool {
    let Some(root_id) = file_identity(reachable) else {
        return false;
    };
    [&private.spelled, &private.resolved].iter().any(|path| {
        path.ancestors()
            .any(|ancestor| file_identity(ancestor) == Some(root_id))
    })
}

/// Whether `root` would expose a private directory: one under its canonical
/// path, or an alias of its ancestor.
fn root_touches_private(root: &Path, private: &[PrivateDir]) -> bool {
    let canon = canonicalize_nearest(root);
    private
        .iter()
        .any(|dir| dir.resolved.starts_with(&canon) || aliases_private_ancestor(&canon, dir))
}

/// Whether `root` sits inside a private directory (after resolving symlinks).
fn root_inside_private(root: &Path, private: &[PrivateDir]) -> bool {
    let canon = canonicalize_nearest(root);
    private.iter().any(|dir| canon.starts_with(&dir.resolved))
}

fn push_dropped(dropped: &mut Vec<PathBuf>, root: &Path) {
    let canon = canonicalize_nearest(root);
    if !dropped.contains(&canon) {
        dropped.push(canon);
    }
}

/// The one notice naming every dropped default root.
fn dropped_roots_notice(dropped: &[PathBuf]) -> String {
    let label = if dropped.len() == 1 { "root" } else { "roots" };
    let names = dropped
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "sandbox: dropped default writable {label} {names} — a default root that would open \
         hrdr's own directories is not writable"
    )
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
    /// labelled Medium or higher — which is everything the user owns outside
    /// Low-labelled areas such as LocalLow.
    ///
    /// Reads are unaffected (MIC's default policy is NO_WRITE_UP only), so this
    /// fits [`SandboxMode::Read`] with no relabelling: its private cache root
    /// lives in LocalLow, which is already writable at Low integrity. Granting
    /// arbitrary `Write` roots is a second step (labelling those roots Low) and
    /// is NOT part of this variant yet — see `low_integrity_args`.
    LowIntegrity,
    /// Nothing available: the shell runs unconfined and says so.
    None,
}

/// The backend this process uses, resolved once and cached.
pub fn detect_backend() -> OsSandboxBackend {
    static BACKEND: OnceLock<OsSandboxBackend> = OnceLock::new();
    *BACKEND.get_or_init(detect_backend_uncached)
}

/// Every other platform: nothing.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn detect_backend_uncached() -> OsSandboxBackend {
    OsSandboxBackend::None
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
    let mut cmd = match backend {
        #[cfg(target_os = "linux")]
        OsSandboxBackend::Landlock => {
            landlock_command(shell, cmd_str, policy, notices, landlock_abi())
        }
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
        // Windows: only `Read` is confined so far. Its one writable root lives
        // in LocalLow (already Low integrity). `Write` needs its roots labelled
        // Low before a Low-integrity child could write to them, so it keeps the
        // notice rather than getting a backend that would refuse every write it
        // is supposed to allow.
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
    };
    if policy.mode != SandboxMode::None && !policy.dropped_default_roots.is_empty() {
        notices.set(dropped_roots_notice(&policy.dropped_default_roots));
    }
    if policy.mode == SandboxMode::Write
        && let Some(notice) = policy
            .writable_roots
            .first()
            .and_then(|cwd| worktree_repair_notice(cwd))
    {
        notices.set(notice);
    }
    if policy.mode == SandboxMode::Write && policy.temp_root_dropped() {
        set_temp_env(&mut cmd, session_scratch_dir());
    }
    // `Read` gives `npx`/`npm` one private cache and temp dir; an inherited
    // `npm_config_cache` or `TMPDIR` would point at paths the sandbox refuses.
    if policy.mode == SandboxMode::Read
        && let Some(root) = policy.cache_roots.first()
    {
        cmd.env("npm_config_cache", root.join("npm-cache"));
        set_temp_env(&mut cmd, root.join("tmp"));
    }
    cmd
}

fn set_temp_env(cmd: &mut tokio::process::Command, dir: impl AsRef<Path>) {
    let dir = dir.as_ref();
    cmd.env("TMPDIR", dir).env("TMP", dir).env("TEMP", dir);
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
        dropped_default_roots: Vec::new(),
        readable_roots: vec![root],
        cache_roots: Vec::new(),
        wrap_tool_results: false,
    });
    ctx
}

#[cfg(test)]
mod jail_part_b_tests;
#[cfg(test)]
mod tests;
