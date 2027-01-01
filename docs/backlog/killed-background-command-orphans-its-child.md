# A killed background command leaves its child running and its output lost

2027-01-01

Reported by a peer hrdr session (2027-01-01): a `shell` call with
`background: true` that hits the default 300-second `timeout_secs` is killed,
but the child it started (a `gatr job` gate, a `gh run` watch) survives
orphaned, keeps holding the Cargo lock or the run, and its output is gone —
nothing can read it back.

**Open:** for the watch/verify command types the default timeout is too short (a
CI gate or a cold build runs past five minutes), and a killed call reports
nothing about what is still running.

**What it would take:** raise the default `timeout_secs` for `type: "watch"` /
`"verify"` shell calls (or refuse a watch/verify call that does not set one),
and have the killed-call result name any child process id still alive so the
agent can wait on or stop it. Check the same for the sub-agent path.

**Evidence:** the `shell` tool's background command handling
(`crates/hrdr-tools/src/tools/shell/background.rs`), its timeout path, and the
`gatr job` orphan seen in `gatr status`.
