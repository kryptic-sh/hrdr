# Hub Noise frames allocate a zeroed 64 KiB buffer each

2027-01-01

`HubNoiseWriter::write_bytes` and `HubNoiseReader::read_bytes`
(`crates/hrdr-agent/src/hub/protocol.rs`) allocate
`vec![0u8; NOISE_MESSAGE_MAX_BYTES]` for every frame they send or receive.
Measured at 0.28 µs each, that is about 0.56 µs of the 4.80 µs small-event
loopback upload (11%) and the same per frame on every peer stream, because the
framing lives in `messaging/network/noise.rs`, shared with the peer transport.
The measurements are in `docs/performance.md`, "Node upload path" (the "Left for
the next slot" bullet).

What it would take: a scratch buffer owned by `HubNoiseWriter` and
`HubNoiseReader` — or by the shared framing in `messaging/network/noise.rs` —
and reused across frames. Both halves are single-owner and `&mut self`, so a
field needs no lock, and every use of the buffer is already bounded by the
length snow returns (`&cipher_buf[..n]`, `plain_buf[..n]`), so a reused buffer
needs no per-frame clear unless a caller reads past that length. The peer
transports in `messaging/network.rs` that use the same framing belong in the
slice so the saving is not hub-only.

Options: a scratch field on the two hub structs (smallest change, hub only), or
one shared scratch type in `messaging/network/noise.rs` that both the hub and
the peer framing hold (wider, pays on both paths). No decision waiting on the
owner: it is the performance slot's next candidate.
