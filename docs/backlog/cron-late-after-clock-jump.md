# A cron fire is late after a clock jump or a suspend

Raised 2026-10-20; decided 2026-12-23: ship the chunked sleep.

**Open:** `run_scheduler` computes the wait from
`next_fire(ZonedDateTime::now())` and does one `tokio::time::sleep(wait)`. The
wall clock moving during the sleep (a manual change, an NTP step) or a suspend
the monotonic clock does not count delivers the one pending fire late, never
dropped. Decided: sleep in bounded chunks and re-check the wall clock to cap
lateness. Nothing in a test can move the clock, so it ships without a test that
shows the move.

**What it takes:** the chunked sleep in `cron.rs`; DST is already unaffected
(`docs/tools.md#cron`).
