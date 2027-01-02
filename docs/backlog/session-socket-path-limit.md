# A long runtime or temp dir stops a session owner from binding

2027-01-02

**Open:** a session owner's Unix socket path has a fixed limit (`SUN_LEN`), and
`default_parent` (`crates/hrdr-agent/src/session_host/ipc.rs`) has no shorter
fallback on Linux or other non-macOS Unix: it builds on `$XDG_RUNTIME_DIR`, else
the temp dir. With a long one, starting a session fails with "bind session owner
endpoint: path must be shorter than SUN_LEN". macOS is not affected, since it
always uses a short directory under `/tmp`.

**What it takes:** fall back to a short per-user directory when the socket path
would not fit. Every process has to pick the same one, or peers stop finding
each other.
