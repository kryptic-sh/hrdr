//! An attachment reference: what a durable transcript record says about an
//! attachment a user message carried, without carrying its bytes.
//!
//! The four fields are the ones the session file's `attachments` list stores
//! (`hrdr_agent::AttachmentRef` is this type) and the shape the hub wire will
//! carry when it grows an attachment path (`hub-tui-parity` Slices 15a–15c).
//! The bytes live in the session's content-addressed `blobs/` directory under
//! the session directory, named by `sha256`, so a record holds a reference and
//! never bytes or a path.

use serde::{
    Deserialize,
    Serialize,
};

/// One attachment as a message record carries it: everything needed to find
/// its blob and to prove the blob is the right bytes.
///
/// `len` is not redundant with `sha256`. It is the cheap check — one `stat`
/// rejects a truncated blob before anything reads or hashes it — and it bounds
/// the read of a file the process is about to pull into memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// The original file name, as the attachment carries it. A display label
    /// only, never a path.
    pub filename: String,
    /// The validated media type, as the MIME type spells it.
    pub media_type: String,
    /// Length of the raw (un-encoded) bytes.
    pub len: u64,
    /// Lowercase-hex SHA-256 of the bytes — and the blob's file name.
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference's JSON spelling is a durable contract, the four keys the
    /// session file stores and the shape the hub wire will carry (`hub-tui-parity`
    /// Slices 15a–15c): no rename, no extra field, and a list of them round-trips
    /// as written.
    #[test]
    fn an_attachment_reference_round_trips_over_its_four_keys() {
        let reference = AttachmentRef {
            filename: "shot.png".into(),
            media_type: "image/png".into(),
            len: 2_048,
            sha256: "ab12".into(),
        };
        let json = serde_json::to_string(&reference).unwrap();
        assert_eq!(
            json, r#"{"filename":"shot.png","media_type":"image/png","len":2048,"sha256":"ab12"}"#,
            "the four stored fields and nothing else"
        );
        assert_eq!(
            serde_json::from_str::<AttachmentRef>(&json).unwrap(),
            reference
        );
    }
}
