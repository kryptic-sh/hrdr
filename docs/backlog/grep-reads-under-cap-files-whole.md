# `grep` still reads each file under the cap whole

Raised 2026-10-14 (low priority).

**Open:** files over `MAX_READ_BYTES` are already named and skipped; the
multiline walk must read whole. The single-line walk still reads each under-cap
file whole (`read_to_string` rejects non-UTF-8 today). Streaming would need a
binary check up front and a ring buffer for `-C`; worth it only if
large-but-under-cap files show up in profiles.

**What it takes:** streaming single-line walk (binary check + ring buffer);
otherwise leave it.
