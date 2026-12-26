# A read-only `hrdr run` cannot build or test the project

2026-12-26.

**Open:** a reviewer run (`--agent reviewer`, read-only sandbox) is asked to
check a change but cannot run its tests. Three writes are refused, each with
`Permission denied (os error 13)`:

- the project's build directory (`target/debug/.cargo-build-lock`);
- the state directory of a job queue such as `gatr`, so a build cannot take its
  turn either;
- the folder that hrdr's own tests create in the system temp directory
  (`hrdr-test-ipc-<pid>`), which stops the test binary before `main`.

Reviewers then trace the tests by reading, or build into their private scratch
folder ([scratch-folder-uses-ram](scratch-folder-uses-ram.md)).

**What it takes,** one of these: a list of extra writable folders for a
read-only run (`sandbox_writable_roots` exists, but the `SandboxMode::Read` arm
that builds `SandboxPolicy` ignores it); a build directory under the cache
folder that a read-only run may write; or a sentence in the reviewer prompt that
builds need a write-capable run, so that no steps are spent on finding out.

**Evidence:** the refusals appear in the output of many review runs on
2026-12-26 (hrdr 0.35.0, Linux). On the tree, `read` grants only the private
scratch root (`crates/hrdr-tools/src/sandbox.rs`), where a writable folder would
be added; the test folder is `ipc_parent_for`
(`crates/hrdr-test-support/src/lib.rs`); the reviewer prompt is
`REVIEWER_PROMPT` (`crates/hrdr-agent/src/delegation/profiles.rs`).
