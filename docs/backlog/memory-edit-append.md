# `memory_edit` has no append, so every incremental fact rewrites the whole body

2027-01-02. From reading the recent hrdr, crcbl and infr session logs.

## What is open

`memory_edit.body` replaces the whole body, so adding a line to a memory means
`memory_view` first and re-emitting 1–6 KB. All 80 `memory_edit` calls in those
sessions sent a complete body (about 276 KB of text); one memory was rewritten
23 times in a session, another 9–11 times. Most edits were preceded by a
`memory_view` of the same memory; 40 of 122 write/edit calls were blind.

## Options

- Add an optional `append` body property to `memory_edit` that appends a
  paragraph after the stored body, keeping `body` as the replace path, plus one
  line in the description ("use `append` to add a dated update instead of
  resending the body").
- Or leave the tool as is and lean on the prompt; cheaper, but the churn stays.

Needs a decision (new parameter surface) — the implementation is small.
