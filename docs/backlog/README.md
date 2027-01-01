# Backlog

Items are ordered by importance, most important first (top to bottom). New work
goes into the work queue or its area section at the right priority position.

## Waiting on the owner

- [A status request to a running sub-agent gets no answer until it finishes](running-subagent-status-reply.md)
- [The TUI is unreadable on a light terminal](tui-light-terminal-theme.md)
- [Tool summaries and the question page hide what matters](tui-tool-lines-and-questions.md)

## Next

The work queue, most important first. Focus (owner, 2027-01-01): finish the
shared transcript core and make the TUI and hub share the logic through it, with
TUI front-end/UI polish mixed in.

- [The todo tools allow only one `in_progress` item](todo-tools-allow-one-in-progress.md)
- [A long cwd breaks the session autosave with ENAMETOOLONG](session-file-name-derives-from-full-cwd.md)
- [Make the hub PWA work well on a phone](hub-mobile-ux.md)
- [TUI layout style: comfy and compact](tui-layout-style-comfy-compact.md)
- [Colour schemes modelled on the big AI harnesses, and following the focused model](harness-themes.md)
- [The hudr status row shows no cost or balance](hudr-status-bar-usage.md)
- [The `/usage` page shows no graphs](usage-page-graphs.md)
- [Show the session name on the right of the input box](session-name-in-input-padding.md)
- [The hub update banner prints full commit hashes](hub-update-banner-short-hashes.md)
- [The README screenshots predate the recent TUI changes](readme-screenshots-stale.md)
- [A screenshots doc showcasing the TUI and the hub](screenshots-doc.md)
- [The statusline e2e row comparison fails when the cwd line wraps](statusline-e2e-row-differs-when-cwd-wraps.md)
- [Shared transcript core across TUI, hub PWA and future renderers](shared-transcript-core.md)
- [Transcript core S4-B: serve the wasm module to the PWA (CSP, MIME, service-worker versioning, loader, browser tests)](../plan/transcript-core.md)
- [Transcript core Slice 6: the PWA renders from the shared core view model (the hub FE stays a shell)](../plan/transcript-core.md)
- [Full hub ↔ TUI parity](../plan/hub-tui-parity.md)
- [Activity summary expands to a full fan-out instead of a member list](tui-activity-summary-member-list.md)
- [The running-turn line only says "writing / running tools / waiting"](tui-running-line-descriptive.md)
- [The activity summary line shows a spinner and in-progress work](tui-activity-summary-completed-only.md)
- [Transcript core Slice 5: hub durable transcripts use the shared session format](../plan/transcript-core.md)
- [Expanded activity summaries have no background of their own](tui-expanded-summary-background.md)
- [Background/watch rows read badly: long command labels fight the log line](tui-background-rows-layout.md)
- [Group thinking and tool calls into transcript sections in the hub PWA](thinking-tool-grouping.md)
- [Custom hub renderers for every tool call (including todo diff styling)](hub-tool-call-renderers.md)
- [The hub does not mark queued messages](hub-queued-message-markers.md)
- [Sliding color-pulse animation on the active thinking/working spinner line](tui-spinner-line-color-pulse.md)
- [Truncate large diffs to transcript height with click-to-open full diff window](tui-truncated-diff-popup.md)
- [Transcript core Slice 7: cross-UI parity drift guard](../plan/transcript-core.md)
- [Transcript core Slice 2 rest: hub on `SessionStore`](../plan/transcript-core.md)
- [Hub transcript: durable history, backfill on connect, bounded initial load and lazy loading](hub-durable-history.md)
- [Hub mobile UX parity: sticky header, icon send button, web/mobile-first TUI parity](hub-mobile-ux-parity.md)
- [Hub desktop composer: match the TUI key bindings](hub-desktop-enter-sends.md)
- [Hub transcript scrolling jitters on fast mobile swipes](hub-mobile-scroll-jitter.md)
- [Hub attachments: upload images and documents from the PWA](hub-attachments.md)
- [Grok (xAI) provider and `grok-acp` preset](grok-xai-provider-and-grok-acp.md)
- [Rate limits hit by bursts of parallel sub-agent requests](rate-limit-pacing-across-provider-requests.md)
- [`ask` blocks the turn; questions should be non-blocking and queued](non-blocking-ask-queue.md)
- [The retry notice's countdown never moves](retry-notice-countdown-does-not-tick.md)
- [Agent messages render as expandable summary lines](peer-message-summary-lines.md)
- [Hub restart or Reset duplicates historical events](hub-restart-reset-duplicate-events.md)
- [One session seam](../plan/agent-seam.md)
- [One unified message router](unified-message-router.md)
- [One typed input queue for slash commands and the owner's ordering rules](input-queue.md)
- [hrdr as an ACP agent: `hrdr acp`](hrdr-as-acp-agent.md)
- [Hub child-session follow-ups (hub-tui-parity Slice 6)](hub-child-session-followups.md)
- [Terminal migration from crossterm to ttyr](terminal-migration-ttyr.md)
- [Session metadata and lifetime stats](../plan/session-stats.md)
- [Sub-agent report context after main compaction](../plan/subagent-compaction-context.md)
- [Prompt on demand: move procedural guidance into built-in skills](../plan/prompt-on-demand.md)
- [Delete the back-compat paths that break “no migration before 1.0”](back-compat-paths-removal.md)
- [`AgentEntry.model` still splits the model identity](agent-entry-model-ref.md)

## CI and dependencies

- [CI does not check the minimum Rust version](ci-minimum-rust-version.md)
- [Dependency updates that wait for their own change: hjkl 0.49 and the hub page](dependency-updates-waiting.md)
- [Fold the shared `kryptic-sh/actions` templates into `fuzz.yml` and add miri](fold-shared-actions-into-fuzz-and-miri.md)
- [The packaged README links to docs the packages leave out](packaged-readme-dead-links.md)
- [Dependency majors waiting for their own change: `windows-sys` 0.61 → 0.101](windows-sys-major-upgrade.md)

## CLI and completions

- [Config include support and default `hrdr.local.toml` override](config-include-and-local-override.md)
- [Headless `hrdr run --agent reviewer` ergonomics: progress, step cap, and jail git inspection](headless-review-ergonomics.md)
- [`hrdr run` does not notice a run that makes no progress](headless-run-no-progress.md)
- [`hrdr run` output hides why a call failed and joins messages](headless-run-output-gaps.md)
- [One man page per subcommand](man-page-per-subcommand.md)
- [Scope every CLI flag to the commands that use it](scope-cli-flags-per-command.md)
- [Starting the TUI without a terminal exits 0 and says nothing](tui-without-terminal-exits-silently.md)

## Commands and skills

- [Command-agnostic sub-argument completions for all slash commands](command-agnostic-completions.md)
- [Move `cli`, `deps`, `ci` and `tickets` to skill bundles](commands-cli-deps-ci-tickets-to-skills.md)
- [Slash command to change sub-agent concurrency limits](slash-limit-subagent-caps.md)
- [`/memories` slash command to view saved memories](slash-memories.md)

## Docs and plans

- [Comments, docs and private rustdoc on the wrong item; whether CI documents private items](comments-and-rustdoc-cleanup.md)

## Hub

- [Hub server CLI config-file loading](hub-cli-config-loading.md)
- [The hub client's outbox evicts tool events behind streamed deltas](hub-client-outbox-evicts-tool-events.md)
- [Hub client `recv_command` closed-vs-taken states](hub-client-recv-command-closed-vs-taken.md)
- [Hub: a status for disconnected nodes](hub-disconnected-node-status.md)
- [Hub transcript: durable history, backfill on connect, bounded initial load and lazy loading](hub-durable-history.md)
- [More UX points on the hub page](hub-page-ux-points.md)
- [The hub does not mark queued messages](hub-queued-message-markers.md)
- [No reasoning stats when a model emits no reasoning text](hub-reasoning-stats-without-text.md)
- [Remote slash and `!` command output is not captured remotely](hub-remote-slash-and-shell-output.md)
- [Hub session-list push stream and an offline-transition signal for open streams](hub-session-list-and-offline-signal.md)
- [Hub PWA reuses finished tool cards when a provider repeats tool-call ids](hub-tool-item-key-reused-id-overwrite.md)

## Messaging and transcript

- [Steer naming and the two wire formats](steer-naming-and-wire-formats.md)

## Performance and research

- [Perf: consider running the TUI/render off the main thread from the transcript core](perf-tui-render-thread.md)
- [`replace` refuses the argument names that `edit` uses](replace-refuses-edit-argument-names.md)
- [Truncation caps: one experiment](truncation-caps-second-round-trip-experiment.md)

## Prompt and memory

- [Delegating prompt tells a main agent to message without the messaging tools](delegate-prompt-when-messaging-is-disabled.md)
- [Compaction: summarize only what would be lost, and nudge afterwards](compaction-summary-and-nudge.md)
- [Memory: flag what may be out of date](memory-drift-detection.md)
- [Standing `feedback` memories are injected as a one-line index only](memory-feedback-bodies-not-injected.md)
- [Prompt introspection is missing](prompt-introspection-missing.md)
- [Four prompt rules that would have caught review findings](prompt-rules-from-reviews.md)
- [Saving facts: stated facts land half the time, and machine facts are forgotten between runs](saving-stated-and-machine-facts.md)
- [The last request at the step limit misses the whole prompt cache](step-limit-wrap-up-loses-cache.md)

## Providers and usage

- [Provider error hints: a 401, a MediaError and a spend limit that do not say what to do](provider-error-hints.md)
- [`infr serve` API: context-full end, prompt_cache_key, capabilities, branch testing](infr-serve-api.md)
- [Command Code cache-auto](command-code-cache-auto.md)
- [Full ACP support for every ACP provider](full-acp-provider-support.md)
- [Live-provider smoke tests: image/PDF and head-only summarization left](live-provider-smoke-tests.md)
- [Native `gemini://` API-key provider](native-gemini-provider.md)
- [OAuth refresh-save failure is silent; drop unused re-exports](oauth-refresh-save-warning-and-reexport-removal.md)
- [Read OpenCode Go's usage route](opencode-go-usage-route.md)
- [Provider-named replay fields in session JSON](provider-replay-fields.md)
- [Full review of the provider seams](provider-seam-review.md)
- [Key the `reasoning_content` replay on the field](reasoning-content-keyed-on-field.md)
- [Whether an undecodable stream event is retried depends on what it quotes](stream-decode-error-quotes-decide-retry.md)
- [The usage ledger loses the next entry after a torn tail](usage-ledger-torn-tail.md)
- [`/usage` rows: hide cost when nothing is priced; label OpenRouter calendar periods correctly](usage-rows-and-labels.md)

## Refactors and file sizes

- [File-size and duplication cleanups: files near 1,500 lines, headless tests past 3,000, `handle_connection` and TTL eviction](file-size-cleanups.md)
- [`apps/hrdr/src/main.rs` becomes a thin entry point](main-rs-thin-entry-point.md)
- [Storage leaks for a future database backend](storage-leaks-db-backend.md)

## Sandbox and security

- [`cargo audit` / `cargo deny` cannot lock `~/.cargo/advisory-db` under `--sandbox write`](cargo-audit-advisory-db-writable-root.md)
- [Jail: load skills and read the git history](jail-scope.md)
- [`ProcessGroup` kills by number without checking the leader](process-group-guard-leader-check.md)
- [A read-only `hrdr run` cannot build or test the project](read-only-run-cannot-run-checks.md)
- [A read-only run's scratch folder can fill RAM](scratch-folder-uses-ram.md)
- [`/trust` and `/trust revoke`; no way to answer the trust question mid-session](trust-commands-and-modal.md)
- [Owner-only DACL on Windows credential and session files](windows-owner-only-dacl.md)

## Sessions and persistence

- [A session or run snapshot fails as a whole on one unreadable record](tolerant-session-reads-with-warnings.md)
- [A unit `MessageOrigin::Summary` cannot load as the current newtype variant](legacy-summary-origin-shape.md)
- [Long-running session memory growth](session-memory-growth.md)
- [Run state split across overlapping fields](background-task-state-enums.md)
- [A parked call's cancelled end can land in the next session's log](parked-call-cancelled-end-next-session-log.md)
- [A session switch can drop the queued save of the session left](queued-save-dropped-on-session-switch.md)
- [A sub-agent refused at the last moment can leave a file](refused-spawn-leftovers.md)
- [A resume while the agent lock is busy leaves restored sub-agent runs view-only](restored-subagent-runs-view-only-after-busy-resume.md)
- [`/resume <name>` takes the text as an id first](resume-takes-an-id-before-a-name.md)
- [Session transcripts grow forever across compactions](rolling-compaction-transcripts.md)
- [Session search is missing](session-search-missing.md)
- [A sub-agent pane's watched-file notices and diffs are lost on resume](subagent-watched-file-notices-lost-on-resume.md)
- [The turn retry has no place in the session seam](turn-retry-in-agent-seam.md)
- [Nudge the main agent when a newer hrdr version is installed](update-nudge.md)

## TUI and editor

- [The activity summary line shows a spinner and in-progress work](tui-activity-summary-completed-only.md)
- [The running-turn line only says "writing / running tools / waiting"](tui-running-line-descriptive.md)
- [Background/watch rows read badly: long command labels fight the log line](tui-background-rows-layout.md)
- [TUI output that could read better: a polish pass over the formatters](tui-output-polish-pass.md)
- [Clipboard: text wins over a picture](clipboard-prefers-image-over-text.md)
- [`CommandHost` cleanup: test-only default bodies and a dead `show_as_user` branch](command-host-cleanup.md)
- [The end of a compaction can show up in the next session](compaction-end-after-new.md)
- [Ctrl+Enter cannot interrupt a focused sub-agent](ctrl-enter-interrupts-subagent.md)
- [Detaching a running call: live log routing](detaching-running-call-live-log-routing.md)
- [Colour codes in command output show as escape characters](escape-codes-in-command-output.md)
- [Durable session-scoped error/warning panel (`F2` + `/errors`)](durable-error-warning-panel.md)
- [hudr status row: compatibility shapes, a row that grows, and a panicking runner](hudr-status-row.md)
- [The single `turn_handle` slot: a main turn over a sub-agent compaction, and per-pane cancellation](single-turn-handle.md)
- [`/temp` and `/effort` report before their queued change has run](temp-effort-report-before-change.md)
- [Show generation performance stats without verbose mode](tui-perf-stats-without-verbose.md)
- [Small UX points in the TUI](tui-small-ux-points.md)
- [Sliding color-pulse animation on the active thinking/working spinner line](tui-spinner-line-color-pulse.md)
- [Truncate large diffs to transcript height with click-to-open full diff window](tui-truncated-diff-popup.md)
- [Vim mode: Enter scrolls the first line out of the box](vim-box-hides-the-first-line.md)
- [Vim mode: the input cursor sits on the last column instead of wrapping](vim-mode-cursor-at-wrapped-line-end.md)
- [Vim mode — proper support](vim-mode-ux.md)
- [Expanded activity summaries have no background of their own](tui-expanded-summary-background.md)
- [Activity summary expands to a full fan-out instead of a member list](tui-activity-summary-member-list.md)
- [A TUI resume does not re-apply the persisted agent profile](tui-resume-does-not-reapply-agent-profile.md)

## Testing and flakes

- [Leak guard gaps: Windows `disallowed-methods` tripwire and empty `hrdr-scratch-<pid>-*` dirs](leak-guard-gaps.md)
- [macOS end-to-end tests for the strict Seatbelt profile](macos-seatbelt-e2e-tests.md)
- [The model-switch e2e window tracks the prompt's size by hand](model-switch-e2e-window-derived.md)
- [Test-only OAuth token-endpoint override](oauth-token-endpoint-override.md)
- [Rebirth e2e test fails under thread-parallel `cargo test`](rebirth-e2e-test-thread-parallel-flake.md)
- [Tests that a slow machine can turn red, or green for nothing](short-limits-in-tests.md)
- [One shared env lock for tests](test-env-locks.md)
- [Unattributed flakes: tool round, nextest shell/watch, native pipe, messaging/IPC, PowerShell timeout, config mutation](unattributed-flakes.md)
- [Vim halves of completion tests do not press Enter in the popup](vim-tests-of-enter-in-the-popup.md)

## Tools and capabilities

- [A linked todo is not closed when the agent it waits on is released](agent-release-closes-linked-todo.md)
- [A killed background command leaves its child running and its output lost](killed-background-command-orphans-its-child.md)
- [The prompt promises shell guardrails that yolo mode turns off](prompt-promises-shell-guardrails-yolo-skips-them.md)
- [Agent identity awareness: tell the model its `provider://model`, and report the spawned sub-agent's model](agent-identity-awareness.md)
- [`ask` tool follow-ups](ask-tool-followups.md)
- [The CI gate command is cut at a `|` inside quotes](gate-command-split-at-quoted-pipe.md)
- [gatr: say which hrdr session a job belongs to, and name job sizes](gatr-session-and-sizes.md)
- [Goal re-set cadence: avoid full-text re-sets to bump a counter](goal-reset-cadence-minor.md)
- [`grep` still reads each file under the cap whole](grep-reads-under-cap-files-whole.md)
- [Image and document input: pasted file paths become `@path` mentions and `read` supports media](image-document-input.md)
- [LSP `auto` recovery and a `/lsp restart` command](lsp-restart-command.md)
- [Profile tool checks at load: alias other harnesses' names, refuse no-search-tool profiles](profile-tool-checks.md)
- [Main-agent tool to switch the model on a sub-agent](subagent-model-switch-tool.md)
- [Tool renames and splitting messaging tools by destination](tool-renames-and-messaging-split.md)
- [The truncated-output notice still assumes `read` and a search path](truncation-notice-names-grep-tool.md)
- [Project cargo aliases (`cargo fmtv`) are invisible to the check classifier](verify-cargo-alias-format.md)
- [The verification ledger keeps only the strongest check in a chained command](verify-ledger-chained-checks.md)

## Parked

- [Speech: speech-to-text and text-to-speech](speech-stt-tts.md)
- [Image generation: parked](image-generation-scope.md)
- [`/buddy` companion](buddy-companion.md)
- [Windows multiline paste: the owner's hand check](windows-multiline-paste-hand-check.md)
- [Which peer-comparison features to build](peer-comparison-features.md)
- [OpenAI OAuth usage-dashboard parity with Codex](openai-usage-dashboard-parity.md)
