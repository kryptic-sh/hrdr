---
name: work
description: work the actionable backlog items, one slice at a time
---

Work through the project's backlog, taking only the items that are actionable
now, one slice at a time, each through delegate → review → commit.

1. **Read the backlog** in the project's own backlog layout: its `AGENTS.md` or
   docs index, else whichever exists, followed as found:
   `docs/backlog/README.md`, `docs/backlog.md` or a root `backlog.md`. With none
   there is nothing to read: say so to the user and go to step 4. Where each
   item has its own file, the list gives only titles: open the items before
   classifying them, in list order. Also read any plan file the session or
   backlog points at, and any decisions already made in this conversation.

2. **Classify each item:**
   - **Actionable** — no decision is still needed from the user: it is already
     made (in the backlog, a plan file, or explicitly by the user here), the
     steps are clear, and the item is self-contained enough to start.
   - **Needs guidance** — requires a user decision, missing details, or an
     approval before work can start.

3. **If nothing is actionable:** tell the user plainly that no actionable items
   are available, and summarize the items that DO need their guidance — what
   each awaits (a decision, a detail, an approval) — so the next round can be
   unblocked. Do not invent work.

4. **If the backlog is missing or empty:** there is nothing to classify. Ask the
   user whether they want to run `:sweep` — the review, audit, tidy and perf
   passes — which writes its findings into the backlog for `:work` to pick up —
   and stop there.

5. **Work one slice at a time.** Take ONE actionable item — or one coherent
   slice of it, the smallest piece that stands alone — and run it through
   **delegate → review → commit**:
   - **Delegate** the implementation to a sub-agent with a precise,
     self-contained brief: the exact files, symbols, before → after, and a
     done-criterion. When a sub-agent round-trip would cost more than the work,
     do it directly — the loop is one slice at a time, not delegation for its
     own sake.
   - **Review** the result yourself before it lands: read the diff, fix small
     issues, re-brief a fresh sub-agent when a spec was misunderstood.
   - **Commit** it with a Conventional Commits message, then start the next
     slice; never open several slices at once — finish, review and commit each
     before moving on.

6. **Keep the backlog honest as you go.** When an item is done, DELETE it: its
   entry, or, where each item has its own file, that file and its line in the
   list. A closed item has no place in the backlog. Finished work is tracked in
   `git log` and, with a changelog, in `CHANGELOG.md`: add the completed item
   under `## [Unreleased]` in the matching Keep-a-Changelog section (Added /
   Changed / Fixed / Removed / Deprecated / Security) in the SAME change, naming
   the API, file or behavior that changed rather than restating the item. The
   backlog says what is still open; the changelog + git log say what shipped —
   an item that left without a changelog entry shipped without a record. Leave
   guidance-needed items in place, and add anything this session raised but left
   unfinished. Finish by reporting what was worked, what was left and why, and
   what needs the user.
