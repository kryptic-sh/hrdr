# Warn headless runs before hitting `--max-steps`

2026-12-26.

In headless `hrdr run --max-steps N` coding slices across multi-file changes,
models frequently spend 60–75% of the step budget in read-only exploration and
hit the cap mid-edit (before wiring the final file, running the formatter, or
running tests), requiring a follow-up run to finish.

What is needed:

- Inject a soft pacing reminder (e.g. at ~75% of `--max-steps`, or when ~3–5
  steps remain) telling the model how many tool rounds are left so it
  prioritizes finishing edits, formatting, and verification rather than starting
  another exploratory sweep.
- Keep the existing final wrap-up turn intact when the cap is reached.
