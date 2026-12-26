# `replace` refuses the argument names that `edit` uses

2026-12-26.

**Open:** `edit` takes `old_string` and `new_string`; `replace` takes `pattern`
and `replace` (`ReplaceArgs` in `crates/hrdr-tools/src/tools/replace.rs`). A
model that has just used `edit` mixes them up. Seen on 2026-12-26:
`mimo-v2.6-flash` called `replace` with `old_string` and `new_string`, was
refused five times in a row, and then went back to `edit`.

**What it takes:** first read what the refusal tells the model, since five
repeats suggest that it does not name the right keys. Then either word it so
that one retry is enough, or give both tools the same names. An alias alone is
not safe: `old_string` is literal text and `pattern` is a regular expression by
default, so the same call would mean something else.
