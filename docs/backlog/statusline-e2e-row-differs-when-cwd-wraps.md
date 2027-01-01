# The statusline e2e row comparison fails when the cwd line wraps

2027-01-01

**Open:**
`app::e2e::statusline::the_status_row_is_flush_against_the_input_box_unless_padded`
(`crates/hrdr-tui/src/app/e2e/statusline.rs`) fails deterministically when
`TMPDIR` is the long symlink path `docs/testing.md` prescribes for the workspace
run ("a temp directory that is a symlink to a long path, as on macOS and Windows
CI"):

```
long=$HOME/.cache/hrdr-longtmp/real/a-rather-long-directory-name-like-the-ones-on-ci-runners/T
mkdir -p "$long"; ln -sfn "$long" "$HOME/.cache/hrdr-longtmp/link"
TMPDIR=$HOME/.cache/hrdr-longtmp/link cargo test --locked -p hrdr-tui --lib -- \
  --exact app::e2e::statusline::the_status_row_is_flush_against_the_input_box_unless_padded
```

It fails 3/3 there with `left: 17, right: 16` for
`"ping one" sits on the same row in both styles`; with the default short
`TMPDIR` it passes. A CPU-loaded box alone does not reproduce it.

**Cause (from the two rendered frames):** with the long temp dir the welcome
header's `cwd` line (`/home/…/hrdr-longtmp/link/.tmpXXXXXX`) wraps to a second
row, so the header block is one row taller (6 rows). That makes the transcript
content 23 rows: the padded harness's viewport (23 rows) holds it exactly and
its header starts at viewport row 0, while the snug harness's viewport is two
rows taller and paints a blank row above the header (content on viewport rows
1..24). So the same content lands one row lower in the snug frame, breaking the
test's premise "a conversation shorter than the viewport draws from its top"
(`statusline.rs` ~541-544) and the row-equality assertion at ~555.

**What it would take:** settle whether the transcript content is meant to be
top-aligned when it fits (the test's premise) or to keep the blank rows it now
gets, then fix whichever side is wrong — the layout in `draw_chunks`
(`crates/hrdr-tui/src/ui/mod.rs`) or the test's expectation — and pin it with
the long-`TMPDIR` run above. Worth checking whether macOS/Windows CI (long temp
paths) hit this too.

**Evidence:** `crates/hrdr-tui/src/app/e2e/statusline.rs`
(`the_status_row_is_flush_against_the_input_box_unless_padded`), found while
gating the v0.40.0 cut on 2027-01-01; it fails identically on `main` because the
cut changes no code.
