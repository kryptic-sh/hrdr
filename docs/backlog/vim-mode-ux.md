# Vim mode — proper support

Raised 2026-10-18 (owner); five changes decided 2026-12-18. Each lands with an
`app::e2e::keys::vim_*` test, and the vim section of
`docs/tui-guide.md#keybindings` is updated in the same change.

**Open:** each item below changes behaviour `docs/tui-guide.md` already
describes (`[read]` = from the code):

1. [read] Mode indicator and showcmd: draw the mode indicator and pending
   keys/`"recording @a"`/Replace mode in the status bar; `mode_label()` is never
   drawn, labels say SELECT for VISUAL, and Replace mode reports as Insert. S–M;
   verify a render shows `-- INSERT --` after `i`.
2. [read] Ctrl+C in Insert: make `Ctrl+C` act as `Esc` in vim Insert without
   losing the draft (it currently clears the input box in every mode). S.
3. [read + ran] Start mode and mode after submit: start (and return after
   submit) in Insert; the engine starts in Normal and `set_content("")` after a
   submit leaves it there, so every message starts with `i`. `Alt+Enter` submits
   from Insert while `Ctrl+Enter` stays the always-submit chord. S.
4. [read] Clipboard register: only `"+`/`"*` touch the OS clipboard (needs a
   host flag or hjkl option); today every yank/delete writes it via
   `record_yank_to_host`. S–M.
5. [read] Arrows in a multiline draft: in Insert, `Up`/`Down` move inside a
   multiline draft and walk history only at its first/last line (today Up/Down
   always walk history — cleared under Correctness 2026-08-05 half B). S.

**Evidence:** `crates/hrdr-editor/src/lib.rs` (`VimEngine`, `mode_label`),
`crates/hrdr-editor/src/host.rs`, `crates/hrdr-tui/src/app/keys.rs`,
`crates/hrdr-tui/src/app/e2e/keys.rs`, hjkl-vim `record_yank_to_host`.
