//! The wire-level request log (`HRDR_LOG_REQUESTS`) and the one-shot client
//! warning slot.

use std::io::Write;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Mutex,
    OnceLock,
};

use crate::capped_read::MAX_LOG_FILE_BYTES;

/// Wire-level debug log, enabled by `HRDR_LOG_REQUESTS=<path>`: every chat
/// request body, every raw SSE data line, and every non-2xx response body is
/// appended to the file as one JSON object per line. For debugging
/// harness ⇄ server disagreements (tool-call framing, stream shape) — off
/// unless the env var is set.
pub(super) static REQUEST_LOG: OnceLock<Option<WireLog>> = OnceLock::new();
/// Latches once the wire log has permanently stopped (a rotation attempt
/// failed): subsequent writes short-circuit, matching the historical
/// stop-at-cap behavior and avoiding warning/rename spam.
static REQUEST_LOG_STOPPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// One-shot slot for a client-level warning (wire log rotated, an auth header
/// stripped from `extra_headers`) awaiting delivery to the caller.
static CLIENT_WARNING: OnceLock<Mutex<Option<ClientWarning>>> = OnceLock::new();

/// A client warning with filesystem paths kept raw until presentation.
#[derive(Debug)]
pub enum ClientWarning {
    Text(String),
    WireLogRotated { path: PathBuf, mib: u64 },
}

impl ClientWarning {
    /// Render only structured paths; arbitrary warning text is preserved verbatim.
    pub fn render(self, display_path: impl FnOnce(&Path) -> String) -> String {
        match self {
            Self::Text(text) => text,
            Self::WireLogRotated { path, mib } => format!(
                "request log reached {mib} MiB; rotated to {} \
                 (keeping the newest {mib} MiB, at most {} MiB on disk)",
                display_path(&path),
                mib * 2
            ),
        }
    }
}

/// The open wire log together with its path, so [`log_wire`] can rotate the
/// file in place (rename active → `<name>.1`, reopen a fresh active file).
pub(super) struct WireLog {
    pub(super) path: PathBuf,
    pub(super) file: Mutex<std::fs::File>,
}

/// Take the one-shot client warning for delivery through the caller's normal
/// event channel. This avoids writing stderr while a TUI owns the terminal.
pub fn take_client_warning() -> Option<ClientWarning> {
    CLIENT_WARNING
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|mut warning| warning.take())
}

fn request_log() -> Option<&'static WireLog> {
    REQUEST_LOG
        .get_or_init(|| {
            let path = std::env::var_os("HRDR_LOG_REQUESTS")?;
            let path = PathBuf::from(path);
            let file = open_wire_log(&path)?;
            Some(WireLog {
                path,
                file: Mutex::new(file),
            })
        })
        .as_ref()
}

/// Open (creating if needed) the wire-log file at `path` in append mode with
/// owner-only (0600) permission hardening on Unix, so local users cannot read
/// the API request/response data. Returns `None` if the target is not a
/// regular file or the permissions cannot be applied. Used both for the
/// initial open and for the fresh active file created on rotation, so both
/// share the same 0600 discipline.
///
/// Confidentiality is platform-dependent — see [`crate::fs::owner_only_options`]
/// for what "owner-only" is worth on each platform. One caveat specific to this
/// file: its path is caller-chosen (unlike the credential store, which lives
/// under the user profile), so on Windows it inherits the ACLs of whatever
/// directory `HRDR_LOG_REQUESTS` points at, and pointing it at a world-readable
/// directory leaks the logged request/response data on **any** platform. Callers
/// should keep it under a directory only they can read.
pub(super) fn open_wire_log(path: &Path) -> Option<std::fs::File> {
    // Preflight: reject a pre-existing symlink or a non-regular file before
    // opening.  This gives a clean early rejection for the ordinary
    // mistaken-setup or symlink-in-path case, and is the only guard on
    // non-Unix (where no O_NOFOLLOW equivalent is applied below).  On Unix it
    // is backed up by the atomic O_NOFOLLOW open, so the preflight is not
    // relied on to close the check→open race.
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            // symlink_metadata on a symlink returns the symlink's own type,
            // so is_symlink() is true only for actual symbolic links.
            if meta.file_type().is_symlink() {
                return None;
            }
            if !meta.file_type().is_file() {
                return None;
            }
            // Existing regular file — proceed to open for append.
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Path does not exist — open will create it.
        }
        Err(_) => return None,
    }

    // Owner-only so local users cannot read the API request/response data, and
    // no-follow so the open itself refuses a symlinked final component — that is
    // what closes the check→open TOCTOU window the preflight above cannot: an
    // attacker cannot swap a symlink in between the two.  Both guarantees, and
    // what each is worth per platform, live on the helper.
    let mut opts = crate::fs::owner_only_options_no_follow();
    opts.create(true).append(true);
    let file = opts.open(path).ok()?;
    // Post-open descriptor check: confirm the opened handle refers to a regular
    // file. On Windows this is what refuses a final-component link — the
    // no-follow open lands on the link itself, which is not a regular file. On
    // unix O_NOFOLLOW already rejected it, so this guards non-regular targets
    // reachable without a final symlink (a pre-existing FIFO or device node).
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .ok()?;
    }
    Some(file)
}

/// Rotate the active wire log: rename it to `<name>.1` (atomically replacing
/// any previous `.1`, which preserves the 0600 perms of the moved inode) and
/// swap `file` for a freshly created, 0600-hardened active file at `path`.
///
/// On any failure the original active file is left in place (a best-effort
/// rename-back undoes a partial move) and an error is returned so the caller
/// can fall back to stop-at-cap.
pub(super) fn rotate_wire_log(path: &Path, file: &mut std::fs::File) -> std::io::Result<()> {
    let rotated = crate::fs::sibling_with_suffix(path, ".1");
    // `rename` replaces an existing `.1`, so no `.2`… ever accumulates, and it
    // preserves the moved file's permissions (same inode).
    std::fs::rename(path, &rotated)?;
    match open_wire_log(path) {
        Some(new_file) => {
            *file = new_file;
            Ok(())
        }
        None => {
            // Reopen failed after the move: restore the original name so we
            // don't leave the active path missing, then report failure.
            let _ = std::fs::rename(&rotated, path);
            Err(std::io::Error::other("failed to reopen rotated wire log"))
        }
    }
}

/// Whether appending a `line_len`-byte record to a `current`-byte file would
/// meet or exceed `cap` (and so should trigger rotation).
pub(super) fn wire_log_over_cap(current: u64, line_len: u64, cap: u64) -> bool {
    current >= cap || line_len > cap.saturating_sub(current)
}

/// Publish the one-shot client warning for delivery through the caller's
/// event channel (see [`take_client_warning`]).
///
/// `pub(crate)` because degradations worth telling the user about are not all
/// discovered here: the native Anthropic path is the only code that sees a
/// `stop_reason` hrdr does not recognize, and that is a claim about the reply's
/// completeness the user has to hear (see [`crate::anthropic::map_stop_reason`]).
pub(crate) fn set_client_warning(msg: String) {
    publish_client_warning(ClientWarning::Text(msg));
}

fn publish_client_warning(warning: ClientWarning) {
    if let Ok(mut pending) = CLIENT_WARNING.get_or_init(|| Mutex::new(None)).lock() {
        *pending = Some(warning);
    }
}

/// Append one `{"ts":…,"kind":…,…}` line to the wire log (no-op when off).
///
/// `pub(crate)` because the wire log is a promise about *every* backend, and the
/// native Anthropic and Responses paths build and send their own requests — they have to
/// be able to log them (see [`crate::anthropic::chat_stream`],
/// [`crate::codex::chat_stream`]). `fields` is a closure that is only called
/// once the log is confirmed live, so when it is off the call site's `json!`
/// never runs at all.
pub(crate) fn log_wire(kind: &str, fields: impl FnOnce() -> serde_json::Value) {
    use std::sync::atomic::Ordering::Relaxed;

    let Some(wire) = request_log() else {
        return;
    };
    // A prior rotation failed and we fell back to stop-at-cap: stay stopped.
    if REQUEST_LOG_STOPPED.load(Relaxed) {
        return;
    }
    let fields = fields();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut obj = serde_json::json!({"ts": ts, "kind": kind});
    if let (Some(o), Some(f)) = (obj.as_object_mut(), fields.as_object()) {
        for (k, v) in f {
            o.insert(k.clone(), v.clone());
        }
    }
    let mib = MAX_LOG_FILE_BYTES / (1024 * 1024);
    if let Ok(mut file) = wire.file.lock() {
        let current = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        let mut line = obj.to_string();
        line.push('\n');
        if wire_log_over_cap(current, line.len() as u64, MAX_LOG_FILE_BYTES) {
            // At the cap: rotate to keep the newest window rather than dropping
            // the (usually most interesting) tail. Rotation fires once per fill,
            // so the warning is naturally throttled to once per rotation.
            match rotate_wire_log(&wire.path, &mut file) {
                Ok(()) => {
                    publish_client_warning(ClientWarning::WireLogRotated {
                        path: crate::fs::sibling_with_suffix(&wire.path, ".1"),
                        mib,
                    });
                }
                Err(_) => {
                    // Rotation failed: fall back to the historical stop-at-cap
                    // behavior, warning once and then staying silent.
                    if !REQUEST_LOG_STOPPED.swap(true, Relaxed) {
                        set_client_warning(format!(
                            "request log rotation failed; logging stopped after \
                             reaching {mib} MiB"
                        ));
                    }
                    return;
                }
            }
        }
        // Always write after a successful rotation (fresh file), so a record is
        // never silently dropped — even one larger than the cap.
        let _ = file.write_all(line.as_bytes());
    }
}
