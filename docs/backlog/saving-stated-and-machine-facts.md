# Saving facts: stated facts land half the time, and machine facts are forgotten between runs

Raised 2026-12-23.

**Open:** two prompt/memory placement gaps:

- Memory: stated facts are saved only in half the runs. The placement rule is in
  `docs/prompt.md#memory-placement`; corrections about the project and stated
  machine facts were still missed in half the measured runs (misses were
  unsaved, not misfiled). Needs prompt-tuning work or explicit acceptance;
  measure a revised placement text (or accept the current rate); the measurement
  table and its details stay in `docs/prompt.md#memory-placement`.
- A brief's machine facts are forgotten between runs: a run formatted markdown
  with the `prettier` on PATH, an older version that adds stray blank lines,
  although earlier briefs named the right one. A project memory would have
  carried it. What it takes: automate carrying brief-provided machine facts into
  project memory, or deliberately rely on the model saving them; the fact is
  recorded under `docs/prompt.md#memory-placement`.
