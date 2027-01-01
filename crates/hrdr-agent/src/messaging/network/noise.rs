//! Noise IK handshake and encrypted, length-prefixed framing over a byte
//! stream, shared with the hub protocol.

use std::io;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::{
    PeerTrust,
    TrustedPeer,
};
use crate::messaging::identity::{
    NOISE_KEY_LENGTH,
    NoiseKeypair,
};

/// Noise IK handshake pattern used by the TCP transport.
pub const NOISE_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Handshake prologue binding the Noise transcript to hrdr's network protocol.
const NOISE_PROLOGUE: &[u8] = b"hrdr-net-v1";

/// Maximum encrypted Noise message size permitted by the Noise specification.
pub const NOISE_MESSAGE_MAX_BYTES: usize = 65_535;

/// ChaCha20-Poly1305 AEAD authentication tag length in bytes.
const NOISE_TAG_BYTES: usize = 16;

/// Maximum plaintext bytes carried in a single Noise transport message.
pub const NOISE_CHUNK_MAX_BYTES: usize = NOISE_MESSAGE_MAX_BYTES - NOISE_TAG_BYTES;

/// Maximum logical frame size (in bytes) over the Noise stream.
///
/// Accommodates a full 64 KiB [`MAX_MESSAGE_BYTES`] body plus JSON framing,
/// [`SignedEnvelope`] metadata, and session/child certificates while remaining
/// strictly bounded.
///
/// [`MAX_MESSAGE_BYTES`]: crate::messaging::protocol::MAX_MESSAGE_BYTES
/// [`SignedEnvelope`]: crate::messaging::identity::SignedEnvelope
pub const NETWORK_FRAME_MAX_BYTES: usize = 128 * 1024;

/// Length of the 4-byte big-endian frame length prefix.
pub(crate) const LENGTH_PREFIX_BYTES: usize = 4;

/// One reusable buffer for a maximum-size Noise transport message.
///
/// A stream half keeps one for its lifetime so framing neither allocates nor
/// zeroes [`NOISE_MESSAGE_MAX_BYTES`] on every frame. Every caller slices it to
/// the length snow returns (`&buf[..n]` or `buf[..n]`), so bytes left by the
/// previous frame are never read and the buffer is not cleared between frames.
pub(crate) struct NoiseBuffer {
    bytes: Vec<u8>,
}

impl NoiseBuffer {
    /// Allocates the zeroed buffer once, for the stream's lifetime.
    pub(crate) fn new() -> Self {
        Self {
            bytes: vec![0u8; NOISE_MESSAGE_MAX_BYTES],
        }
    }
}

impl AsMut<[u8]> for NoiseBuffer {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

pub(crate) fn noise_params() -> snow::params::NoiseParams {
    NOISE_PATTERN
        .parse()
        .expect("NOISE_PATTERN is a valid Noise IK parameter string")
}

pub(crate) async fn write_raw_frame_inner<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    payload: &[u8],
    max_len: usize,
) -> io::Result<()> {
    if payload.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wire frame exceeds byte limit",
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wire frame length overflow"))?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

pub(crate) async fn write_raw_frame<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    payload: &[u8],
    max_len: usize,
    deadline: Duration,
) -> io::Result<()> {
    timeout(deadline, write_raw_frame_inner(stream, payload, max_len))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing network frame"))?
}

pub(crate) async fn read_raw_frame_inner<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    max_len: usize,
) -> io::Result<Vec<u8>> {
    let mut header = [0u8; LENGTH_PREFIX_BYTES];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wire frame exceeds byte limit",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

pub(crate) async fn read_raw_frame<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    max_len: usize,
    deadline: Duration,
) -> io::Result<Vec<u8>> {
    timeout(deadline, read_raw_frame_inner(stream, max_len))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out reading network frame"))?
}

/// Authenticated, encrypted TCP stream in Noise IK transport mode.
pub(crate) struct NoiseStream {
    pub(super) stream: TcpStream,
    pub(super) transport: snow::TransportState,
    scratch: NoiseBuffer,
}

impl NoiseStream {
    /// Perform the initiator side of a Noise IK handshake, pinning the
    /// responder's 32-byte X25519 static public key.
    pub(crate) async fn handshake_initiator(
        mut stream: TcpStream,
        local_keypair: &NoiseKeypair,
        remote_public_key: &[u8; NOISE_KEY_LENGTH],
        deadline: Duration,
    ) -> io::Result<Self> {
        let mut handshake = snow::Builder::new(noise_params())
            .local_private_key(&local_keypair.private)
            .map_err(noise_err)?
            .remote_public_key(remote_public_key)
            .map_err(noise_err)?
            .prologue(NOISE_PROLOGUE)
            .map_err(noise_err)?
            .build_initiator()
            .map_err(noise_err)?;

        let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
        write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

        let response = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
        handshake
            .read_message(&response, &mut buf)
            .map_err(noise_err)?;

        let transport = handshake.into_transport_mode().map_err(noise_err)?;
        Ok(Self {
            stream,
            transport,
            scratch: NoiseBuffer::new(),
        })
    }

    /// Perform the responder side of a Noise IK handshake, immediately refusing
    /// any initiator whose static X25519 public key is not pinned in `trust`.
    pub(crate) async fn handshake_responder(
        mut stream: TcpStream,
        local_keypair: &NoiseKeypair,
        trust: &Mutex<PeerTrust>,
        deadline: Duration,
    ) -> io::Result<(Self, TrustedPeer)> {
        let mut handshake = snow::Builder::new(noise_params())
            .local_private_key(&local_keypair.private)
            .map_err(noise_err)?
            .prologue(NOISE_PROLOGUE)
            .map_err(noise_err)?
            .build_responder()
            .map_err(noise_err)?;

        let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let msg1 = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
        handshake.read_message(&msg1, &mut buf).map_err(noise_err)?;

        let remote_static: [u8; NOISE_KEY_LENGTH] = handshake
            .get_remote_static()
            .and_then(|slice| slice.try_into().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "missing remote Noise static key",
                )
            })?;
        let trusted_peer = trust
            .lock()
            .unwrap()
            .get(&remote_static)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unpinned remote Noise static key",
                )
            })?;

        let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
        write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

        let transport = handshake.into_transport_mode().map_err(noise_err)?;
        Ok((
            Self {
                stream,
                transport,
                scratch: NoiseBuffer::new(),
            },
            trusted_peer,
        ))
    }

    /// Encrypt and send one logical application frame, chunked across Noise
    /// transport messages under a single overall `deadline`. Rejects oversize
    /// payloads before touching the socket.
    pub(crate) async fn write_frame(
        &mut self,
        payload: &[u8],
        deadline: Duration,
    ) -> io::Result<()> {
        if payload.len() > NETWORK_FRAME_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network frame exceeds byte limit",
            ));
        }
        let total_len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "network frame length overflow")
        })?;

        timeout(deadline, async {
            let cipher_buf = self.scratch.as_mut();
            let first_payload_len = payload
                .len()
                .min(NOISE_CHUNK_MAX_BYTES - LENGTH_PREFIX_BYTES);
            let mut first_plain = Vec::with_capacity(LENGTH_PREFIX_BYTES + first_payload_len);
            first_plain.extend_from_slice(&total_len.to_be_bytes());
            first_plain.extend_from_slice(&payload[..first_payload_len]);

            let n = self
                .transport
                .write_message(&first_plain, cipher_buf)
                .map_err(noise_err)?;
            write_raw_frame_inner(&mut self.stream, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                .await?;

            let mut offset = first_payload_len;
            while offset < payload.len() {
                let end = (offset + NOISE_CHUNK_MAX_BYTES).min(payload.len());
                let n = self
                    .transport
                    .write_message(&payload[offset..end], cipher_buf)
                    .map_err(noise_err)?;
                write_raw_frame_inner(&mut self.stream, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                    .await?;
                offset = end;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing network frame"))?
    }

    /// Receive and decrypt one logical application frame under a single overall
    /// `deadline`, rejecting oversize frames before allocating the reassembly
    /// buffer.
    pub(crate) async fn read_frame(&mut self, deadline: Duration) -> io::Result<Vec<u8>> {
        timeout(deadline, async {
            let plain_buf = self.scratch.as_mut();
            let first_raw = read_raw_frame_inner(&mut self.stream, NOISE_MESSAGE_MAX_BYTES).await?;
            let first_len = self
                .transport
                .read_message(&first_raw, plain_buf)
                .map_err(noise_err)?;
            if first_len < LENGTH_PREFIX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated network frame header",
                ));
            }
            let total_len = u32::from_be_bytes(
                plain_buf[..LENGTH_PREFIX_BYTES]
                    .try_into()
                    .expect("slice length matches 4-byte prefix"),
            ) as usize;
            if total_len > NETWORK_FRAME_MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "network frame exceeds byte limit",
                ));
            }
            let first_data = &plain_buf[LENGTH_PREFIX_BYTES..first_len];
            if first_data.len() > total_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "network frame chunk exceeds declared length",
                ));
            }

            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(first_data);
            while out.len() < total_len {
                let raw = read_raw_frame_inner(&mut self.stream, NOISE_MESSAGE_MAX_BYTES).await?;
                let n = self
                    .transport
                    .read_message(&raw, plain_buf)
                    .map_err(noise_err)?;
                if n == 0 || out.len() + n > total_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed network frame continuation chunk",
                    ));
                }
                out.extend_from_slice(&plain_buf[..n]);
            }
            Ok(out)
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out reading network frame"))?
    }

    pub(super) async fn write_json<T: Serialize>(
        &mut self,
        value: &T,
        deadline: Duration,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.write_frame(&bytes, deadline).await
    }

    pub(super) async fn read_json<T: DeserializeOwned>(
        &mut self,
        deadline: Duration,
    ) -> io::Result<T> {
        let bytes = self.read_frame(deadline).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub(crate) fn noise_err(err: snow::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("noise handshake or transport failed: {err}"),
    )
}
