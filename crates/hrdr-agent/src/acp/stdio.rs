//! Shared ACP stdio framing: bounded newline-delimited reads and serialized
//! JSON line writes.
//!
//! Both the ACP client (`acp/mod.rs`) and the ACP server speak one JSON-RPC
//! message per line, bounded to [`ACP_LINE_MAX_BYTES`].

use std::sync::Arc;

use serde_json::Value;
use tokio::io::{
    AsyncBufRead,
    AsyncWrite,
    AsyncWriteExt,
};
use tokio::sync::Mutex as AsyncMutex;

use hrdr_tools::mcp::protocol::{
    LineRead,
    read_bounded_line,
};

use super::protocol::AcpError;

/// Maximum byte length of a single newline-delimited JSON-RPC frame accepted
/// from an ACP peer (4 MiB).
pub const ACP_LINE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Boxed async writer behind a [`SharedWriter`].
pub type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;

/// Serialized JSON-RPC line writer shared by the ACP client and server.
pub type SharedWriter = Arc<AsyncMutex<BoxWriter>>;

/// Read one ACP newline-delimited JSON-RPC line, bounded to
/// [`ACP_LINE_MAX_BYTES`].
///
/// Returns `Ok(None)` at end of input and [`AcpError::LineTooLong`] for a line
/// past the byte limit. Non-UTF-8 input surfaces as [`AcpError::Io`] with
/// [`std::io::ErrorKind::InvalidData`].
///
/// # Errors
///
/// Returns [`AcpError::Io`] when the underlying reader fails and
/// [`AcpError::LineTooLong`] when the next line exceeds the byte limit.
pub async fn read_acp_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<String>, AcpError> {
    match read_bounded_line(reader, ACP_LINE_MAX_BYTES).await? {
        LineRead::Line(line) => Ok(Some(line)),
        LineRead::Eof => Ok(None),
        LineRead::TooLong => Err(AcpError::LineTooLong {
            max_bytes: ACP_LINE_MAX_BYTES,
        }),
    }
}

/// Serialize `value` as one compact JSON line, appending `\n`, and write it to
/// the shared writer under its lock so concurrent frames never interleave.
///
/// # Errors
///
/// Returns [`AcpError::Json`] when `value` cannot be serialized and
/// [`AcpError::Io`] when the write or flush fails.
pub async fn write_json_line_shared(writer: &SharedWriter, value: &Value) -> Result<(), AcpError> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    let mut guard = writer.lock().await;
    guard.write_all(&bytes).await?;
    guard.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;

    use serde_json::json;
    use tokio::io::{
        AsyncBufReadExt,
        AsyncReadExt,
        BufReader,
        duplex,
    };

    use super::*;

    #[tokio::test]
    async fn read_acp_line_returns_each_line_then_eof() {
        let input = "{\"a\":1}\n{\"b\":2}\n";
        let mut reader = BufReader::new(input.as_bytes());
        assert_eq!(
            read_acp_line(&mut reader).await.expect("first line"),
            Some("{\"a\":1}\n".to_string())
        );
        assert_eq!(
            read_acp_line(&mut reader).await.expect("second line"),
            Some("{\"b\":2}\n".to_string())
        );
        assert_eq!(read_acp_line(&mut reader).await.expect("eof"), None);
    }

    #[tokio::test]
    async fn read_acp_line_returns_a_final_line_without_a_newline() {
        let mut reader = BufReader::new("tail".as_bytes());
        assert_eq!(
            read_acp_line(&mut reader).await.expect("final line"),
            Some("tail".to_string())
        );
        assert_eq!(read_acp_line(&mut reader).await.expect("eof"), None);
    }

    #[tokio::test]
    async fn read_acp_line_refuses_a_line_past_the_byte_limit() {
        let input = vec![b'a'; ACP_LINE_MAX_BYTES + 1];
        let mut reader = BufReader::new(input.as_slice());
        let err = read_acp_line(&mut reader)
            .await
            .expect_err("a line past the limit is refused");
        assert!(
            matches!(
                err,
                AcpError::LineTooLong {
                    max_bytes: ACP_LINE_MAX_BYTES
                }
            ),
            "expected LineTooLong, got: {err}"
        );
    }

    #[tokio::test]
    async fn read_acp_line_surfaces_invalid_utf8_as_invalid_data() {
        let input: &[u8] = b"\xff\n";
        let mut reader = BufReader::new(input);
        let err = read_acp_line(&mut reader)
            .await
            .expect_err("invalid UTF-8 is an I/O error");
        match err {
            AcpError::Io(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidData),
            other => panic!("expected InvalidData I/O error, got: {other}"),
        }
    }

    #[tokio::test]
    async fn write_json_line_shared_writes_compact_json_with_a_newline() {
        let (mut reader, writer_half) = duplex(256);
        let writer: SharedWriter = Arc::new(AsyncMutex::new(Box::new(writer_half)));
        write_json_line_shared(&writer, &json!({ "jsonrpc": "2.0", "id": 1 }))
            .await
            .expect("write line");
        let expected = "{\"id\":1,\"jsonrpc\":\"2.0\"}\n";
        let mut buffer = vec![0u8; expected.len()];
        reader.read_exact(&mut buffer).await.expect("read line");
        assert_eq!(String::from_utf8(buffer).expect("utf8"), expected);
    }

    #[tokio::test]
    async fn write_json_line_shared_serializes_concurrent_writers() {
        let (reader, writer_half) = duplex(1024);
        let writer: SharedWriter = Arc::new(AsyncMutex::new(Box::new(writer_half)));
        let first = Arc::clone(&writer);
        let second = Arc::clone(&writer);
        let one = json!({ "id": 1 });
        let two = json!({ "id": 2 });
        let (a, b) = tokio::join!(
            write_json_line_shared(&first, &one),
            write_json_line_shared(&second, &two),
        );
        a.expect("first write");
        b.expect("second write");
        let mut lines = BufReader::new(reader).lines();
        let first_line = lines.next_line().await.expect("first frame").expect("line");
        let second_line = lines
            .next_line()
            .await
            .expect("second frame")
            .expect("line");
        let mut parsed: Vec<Value> = [first_line, second_line]
            .iter()
            .map(|line| serde_json::from_str(line).expect("valid json line"))
            .collect();
        parsed.sort_by_key(|value| value["id"].as_u64());
        assert_eq!(parsed, vec![json!({ "id": 1 }), json!({ "id": 2 })]);
    }
}
