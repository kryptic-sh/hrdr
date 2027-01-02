# Remove the macOS linker warning's allow

2027-01-02. `crates/hrdr-agent/src/lib.rs` allows `linker_messages` in macOS
test builds, because ld warns that the test binary's `__eh_frame` is over 16 MB
([known issue](../known-issues.md#ld-warns-that-__eh_frame-is-too-large)). The
allow hides every other linker warning from that binary too.

What it takes: drop the allow and run CI's macOS job, once the runner image has
a newer Xcode or the test binary has shrunk. If ld no longer warns, delete the
allow, the known issue and this item together.
