# Owner-only DACL on Windows credential and session files

Raised 2026-12-21 (owner decision).

**Open:** build an owner-only DACL in `hrdr-llm` through `windows-sys` (a new
dependency of that crate) for the files `hrdr_llm::owner_only_options` opens,
and update its doc comment, which states the inherited-ACL guarantee. Today hrdr
sets no explicit ACL on any file it writes on Windows.

**What it takes:** Windows-only implementation and CI verification;
`docs/security.md#hardening-notes`.
