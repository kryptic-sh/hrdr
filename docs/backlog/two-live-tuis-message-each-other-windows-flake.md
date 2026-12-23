# `two_live_tuis_message_each_other` fails intermittently on Windows CI

Raised 2026-10-29.

**Open:** the receiver is live on the same endpoint and never makes its wake
request; not root-caused, guarded only by the in-process `PeerReady` test.
Decided 2026-12-03: make the wake deterministic or observe a non-timing
condition — not a nextest retry, which turns a red run into a `FLAKY` badge and
can hide the bug — and keep the assertion that the receiver's first model
request carries the message and its provenance. `HRDR_MESSAGING_TRACE_FILE` wake
tracing is attached to the pty test's failure output, so a recurrence shows
where the wake stopped.

**What it takes:** root-cause/attribution of the Windows CI pty failure;
coverage gaps in `docs/messaging.md#coverage-gaps`.
