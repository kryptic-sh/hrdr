# Sandbox

What the sandbox confines, how each backend enforces it, and the lessons and
accepted risks that shaped it.

## The sandbox is a boundary

- **The sandbox is a boundary, not a hint** (the code is
  `crates/hrdr-tools/src/sandbox.rs`).
  - _Never confine the hrdr process itself._ No Landlock `restrict_self`, no
    prctl, outside a child `pre_exec`. hrdr does its own session/config/memory
    I/O in-process; confining it breaks the app.
  - _Never silently pretend to sandbox._ Any path that runs a command with less
    confinement than the mode asks for must set its notice first (each notice at
    most once per agent, through `SandboxNotices`). `read` degrading to
    write-confinement under Landlock is decided and allowed — being quiet about
    it is not.
  - _The writable set is all of it:_ cwd + `env::temp_dir()` + session scratch +
    tool-output + in a linked worktree the parent repo's whole git directory +
    configured extras. Drop temp and compilers die; drop scratch/tool-output and
    overflow spill breaks; drop the git directory and a commit from a linked
    worktree fails. Granting all of it, not just objects and branch refs, was
    the owner's call on 2026-11-29: it is what a plain checkout already has, and
    what a user opening hrdr in their own worktree expects. The parent's working
    tree stays out.
  - _`ToolContext::new` stays unconfined._ Only `Agent::new` installs a real
    policy; hundreds of tool tests build a bare context against tempdirs.
  - _Guard model-supplied paths only._ Memory storage, overflow-spill writes and
    hook/LSP/MCP subprocesses are app infrastructure and bypass
    `resolve_read`/`resolve_write` by design. The guard's contract is _where
    writes land_, not _who typed the path_.
  - _`SECTION_SANDBOX` stays after `SECTION_ENVIRONMENT`_ (its roots name the
    per-agent cwd, so it belongs in the volatile tail), and the prompt-cache
    split anchor stays `SECTION_ENVIRONMENT`.
  - _Broad reads in `write` mode and full env passthrough to the confined shell_
    are decided v1 tradeoffs, not oversights. Narrowing either is follow-up
    work, not a bug fix.

## Lessons from the redesign

- **Deleting a mechanism can be the fix.** The escalation ladder existed for one
  failure — bwrap's user namespace making ssh refuse `/etc/ssh/ssh_config` — and
  removing bwrap removed the failure. Two large features (a consent gate with an
  audit trail, a widening ladder) were answering a problem the redesign deleted.
  Ask what a mechanism is _for_ before improving it.

- **A guard the front door bypasses stops only the honest path.** The `.git`
  file-tool lock refused `write`/`edit` a path `shell` reached in one step,
  while refusing legitimate `.git/info/exclude` edits and user-requested hooks.
  Same reasoning killed the network denial: it bought one hop of latency, not
  containment, because the sub-agent reports to a parent that has a network.

- **Confinement that a mode's tool set makes unreachable is not confinement.**
  `web_fetch`/`web_search`/MCP run in the hrdr parent, outside the sandbox, so a
  "confined" agent holding them had a working network egress. Jail's boundary is
  its tool set as much as its roots.

## Backends

- Landlock grants full `AccessFs::from_all` (incl. `REFER`) on writable roots —
  safe only because the `/` rule lacks REFER on the source side of a cross-root
  rename; the `NotEnforced` → refuse-spawn check is the backstop.

Seatbelt profiles are author-written (`seatbelt_profile`, `sandbox.rs`). The
`write` profile is validated by the kernel on macOS CI —
`shell_write_outside_roots_is_denied_under_seatbelt` runs a real `sandbox-exec`
and passed in run `39411371973` (checked 2026-10-20). The `read` (strict)
profile and the network allowance are only compared as text.

## Jail

Today `--sandbox jail` binds only agents that cannot write: `effective_sandbox`
floors a write-capable agent at `write` (a `jail` session means "jail for the
agents that can be, `write` for the ones that must write"), and `Agent::new`
emits a notice pointing at the `prisoner` agent when the floor bites
(`a_write_capable_session_cannot_be_jailed_and_is_told_why`).

**Decided, not built (owner, 2026-12-21): `--sandbox jail` means jail.** The
main agent gets the jail tool set (`JAIL_TOOLS`, no shell, no writers), and a
jailed session can start only jailed sub-agents, never write-capable ones. The
write floor and its notice go. A jailed main agent is coherent as an audit
session; the floor answered a word that means "contain me" with a full-write
session.

## Where shell runs unconfined

- **`shell` runs unconfined where no OS backend exists** — Windows in `write`
  mode (the Low-integrity backend confines `read` mode only), Linux without
  Landlock. The file tools stay guarded and `NO_OS_SANDBOX_NOTICE` fires, so it
  is admitted rather than silent.

- **Windows `write` mode stays unconfined, with its notice** (declined by the
  owner, 2026-12-21). Confining it with Mandatory Integrity Control, as `read`
  mode is, would mean relabelling each writable root Low
  (`icacls <root> /setintegritylevel Low`) and reverting after, because a
  Low-integrity child can write only to objects labelled Low. Declined for two
  reasons: the label persists on the user's repository if hrdr dies between
  spawn and revert, and while it is set any other Low-integrity process (a
  sandboxed browser renderer, say) can write there. Landlock and Seatbelt leave
  no trace at all.

## Output redaction

A `write`-mode shell can still read outside the workspace; the guard is on its
output, not its reads. `shell` output drops lines naming a credential file AND
redacts the hunk body of a diff touching one (`DiffRedactor`), so the
_accidental_ leak — a broad `rg`, a `git diff` of `.env` — no longer reaches the
transcript. Deliberate exfiltration is untouched and admits it.

## Always-readable skill roots

The always-readable grant (`SandboxPolicy::allow_read`) on skill roots is the
right shape even while a jailed agent holds no `skill` tool: it is what makes
adding the tool to the jail set a one-line change, and what lets a jailed agent
open a bundle a user names by path. While the cap stands, a jailed agent sees no
`skill` listing, so the "listing it cannot open" the grant was asked for cannot
arise.

## The memory tools and the sandbox

**From the 2026-08-06 security audit.** One claim was demoted from a finding to
hardening, with the trace that disproved the repro: the claim
"`SandboxMode::Read` does not confine the `memory` tool's writes" (the writers
use bare `fs::write`/`remove_file`; in `Read` mode
`SandboxPolicy::writable_roots` is empty by construction). Traced unreachable in
the default configuration: `effective_sandbox` floors a write-capable session's
`read` request to `Write` (test-pinned by
`effective_sandbox_matches_the_decision_table`), so `SandboxMode::Read` is only
ever entered with `read_only = true` — and the read-only tool scoping withholds
the writers (`memory_write`, `memory_edit`, `memory_delete` are write tools;
`Tool::read_only` defaults false and they never override it). Residual, recorded
as hardening below.

- **`memory_write`, `memory_edit` and `memory_delete` write outside the sandbox
  roots in every mode**, by design. The one path to them on a read-only agent —
  an explicit `tools:` allow-list naming one — is closed (2026-10-15): a
  read-only agent's allow-list can only narrow its read-only set (`Agent::new`;
  test `a_read_only_allow_list_cannot_add_a_write_tool`).

- **`memory_view` and `memory_search` are read-only, so a read-only agent holds
  them.** They read the store and change nothing in it or in the working tree
  (the mtime cache's scratch probe in the store aside, which every turn's memory
  recall already writes and removes); `Read` mode reads broadly, so reading a
  store outside the roots is what that mode allows. Jail is different: it reads
  only inside its roots, and its fixed `JAIL_TOOLS` set holds no memory tool at
  all.

- **`memory.rs` writing outside the sandbox roots is correct.** That is where
  memory lives, and routing it through `check_write` would break the feature.
  The audit framed this as a bypass to plug; it is not one. What was separable
  was _authority_, and that is handled by the read-only scoping above.

## Checked and correct as-is

Do not "fix" these: each was checked and is correct as it stands.

- `git_metadata_roots` (`sandbox.rs`) serves hrdr **itself** being launched
  inside a user's linked worktree, where the agent must still commit. Its
  sibling `enclosing_git_dir` does the same for an agent scoped _below_ a repo
  root (a `task` with a narrow `cwd`). Both are pinned by tests; neither is dead
  code left over from the removed sub-agent worktrees.

## Accepted risks

- **Package caches are writable and shared across projects.** Content-addressed
  and integrity-checked, which is what makes it acceptable, but poisoning
  `~/.cargo/registry` affects builds the user later runs by hand. Revisit if a
  per-project cache overlay ever gets cheap.
