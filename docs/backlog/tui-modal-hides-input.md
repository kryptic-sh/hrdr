# A full-page popup leaves the composer live and visible

_2027-01-02_, owner report: "when the popup/full page is open, the input box
seems to still be active — it shouldn't; the popup should capture all input, and
the input box should be hidden".

**Open:** while a full-page modal owns the transcript page — the notice popup
(`/help`, `/usage`, `/status`, `/background`, `/background <id>`, the truncated
diff popup), the model/session/theme/effort/command selectors, the login modal
and the `ask` question page — the composer is still laid out and painted under
it, and input still reaches it:

- `crates/hrdr-tui/src/ui/mod.rs` draws the transcript, then the input pane and
  the status bar, on every frame; a modal paints only over the transcript chunk,
  so the input box stays on screen beneath the page.
- `crates/hrdr-tui/src/app/input.rs` `on_paste` only special-cases the login key
  field: a paste while any other modal is open lands in `self.editor`.
- `crates/hrdr-tui/src/app/mouse.rs` `on_mouse` intercepts only the wheel for
  `self.popup`, so a left click under a notice popup falls through to the
  transcript and input click handling (a click on the composer focuses it while
  the page is open).

Keyboard keys are already captured by each modal (see `on_key`'s modal order in
`crates/hrdr-tui/src/app/keys.rs`), so the gaps are drawing, paste and mouse.

**What it would take:** one "a modal owns the page" predicate shared by the draw
and the input paths; while it holds, hide the input pane (decide whether the
status bar row stays — its background-command count is a live control) and route
paste, clicks and wheel to the modal only, swallowing the rest. Tests: an e2e
frame assertion that the composer is not drawn while a popup is open, a paste
that must not reach the editor, and a click that must not focus the composer.
