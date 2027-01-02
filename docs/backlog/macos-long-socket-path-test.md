# An `hrdr acp` test can exceed the macOS socket path limit

2027-01-02

**Open:** `a_session_started_by_hrdr_mcp_loads_in_hrdr_acp` failed once on macOS
CI, in the leak guard's `cargo test` rerun on `31d5ec4`: `session_start`
answered "bind session owner endpoint: path must be shorter than SUN_LEN". It
passed in the same job's main nextest run. The commit's code changes touch no
socket or temp path.

**Likely cause (inferred):** the session owner's socket sits under the test's
temp dir, which is longer under the guard, and its length varies with what is in
the name, such as a process id. That would make the failure come and go.

**What it takes:** print the socket path's length in both runs to confirm, then
give the test a short root. Check too whether a real session can hit the limit
with a long temp or runtime dir, and whether hrdr falls back to a shorter path.
