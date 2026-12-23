# macOS end-to-end tests for the strict Seatbelt profile

Raised 2026-10-20; decided 2026-12-23: add the e2e tests.

**Open:** `seatbelt_profile` (`sandbox/backend_macos.rs`) is tested as text;
only the `write` profile is validated by the kernel on macOS CI
(`docs/sandbox.md#backends`), while the strict `read` profile is compared as
text only. Decided: add macOS end-to-end tests (CI-only, since no Mac is here)
for the strict profile's read refusal and a confined network call.

**What it takes:** macOS CI e2e tests and a gate on them; platform-gated code
gets its verdict only from the macOS run.
