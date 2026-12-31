# Commands and skills

Slash commands, `:commands` and Agent Skills: discovery behaviour, decisions
already made, and review records.

## Command discovery

- **A symlink _inside_ a command directory is not walked** — the directory
  itself being a symlink is fine. `discover_commands` builds its
  `hrdr_tools::TreeWalkBuilder` (which wraps `ignore::WalkBuilder` with the
  default `follow_links(false)`), which is what makes a symlink cycle a
  non-issue, but walkdir follows a symlinked _root_ regardless
  (`follow_root_links` defaults on, and `WalkBuilder` leaves it alone), so
  `~/.config/hrdr/commands -> ~/dotfiles/commands` — the normal dotfiles layout
  — does contribute its files. What contributes nothing is a link dropped below
  the root, e.g. `~/.config/hrdr/commands/shared -> …`. Pinned by
  `a_symlinked_dir_is_walked_but_a_symlink_inside_one_is_not` (`commands.rs`),
  which asserts both halves; the same shape holds for `discover_skills`. Turning
  nested links on would be safe as far as hangs go (`ignore` detects cycles and
  yields an error rather than looping), so if anyone asks for it the change is
  one call; it is off as the conservative default, not because it cannot work.

- **Nothing warns a user whose commands are still in `.hrdr/skills/` or
  `~/.config/hrdr/skills/`.** Those two paths now belong to the `SKILL.md`
  bundles (see the skills entry below), so a stray `review.md` left there is not
  a bundle, is not a command, and goes quiet. Per the pre-1.0 no-migration rule
  there is no shim and no bespoke error; the CHANGELOG's Breaking entry is the
  only notice.

- **A project command or skill may not take a built-in's name** (owner,
  2026-12-21; built; rationale in [security](security.md#instruction-surfaces)).
  `discover_commands` and `discover_skills` drop a project-root entry whose name
  (a command's path or frontmatter `name:`; a skill's directory name, which its
  frontmatter must match) is a built-in command's, record it on `refused`, and
  keep the built-in; the agent queues a notice naming the file on the notice
  channel, with the same forget-and-re-announce lifecycle as a skipped
  `AGENTS.md`. A skill cannot shadow a built-in command (`:name` tries commands
  first and hrdr ships no built-in skills); the skill check only stops a project
  bundle from using that name. User-scope commands still override a built-in and
  user-scope skills still load, and a root that is both project and user (cwd is
  `$HOME`, in any spelling) counts as user scope.

## Agent Skills

- **A symlink _inside_ a skill root is not walked**, same as `discover_commands`
  and for the same reason (`hrdr_tools::TreeWalkBuilder`'s wrapped
  `ignore::WalkBuilder` default `follow_links(false)` is what makes a cycle a
  non-issue). A symlinked _root_ is walked, so
  `~/.agents/skills -> ~/dotfiles/skills` does contribute its bundles — see the
  commands entry above for why, and
  `a_symlinked_root_is_walked_but_a_symlink_inside_one_is_not` (`skills.rs`) for
  the assertion of both halves. Turning nested links on is one call if anyone
  asks.

- **No per-skill permission model.** opencode gates skills per agent with
  `permission.skill` patterns (`internal-*: deny`); hrdr's only lever is a
  profile's `tools:` allow-list dropping `skill` wholesale, which takes the
  listing with it. Not built because nothing has asked for per-name gating yet.

- **Considered and declined: warning on a duplicate name across roots.**
  opencode logs one; hrdr does not, because discovery runs inside the TUI and
  stderr there corrupts the display (the same reason `discover_commands` is
  silent at its cap). The visibility went to the `/commands` picker instead —
  `DiscoveredSkills::shadowed` keeps the losing bundle and the row says which
  kind of shadowing it is. Revisit only if a non-TUI frontend appears.

- **`license`, `compatibility` and `metadata` are preserved, rendered nowhere**
  (kept 2026-12-23). `Skill` parses the optional frontmatter fields and tests
  preservation; showing them in `/commands` was declined in favour of keeping
  them stored only.

- **hrdr ships no built-in skills**, only built-in commands. Deliberate: a
  built-in belongs in `src/templates/commands/` where it is one file and no
  directory bundle.

- **`prepare_outgoing_tracked` re-walks both command and skill roots on a `:`
  submit** (`hrdr-app/src/util.rs`), on top of the copies the TUI caches for the
  popup (`App::commands` / `App::skills`). Reading the caches was declined (kept
  2026-12-23): a command file written mid-session would then stay `:foo`
  verbatim until `/reload`, `/cwd` or a resume refreshes them; the caches
  already honour the trust gate, and the re-walk keeps immediacy.

## Which built-ins could become skills

With both mechanisms now shipped, four built-in commands are better as Agent
Skill bundles, and the rest are not.

- **`cli`, `deps`, `ci` and `tickets` move to skill bundles** (owner,
  2026-12-21; not built). Each is portable procedure with no session state that
  branches by ecosystem (`deps` over cargo/npm/pnpm/yarn/bun/uv/poetry/go/
  composer, `ci` over the CI providers, `tickets` over `gh`/`glab`/`acli`), so
  today the model reads every branch to use one. Each becomes a thin `SKILL.md`
  router plus one `references/` file per ecosystem. `cli` first drops its
  `args: [tool]`, since skills take no arguments. **How they ship:** `build.rs`
  embeds `templates/commands/*.md` as single files (`COMMAND_FILES`), and a
  bundle is a directory, so the built-in bundles are embedded and extracted at
  startup to `~/.config/hrdr/skills/.builtin/`, guarded by a fingerprint and a
  marker file so they are rewritten only when the binary's copy changed, as
  Codex does with `$CODEX_HOME/skills/.system/` (`codex-rs/skills/src/lib.rs`,
  `system_cache_root_dir` / `embedded_system_skills_fingerprint`). They then
  load through ordinary discovery. Accepted cost: a first-run disk write, and
  built-ins become user-editable on disk. Assessed against: skills take no
  arguments, skills fire from a description match rather than user intent, and a
  bundle only earns its directory when it has `references/` or `scripts/` to
  hold.

- **Stay commands, three distinct reasons.** Arguments that genuinely change the
  procedure: `review`/`audit` (`low`/`high`), `release`
  (`patch`/`minor`/`major`), `fix`, `plan`, `commit`. Outward-facing
  irreversible tail, so the model must never fire it: `release` (tag + push).
  Scoped to session state rather than to a matching description: `todo`,
  `commit`, `test`, `work`, `sweep`.

- **`perf` and `tidy` are the close call.** Both declare no args and would work
  as skills, but `sweep` orchestrates review + audit + tidy + perf as one set,
  and splitting those four across two mechanisms costs more than it buys. Move
  all four together or none — revisit if `review`/`audit` ever lose their args.

## Left out on purpose

- **Command follow-ups** (the feature shipped 2026-07-27 as "skills" and was
  renamed 2026-08-09 — `hrdr-agent/src/commands.rs` plus
  `prompt::commands_section`). Left out on purpose: no `command` usage signal
  (nothing records whether the model ever loads one, so there is no evidence for
  or against the listing's wording); no categories, unlike hermes'
  category→skills grouping, which only pays off past a few dozen entries; and a
  body still arrives as one tool result, so a procedure over
  `COMMAND_OUTPUT_MAX_BYTES` spills to a file the model must read.

## dispatch.rs review record

**Checked and fine, so nobody re-derives it:** the `bool` contract is sound —
every in-arm return is `true`, only the unknown arm and the non-`/` guard return
`false`, so nothing swallows input or leaks a command. No byte-offset `&str`
slicing, no indexing, no `unwrap`/`expect` outside tests. `/etc/hosts` correctly
falls through to the model. `parse_msg_range` rejects the degenerate ranges. The
`/add` size cap is gone with `/add`; `read_attach_file` now reads bounded and
truncates at the cap on a char boundary. No arm reads state, awaits, then writes
back stale. `dispatch` is synchronous and holds no lock across an await.

**Not covered by this pass:** no runtime exercise. The concurrency claims are
reasoned from lock scopes, not from a racing repro. TUI modal/picker key routing
was judged only at its `begin_*` entry points. `login.rs`,
`commands/prompt_commands.rs`, `completion.rs` and `sessions.rs` were reviewed
in full 2026-10-20 (one read-only pass, findings re-traced): `login.rs`'s four
findings shipped; the other three had one cosmetic finding, since fixed.
`open_system_handler`'s macOS arm compiles locally; only its Windows arguments
are `#[cfg]`-gated and compiled only on CI.
