# Standing `feedback` memories are injected as a one-line index only

2027-01-01

The project memory index is injected at session start as one line per memory
(its description), and the memory body has to be fetched with `memory_view`. A
standing workflow rule the owner stated in an earlier session — "work hrdr in
batches of 5 parallel worktree slices, light gate per slice, full gate + cargo
clean + local update every 5" — read as a note rather than an instruction, was
not opened before starting work, and the session worked serially until the owner
pointed it out.

Rule that needs a home here: a workflow rule that holds for the project on any
machine belongs in `AGENTS.md` (injected in full), not only in memory. This item
is the harness half.

## What it would take

- Inject the BODIES of `feedback`-type memories (corrections and preferences
  about how to work) at session start, under a size cap, instead of only their
  descriptions, so a stated instruction arrives as an instruction. `reference`
  and `user` memories can stay on-demand.
- Keep the cap honest: a `feedback` memory past it should say so in the index
  rather than be silently truncated.
- A session-start test that a `feedback` memory's body reaches the prompt and a
  `reference` memory's does not.
