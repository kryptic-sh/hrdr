# Secondary text in the TUI is too faint

Raised 2026-12-27. Approved by the owner the same day.

**Open:** one colour, `dim`, carries both decoration and text that has to be
read: tool output, error text, diff context, open todos, hints, the trust page.
Measured from the theme files, against the usual minimum of 4.5:1:

| Theme                | On the page | On a command block |
| -------------------- | ----------- | ------------------ |
| tokyonight (default) | 2.76        | 2.35               |
| nord                 | 2.43        | 1.96               |
| dracula              | 3.03        | 2.51               |
| catppuccin-mocha     | 3.36        | 2.57               |
| gruvbox-dark         | 4.02        | 3.16               |

White on red in "Press Ctrl+C again" is 2.65.

**What it takes:** two roles, `muted` (at least 4.5, for text) and `faint`
(borders, the scrollbar), in `crates/hrdr-app/src/palette.rs`,
`crates/hrdr-tui/src/theme.rs` and `ui/tool_render.rs`; dark text on the red
banner; a failed tool's text in the error colour. A test that computes the ratio
for every built-in theme. A user's own theme file without the new keys needs a
rule.
