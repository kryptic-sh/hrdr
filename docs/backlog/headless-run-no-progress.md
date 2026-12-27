# `hrdr run` does not notice a run that makes no progress

Raised 2026-12-27.

**Open:** a `hrdr run` coder on a small reasoning model spent almost two hours
in thought without writing anything: about 28,000 reasoning tokens in a step,
twice, a context of 376,000 tokens, the same files read again, no file changed,
no error and no end.

Whether a headless run should notice that it makes no progress (reasoning per
step, repeated reads, no edit in a writing agent) and then nudge the model, or
stop with an exit code of its own.

**What it takes:** the decision on the signals and on nudge or stop, then the
check and tests. `RepeatGuard` (`turn_loop/repeat.rs`) sees only the same call
made in a row.

Related: [headless-run-output-gaps](headless-run-output-gaps.md),
[headless-review-ergonomics](headless-review-ergonomics.md).
