//! Process-level coverage for `hrdr acp`: the real binary driven by the real
//! `AcpClient` against the mock OpenAI-compatible endpoint, with isolated
//! HOME/XDG directories and a captured stdout stream.
//!
//! The shared spawn harness lives in `harness`, the mock endpoint in the
//! suite-wide `common` module, and the tests are grouped by feature area.

extern crate hrdr_test_support;

#[path = "../common/mod.rs"]
mod common;

mod cancel;
mod harness;
mod initialize;
mod notices;
mod permissions;
mod prompt;
mod sessions;
mod subagents;
