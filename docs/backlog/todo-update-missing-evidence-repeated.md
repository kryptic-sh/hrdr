# `todo_update` without `evidence` is repeated instead of corrected

Raised 2026-12-23.

**Open:** in one run about 20 calls failed on "cannot mark an item completed
without `evidence`": the model resent `{"id":1,"status":"completed"}`, for all
items and then one by one, until the repeat guard refused it. The schema and
error both already say evidence is required; the error shows a sample string,
not a whole call. Fix to try: an error that shows the corrected call for the
first item named. Measure on a rerun of the same shape of task.

**What it takes:** `unevidenced_completions` error shape in
`crates/hrdr-tools/src/tools/todo.rs` and a test.
