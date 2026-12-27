# A sub-agent refused at the last moment can leave a file

Raised 2026-12-27.

**Open:** when a conversation is cleared while `spawn_background`
(`crates/hrdr-agent/src/delegation/worker.rs`) has just started its worker, the
worker is aborted but not awaited. Its slot is free only a moment later, and
`take_back` removes the `.jsonl` transcript but not a `.json` snapshot that the
worker may have written beside it. On Windows the transcript can still be open,
and then stays as well. Found by reading.

**What it takes:** await the aborted worker, remove both files, and a test that
the slot is free at once and no file is left.
