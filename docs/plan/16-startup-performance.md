# 16 — Instant TUI startup & tail-first session resume

Status: **planned** (recorded 2026-12-16).

## Goal

Make `hrdr`'s interactive TUI paint its first usable frame near-instantaneously
(even in large repositories, with multiple `[[mcp]]` servers, and with long
resumed transcripts) by moving all non-essential I/O and deserialization off the
pre-first-frame path and streaming resumed transcripts tail-first.

## Current pre-first-frame bottlenecks

Today `hrdr_tui::run` enters the alternate screen (`TerminalGuard::enter`) and
then performs several synchronous/blocking operations before painting frame 1:

1. **`app.connect_mcp().await` (`crates/hrdr-tui/src/lib.rs`):** spawns and
   handshakes every configured `[[mcp]]` server synchronously before entering
   `tui::run_loop`.
2. **`app.arm_file_watcher(&cwd)` (`crates/hrdr-tui/src/app.rs`):** initializes
   the recursive filesystem watcher synchronously on the UI thread (slow on
   large repos or warm `target/` trees).
3. **`discover_commands` & `discover_skills` (`crates/hrdr-tui/src/app.rs`):**
   walks ancestor directories synchronously during `App::new`.
4. **`app.auto_resume_latest()` (`crates/hrdr-tui/src/app.rs`):** reads and
   deserializes the entire latest session transcript on disk synchronously
   before first paint.
5. **Eager catalog & syntax-set initialization:** deserializing the `models.dev`
   catalog and `syntect` syntax sets eagerly during `App::new` / `Agent::new`.

## Architecture

### 1. Paint frame 1 first; move startup work to async background tasks

- **`connect_mcp()`:** spawn in the background right after first paint, pushing
  connection notices and updating the toolset via a `TurnMsg` channel (matching
  `spawn_context_probe` and ACP model discovery).
- **`arm_file_watcher(&cwd)`:** move recursive `notify` registration onto a
  background blocking task, attaching the watcher handle once ready.
- **`discover_commands` & `discover_skills`:** populate asynchronously on a
  blocking task after first paint (invalidating completion cache on arrival).
- **Lazy catalog / syntax warming:** warm `models.dev` and `syntect` on a
  background thread or on first use rather than blocking `App::new`.

### 2. Async, tail-first session resume

- Launch the TUI immediately with an empty viewport (showing a brief
  `"resuming session…"` status indicator when `auto_resume` is active).
- Load the latest session on `tokio::task::spawn_blocking`:
  - **Tail-first reading:** read backwards from the end of the session
    journal/file to decode the newest messages first (enough to fill the visible
    viewport + a small scroll buffer), and send them immediately to the TUI so
    the user sees the latest turns right away.
  - **Background backfill:** continue loading older messages in the background
    and prepend them above the viewport while preserving the user's current
    scroll offset (zero viewport jump).
  - **Race safety:** if the user already started typing, submitted a prompt, or
    ran `/new` before the async resume arrives, cancel/discard the stale resume
    cleanly without clobbering their new session.
- Preserve explicit CLI `--model` precedence across async `auto_resume`.

## Phased plan

1. **Background `connect_mcp`, `arm_file_watcher`, `discover_commands`, and
   `discover_skills`.** Move all four off the pre-first-frame path into
   background tasks delivering `TurnMsg` updates, with startup timing metrics
   and regression tests.
2. **Async `auto_resume_latest` with race-safe cancellation.** Paint frame 1
   before disk resume, adopt the resumed session on arrival unless superseded by
   user input or `/new`, and preserve explicit CLI `--model`.
3. **Tail-first reverse transcript reader & viewport-preserving backfill.** Read
   newest turns from the end of the session file first so the latest viewport
   renders immediately, then backfill older history above without shifting
   scroll position.
