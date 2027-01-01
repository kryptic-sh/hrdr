# Testing

How to write and run hrdr's tests: pty and test-binary traps, known flakes, CI
know-how and stated coverage gaps.

## pty tests

- **A pty test drains through `common::drain_pty`, never a bare read loop.** Two
  Windows-only traps sit behind that helper, and both are silent on Linux and
  macOS. A ConPTY asks the terminal where the cursor is (`ESC[6n`) and **blocks
  until something answers**, so a harness that only reads captures exactly those
  four bytes and then times out; and a ConPTY master returns `WouldBlock` before
  the child has written anything, so `while let Ok(n) = read(…)` treats a
  not-yet as end-of-stream. `tui_pty.rs` carried both fixes and a comment saying
  they had cost a red run — writing a second harness from scratch cost another
  one (`c0e22e9`), which is why this is a rule rather than a comment. Likewise
  **do not assert that output contains no escape byte**: a ConPTY writes its own
  mode sets, window title and cursor commands regardless of what the child does,
  so that assertion tests the terminal. Assert on the specific sequence under
  test — `ESC[38;5;` for a foreground colour.

## Asserting prompt text

When `prettier --write` reflowed `templates/write.md` (2026-08-02), prompt tests
failed. Those tests failed because they pinned where a sentence WRAPPED
(`p.contains("the\n  comment outlives …")`), which is layout, not content.
`prompt::says` / `prompt::unwrapped` fix that properly: they collapse a soft
wrap (a single newline plus its indent) to one space on both sides of the
comparison, so an assertion tracks words rather than columns. Blank lines
survive, so tests that genuinely assert structure still can. Assert prompt text
through `says`, never `contains`. Verified by reformatting every template at
`--print-width 60` and re-running: every test passed, unchanged — and a real
wording change still fails, checked by editing one.

Watch for two things prettier normalizes beyond wrapping: `*emphasis*` becomes
`_emphasis_`, and byte-offset tests (the shared-prefix checks in `prompt.rs`)
must compare `unwrapped` text or a wrap inside the searched phrase breaks the
`find`.

## Test-writing know-how

- **A test must not assume a short cwd or `TMPDIR`.** macOS and Windows CI
  runners use long paths, and a long cwd wraps the welcome header's `cwd` line,
  which shifts every transcript row below it (the v0.40.0 cut's statusline e2e
  failure, 2027-01-01). Assert on rows relative to a rendered anchor, or
  exercise the long path explicitly in the test, rather than on fixed row
  indices that only hold with a short path.

- **Host-keyed backend detection is why the native paths were untestable.**
  `detect_backend` reads the host, so every mock on `127.0.0.1` is
  `Backend::OpenAi`, and `Client::chat_stream` never dispatched to
  `anthropic`/`codex` — leaving both backends' post-loop stream assembly
  unreachable. A `#[cfg(test)] Client::set_backend_for_test` fixes it for one
  client instance with no statics to race through. Reach for it rather than
  re-deriving the problem.

- **The client-warning slot is process-global**, and a test asserting on it will
  catch foreign writes — `apply_extra_headers` warns once per process when it
  drops an auth header, which is exactly what made the first run of the
  no-warning test fail. The stop-reason tests serialize on a mutex and burn that
  latch first. Anything new asserting on `take_client_warning` needs the same
  care.

- **A test that models an impossible agent proves nothing about the real one.**
  The read-only prompt test built a shell-less registry while `config.read_only`
  deliberately keeps a shell, so it had never covered the agent it was named
  for. Prefer building a live `Agent` over hand-assembling a registry.

- **A test that is not about a time limit does not run under a short production
  one.** On a loaded machine a shell can need longer than the limit just to
  start. Raise the limit in the test, and let a failed run fail the test with
  the run's own reason.

- **A skip that cannot fail is not a skip.** The Seatbelt end-to-end test opened
  with two silent `return`s, so a run that exercised nothing was
  indistinguishable from one that passed. Any test gated on a prerequisite must
  assert where that prerequisite is guaranteed.

- **A test that a process was killed first waits until it ran.** With a kill
  after a fixed time, a slow start means that nothing was there to kill, and the
  test passes with the kill removed. `Grandchild` in `hrdr-tools`' `test_env.rs`
  says when it runs and answers if it is still alive.

- **The hrdr-agent `mock_server` tests stay in-crate**
  (`src/mock_server/mod.rs`, extracted from the lib.rs monolith 2026-08-30).
  They call private modules (`transcript`, `turn_loop`, `compaction`, `oauth`)
  and `#[cfg(test)] pub(crate)` re-exports, so a `tests/` integration module —
  which sees only the public API — is not a pure move; reaching it needs a
  deliberate pub-surface decision. The shared helper `assistant_with_calls`
  lives there as `pub(crate)` and is imported back into `mod tests`.

- **The temp folder may not be spelled canonically.** Windows CI gives a short
  name (`RUNNER~1`), macOS a path through the `/var` symlink. Compare a path
  hrdr canonicalises (`/cwd`) with `hrdr_tools::canonical_cwd` of the temp path;
  a resume keeps the saved spelling. Give the app the path as spelled;
  canonicalise only the expected value. Clear `app.toasts` before asserting on a
  path in the header. Run the whole workspace with a temp directory that is a
  symlink to a long path, as on macOS and Windows CI:

  ```bash
  long=$HOME/.cache/hrdr-longtmp/real/a-rather-long-directory-name-like-the-ones-on-ci-runners/T
  mkdir -p "$long"
  ln -sfn "$long" "$HOME/.cache/hrdr-longtmp/link"
  TMPDIR=$HOME/.cache/hrdr-longtmp/link cargo nextest run --workspace --all-features --locked
  ```

- **A test that sends `SIGINT` starts its child through
  `hrdr_test_support::with_default_sigint`.** A shell script starts a command
  behind `&` with `SIGINT` ignored, and that is inherited: by cargo, the test
  and hrdr. So `kill -INT` does nothing in a test run that a script puts in the
  background, though the same test passes when it is started directly.

## Test-binary traps

- **A script a test writes and then starts goes through
  `hrdr_test_support::write_script`, never `std::fs::write`.** A sibling test
  thread that forks while the file is open for writing hands its child the
  descriptor until that child's exec, and starting the script meanwhile fails
  with `ETXTBSY` ("Text file busy"). It turned CI red on 2026-12-25 in
  `a_relative_file_path_is_made_absolute_before_the_jailed_start_directory`. The
  fork has to come from another thread of the same process, in practice a
  sibling test under `cargo test`, which the leak guard runs. The main suite
  runs under nextest, one process per test, so a green nextest run says nothing
  about races between separate tests. The helper exists on Unix only. It has a
  shell write the file, so the test process never holds that descriptor, and
  then sets the mode by path, without opening the file for writing. A fixture
  that is only looked up on `PATH` may use a plain write.

- **A `-p hrdr` build and a `--workspace` build write the same
  `target/debug/hrdr.exe`, and the pty tests launch whichever wrote it last.** A
  workspace build cargo thinks is fresh does not copy its binary back, so after
  a mutation check run with `cargo test -p hrdr` and a restore, the next
  `cargo test --workspace` silently runs the MUTATED hrdr. On 2026-10-29 that
  made three pty messaging tests fail run after run, which read as an
  intermittent messaging bug until a forced relink made every one of them pass.
  Mutation-check the pty tests with the same `--workspace` flag the gate uses,
  or `touch apps/hrdr/src/main.rs` after restoring.

- **`current_exe()` is the test binary inside a unit test.** A backend that
  re-execs hrdr therefore re-executes libtest and wedges the run; anything
  exercising the real wrapper belongs in `apps/hrdr/tests/`, where
  `CARGO_BIN_EXE_hrdr` names it.

- **A per-test `tracing::subscriber::set_default` loses events to other test
  threads.** tracing caches each callsite's interest the first time any thread
  reaches it, and while at most one dispatcher is registered it asks only the
  default of the thread that first reaches the callsite. A parallel test thread
  with no subscriber that hits the same `warn!` first caches it as never
  enabled, and the capturing test waits for a line that is never written: the
  hub log test
  `hub_logs_registration_rejection_and_idle_timeout_without_key_material` timed
  out that way on macOS CI. Capture logs through `install_capture_subscriber` in
  `crates/hrdr-agent/src/hub/server/tests/logs.rs`, which installs one global
  subscriber and routes each event to the capture of the thread that emitted it.
  The capture only covers events emitted on the test's own thread, so a capture
  test must run on a `current_thread` runtime.

## Known flakes

Unattributed flakes are open work: see the [backlog](backlog/README.md) (Testing
and flakes).

## Unlocked siblings and `with_test_env`

`with_test_env` swaps the process-wide `XDG_DATA_HOME` and `XDG_CONFIG_HOME`
under a lock, but the lock binds only the tests that take it. A test that does
not, and writes user state (both `last_model.json` writers did:
`acp_model_choice_resolves_and_switches_without_api_key` in hrdr-app, and
`a_test_that_asks_for_nothing_still_cannot_write_the_real_last_model_store` in
hrdr-agent), resolves its path into whichever root is swapped in at that
instant. That is why `with_test_env` defers its root to the binary's exit
instead of deleting it on return: a write landing after the delete re-created
`.tmpXXXXXX/data/hrdr/last_model.json` in the temp dir, which the leak guard
reported as a `.tmp*` dir holding only `data/` (2 of about 5 guard runs on
2026-12-21). The race is microseconds wide and did not reproduce unaided in 7
full guard runs (with a read-only probe in `with_test_env`) or 250 unamplified
crate-level runs.

Measured 2026-12-21 with a 100 ms sleep injected into `record_last_model`
between resolving the path and writing it:

- The hrdr-app `with_test_env` tests plus the ACP test leaked in 30 of 30 runs
  (52 leftover dirs); the same tests without the ACP test, 0 of 30. With the
  root deferred and the ACP test under `with_isolated_config`: 0 of 30.
- The hrdr-agent last-model test beside `session::tests` left 3 dirs in 20 runs
  and failed `assert_sandboxed`. With the root deferred: no leftovers, but the
  test's `path.exists()` check failed in 17 of 20 runs, because it resolves the
  store twice and a swap can fall between the two. It now holds `hold_test_env`:
  the same lock, without a swap, for a test about the ctor's own roots.

**Reading a swapped root needs the lock too.** A test that resolves a data or
config path more than once does it under the lock that the swapping tests of its
binary take: inside `with_test_env` in hrdr-agent, hrdr-app and apps/hrdr, under
the e2e data-home guard in hrdr-tui (`isolated_data_home`, or its shared side
`shared_data_home` for a test that only reads). Otherwise a sibling's swap can
land between two of the reads. What `with_test_env` leaves behind can only be
read after its lock is free, so that test (`tests/with_test_env_restores.rs`)
has a binary to itself. Like the other races between tests, this shows only
under `cargo test`: the leak guard hit it on 2026-12-25.

**So does calling code that reads one.** A single read through production code
is enough when a sibling's files can change the answer. `resolve_agent_profiles`
reads the user-level agent files, and one that cannot be read whole, or is
broken and mentions `sandbox`, keeps every project profile out, so on 2026-12-26
a test on Windows lost its project's `helper` to the `broken.md` in a sibling's
root. No search for the variables or the path helpers finds such a test. What
does: patch the ctor for the experiment so that it copies the files a swapping
test leaves behind into the roots it has just made (it deletes whatever was
there before), and run the binary's whole suite. A test that fails only then
reads them without the lock. One whose result those files do not change still
passes. Not everything user-level is under those two roots: `user_agent_dirs`
(`crates/hrdr-agent/src/agents_dir.rs`) also reads `~/.claude/agents` under
`HOME` (else `USERPROFILE`), which stays the sandbox home the whole test binary
shares, so `with_test_env` does not isolate it — a test must not write there.

The machine's clipboard is isolated the same way, both kinds of test: in-process
apps and vim engines start on their own empty mock (`test_clipboard` in
hrdr-tui, `test_engine` in hrdr-editor), and pty tests start the real binary
with `HJKL_CLIPBOARD=osc52` (`isolate_pty_child`), so a copy leaves as an OSC 52
sequence, never the runner's clipboard.

## Debug builds

Dev builds use `debug = "line-tables-only"` for workspace crates and
`debug = false` for dependencies, so workspace backtrace frames name file and
line while dependency frames show only the function name. Set
`CARGO_PROFILE_DEV_DEBUG=full` to bring local variables back for workspace
crates in both builds and tests. Dependencies stay without debug info.

## CI know-how

- **Hub Playwright runs in parallel worktrees share port 4173.**
  `npm run test:e2e` reuses an existing server unless `CI=1` is set, so a second
  worktree's run can attach to another worktree's `serve-dist.mjs` and test its
  `dist/` (seen 2027-01-01 as a stale-asset failure). Run it with `CI=1`
  (Playwright starts its own server) or give the worktree a port of its own;
  `scripts/screenshot.mjs` honours `PORT` the same way.

- CI runs only on pushes to `main`, `v*` tags and `workflow_dispatch`; see
  [release.md](release.md#triggers).

- **macOS CI jobs cancelled at the 15-minute mark — observed 2026-12-02 and
  2026-12-03.** Repeated `main` runs ended red with macOS jobs `cancelled`
  rather than failed, with no code failure reported and all non-cancelled jobs
  green: on 2026-12-02, `Build aarch64-apple-darwin` (runs `46863385241`,
  `46878169171`) and `no test writes real user state macos-latest`
  (`46878169171`, after 15 minutes — leaving the macOS leak guard unrun for
  `6c7ffee`); on 2026-12-03, runs `47121592609` and `47133988659` each ended
  with only macOS `clippy` and `test` cancelled at exactly 15 minutes, then a
  rerun had `Build aarch64-apple-darwin` cancelled before passing on the next
  rerun. Treat a lone cancelled macOS job as infrastructure first, but check
  whether the job hangs before the cancellation, watch `ci.yml` macOS
  concurrency, runner capacity/policy, or account spending limits if it recurs,
  and close any coverage gap with a rerun rather than treating a cancelled job
  as a pass.

## Coverage gaps

- **Windows behaviour of the custom command is CI-only.** The `cmd /C` arm and
  the child/pipe/timeout path compile but were never exercised on this machine —
  Linux is what the slice's tests ran on. The status-line e2e tests are
  `#[cfg(unix)]` (they assert through a shell script), so a Windows-only
  regression in the spawn path surfaces only in CI's runner. That includes the
  tree kill: the tests that a timeout kills a backgrounded child and a finished
  run leaves a detached one alone run on Unix only, and on Windows the runner
  relies on `spawn_group`'s Job Object, which `hrdr-tools`' own process-group
  tests cover through Git Bash rather than `cmd /C`. The TUI's matching
  end-of-commands path has the same gap: on Windows it fires on a console close
  (`Shutdown::Hangup`) rather than a signal, and no local test drives it. The
  hudr render path is platform-neutral (no child, no shell).

- **The warm models.dev catalog path is uncovered, deliberately.**
  `catalog::load_cached` reads process-global state (`HRDR_MODELS_PATH` / the
  XDG cache dir), so warming it in a test leaks into every other test in the
  binary. The cold path and the `ANTHROPIC_MAX_TOKENS` 8192 fallback are pinned;
  the warm resolution rules are covered separately in `catalog`'s own tests.
  Recorded so nobody "closes" it with a test that only appears to work.

CI pins ConPTY, so crossterm's inbox-console reader (multiline paste in a
classic Windows console) is uncovered.

## Unix-only tests

Unix by nature: the mode-bit tests (`*_owner_only`, `*_0600*`,
`ensure_private_dir_sets_0700_on_unix`,
`atomic_write_preserves_mode_and_replaces_content`), the `O_NOFOLLOW` refusals
(`open_wire_log_rejects_pre_existing_symlink`,
`open_wire_log_refuses_final_component_symlink_with_o_nofollow`,
`owner_only_options_no_follow_refuses_a_symlink`; Windows'
`FILE_FLAG_OPEN_REPARSE_POINT` half is covered on every platform by
`owner_only_options_no_follow_never_reaches_a_link_target`) and the Landlock
backend. **Not unix by nature, still gated:** the rebirth e2e tests in
`crates/hrdr-tui/src/app/e2e/rebirth.rs` — Windows refuses every rebirth with
the platform message before any save or cancel, so the nine tests of the
accepted path, save failure, messaging shutdown/restore and precondition
refusals are `#[cfg(unix)]`; Windows CI runs the `#[cfg(windows)]` refusal test
instead. Each other unix-only test checks a unix mechanism (mode bits,
`O_NOFOLLOW`, Landlock) that has no Windows counterpart to test.

The last, `a_jailed_delegation_requires_a_contained_cwd`'s symlink escape, now
links to the caller's own parent instead of `/` and fails on Windows when
containment is checked lexically. What remains is unix by nature: the `hrdr-llm`
`O_NOFOLLOW`/mode-bit tests, `sandbox.rs`'s `/etc` link, and `lsp.rs`'s
`within_root` case, which re-spells the path by letter case on Windows instead.
Also ported 2026-10-15: `a_dangling_symlink_cannot_escape_the_writable_roots`
(the dangling-link sandbox escape; fails on Windows when dangling links go
unresolved) and the symlink half of
`a_writable_root_is_writable_all_the_way_down` — which cannot fail on Windows:
the policy's roots are `\\?\`-prefixed there, so a raw unresolved path is
refused anyway. Earlier the same day: `tree_symlink_marks` (its body was
`cfg(unix)`, so it passed on Windows checking nothing),
`attachment_presentation_directory_suffixes`' link case, and
`normalize_path_handles_existing_and_nonexistent_symlink_targets` — rewritten
2026-10-18 to assert the exact path, which found a unix escape: a trailing `..`
stopped `canonicalize_nearest`'s walk and fell back to the text, so
`cwd/link/x/../../y` read as `cwd/y` while a write creating `x` lands beside the
link's target. Fixed there; the unix arm is verified by CI only (no local cross
toolchain: `cc` needs `x86_64-linux-gnu-gcc`), and on Windows the test pins the
textual answer the OS itself uses, which no mutation of the unix arm can move.
The guards they cover do run on Windows. `hrdr_test_support::symlink_or_skip` is
the portable helper — file or directory link by target kind, skipping locally
without the privilege and failing on CI. Ported 2026-10-15, each shown to fail
on Windows when its guard is broken: `atomic_write_writes_through_a_symlink`,
`guard_not_swapped_canon_rejects_a_path_repointed_after_open`,
`a_secret_line_memo_is_a_per_run_snapshot`, the commands/skills discovery and
trust symlink tests, `open_wire_log_rejects_symlink_placed_after_rename` (the
wire log's only symlink guard off unix),
`confinement_resolves_a_symlinked_workspace_root` (which needed `file_uri` in
place of a hand-built `file://` string). Expect `\\?\` canonical prefixes and
file-URI formatting in the rest. `a_bang_command_runs_unsandboxed` stays
unix-only on purpose (its doc says why). **Accepted 2026-12-23:** CI is the only
runner of the unix-only guard tests; no local Linux run is added for changes to
them.

## Windows leak guard

`dirs::home_dir()` ignores `HOME`/`USERPROFILE` there, so a test that writes
through a `dirs` fallback lands in the runner's real profile, not the sentinel.
Its temp-dir check does work. Inert today: no workspace crate depends on `dirs`
directly (only transitively — checked 2026-10-20), and both of hrdr's own
`home_dir` helpers (`agents_dir`, `sandbox`) read `HOME`/`USERPROFILE`. A
`clippy.toml` `disallowed-methods` entry for `dirs::home_dir` was earlier
considered and declined because a crate nothing here links would be named;
**decided 2026-12-23: add it as a tripwire**
([backlog](backlog/leak-guard-gaps.md)).

## Path presentation coverage

- **Path presentation verification follow-up.** Config-diagnostic regressions
  passed Linux/macOS CI in `37912493951`; the bounded consumer audit found no
  further active gaps, not exhaustive proof. Startup diagnostics recover a typed
  preference from valid TOML or default to `true`; failed reloads retain the
  active style. The reload regression exercises manual dispatch and the mtime
  handler; the watcher-to-loop link is driven by
  `a_config_save_reaches_the_loop_through_the_watcher` (2026-10-20, red without
  the `ConfigChanged` arm or the watcher's ping); a successful reload's notice
  is asserted (`a_successful_config_reload_applies_it_and_says_so`).
  `a_full_event_queue_delays_the_config_ping_instead_of_losing_it` drives the
  same link with the TUI event queue held at capacity, requiring the delayed
  ping to arrive once the queue drains (2026-12-31, red on the old `try_send`).
  The failure test takes its whole expected toast from `reload_checked`, but
  also requires the literal diagnostic in it (`could not parse config file:`
  after the styled path, or the `sandbox_writable_roots` message), and
  `reload_message_tests` pins the prefix — rewording the diagnostic fails it
  (mutation-checked 2026-10-18). Only the TOML parser's own excerpt is unpinned,
  deliberately: that text is the `toml` crate's. Preserve filesystem identities,
  Unix literal backslashes, parser excerpts, protocol URIs, and captured shell
  output.

## Completion identity coverage

`indexed_completion_accepts_platform_path_identity` asserts indexing and
acceptance; that `@d/e/` and `@d\e/` each attach their own directory's listing
is `util::tests::colliding_directory_mentions_list_their_own_directory`
(2026-10-18, `cfg(unix)`), whose only run is CI's — it was never seen to fail on
old code. **Accepted 2026-12-23:** the Windows mutation is the evidence; no
throwaway branch reverting the fix is run. (The backslash-as-separator ranking
regression the equal-length fixture could not catch is now pinned on every
platform by `rank_file_matches_splits_basenames_on_slash_only`.)

## Config-mutation flake

`config_mutation_path_style_host_forwarding` failed once in a parallel workspace
run (the open item is [in the backlog](backlog/unattributed-flakes.md)). Ruled
out by reading: every dispatch test that runs a config-writing command holds
`CONFIG_LOCK` (the two registry tests included); `browser_login_completion_line`
writes config directly but its only test passes `token_saved: false`; `/doctor`
and `helpers.rs`'s reload test only read the path; no `spawn_blocking` work
writes config; leftover async tasks are dropped unpolled with each
current-thread `#[tokio::test]` runtime; nothing in `hrdr-app` sets env vars
outside `with_test_env`, which moves both `XDG_DATA_HOME` and `XDG_CONFIG_HOME`.
`hrdr-agent` writes `config.toml` only through
`persist_setting`/`remove_setting`, so agent construction (`TestHost::new`) is
out too. Also ruled out by reading, 2026-10-16: another test binary (the
test-support ctor's sandbox root is per pid, and `cargo test` runs binaries one
at a time); `persist_setting` resolving a different path (it calls
`config_file_path` like the test); the login hosts
(`RouteTestHost::persist_setting` is a no-op, and the direct write in
`browser_login_completion_line` needs `token_saved: true`). The config root
moving mid-test is NOT ruled out: `hjkl_xdg::config_dir` reads
`XDG_CONFIG_HOME`, which `with_test_env` swaps, so a test that writes config
without taking its lock resolves into whichever root is swapped in — see
[Unlocked siblings and `with_test_env`](#unlocked-siblings-and-with_test_env).
Still unexplained. The test now reports the file's contents when the save
unexpectedly succeeds, so the next failure shows what rewrote it — or, as a
`NotFound` read error, that the file was deleted, which `read_config_doc` would
also let succeed (a missing file reads as an empty document). Not reproduced
2026-10-19: 25 back-to-back parallel runs of `cargo test -p hrdr-app --lib` on
Windows all passed (179 tests each), so it likely needs the load of the full
workspace suite, like the other flakes recorded here. That same day one
`cargo test --workspace` run failed 4 of the hrdr-app lib tests (175 passed; the
binary took 59s against ~5s alone), but the output was filtered away before the
names were read, so whether this test was among them is unknown; the next four
workspace runs, logged in full, were all green. Next time, run with
`--no-fail-fast` into a log file. Four more full `--no-fail-fast` workspace runs
on 2026-10-20, logged, passed every hrdr-app test (one failed only a `watch`
test, since fixed).
