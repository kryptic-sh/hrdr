//! HTTP client over `/v1/chat/completions` and `/v1/models`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::Stream;
use serde::Deserialize;

use crate::capped_read::{MAX_DIAGNOSTIC_BYTES, MAX_LOG_FILE_BYTES, MAX_STRUCTURED_JSON_BYTES};
use crate::sse::SseDecoder;
use crate::types::{CacheMode, ChatChunk, ChatMessage, ChatRequest, Role, ToolDef};

/// Wire-level debug log, enabled by `HRDR_LOG_REQUESTS=<path>`: every chat
/// request body, every raw SSE data line, and every non-2xx response body is
/// appended to the file as one JSON object per line. For debugging
/// harness ⇄ server disagreements (tool-call framing, stream shape) — off
/// unless the env var is set.
static REQUEST_LOG: OnceLock<Option<WireLog>> = OnceLock::new();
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
struct WireLog {
    path: PathBuf,
    file: Mutex<std::fs::File>,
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
fn open_wire_log(path: &Path) -> Option<std::fs::File> {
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
fn rotate_wire_log(path: &Path, file: &mut std::fs::File) -> std::io::Result<()> {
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
fn wire_log_over_cap(current: u64, line_len: u64, cap: u64) -> bool {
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

/// Bound an SSE payload for hrdr's error channel: a `data:` event embedded in
/// a decode error can be up to `MAX_BUFFER_BYTES` (32 MiB, `sse.rs`) of
/// provider-controlled text, and the whole thing must not ride the error text
/// (memory, logs, and retry's keyword scans over `message`). Char-boundary-safe
/// head truncation to the same 500-byte bound MCP's transport uses.
pub(crate) fn truncate_error_text(text: &str) -> String {
    const MAX_ERROR_TEXT_BYTES: usize = 500;
    if text.len() <= MAX_ERROR_TEXT_BYTES {
        return text.to_string();
    }
    let end = text.floor_char_boundary(MAX_ERROR_TEXT_BYTES);
    format!("{}… [{} bytes omitted]", &text[..end], text.len() - end)
}

/// Append one `{"ts":…,"kind":…,…}` line to the wire log (no-op when off).
///
/// `pub(crate)` because the wire log is a promise about *every* backend, and the
/// native Anthropic/Codex paths build and send their own requests — they have to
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

/// Classification of a chat-endpoint error for the agent's retry and
/// compaction logic. Carried in the typed [`ChatError`] so hrdr-agent can
/// match on the kind directly rather than scanning Display strings.
///
/// Four classes, mapping onto codex's `should_retry_with_current_model`
/// taxonomy (see docs/backlog.md, "Compaction rewrite" item 5):
/// [`Transient`](ChatErrorKind::Transient) ≈ `UnexpectedStatus` /
/// `ServerOverloaded` / `InternalServerError` / `RetryLimit`, retry the same
/// request; [`Overflow`](ChatErrorKind::Overflow) ≈ `ContextWindowExceeded`,
/// compaction's job; [`Other`](ChatErrorKind::Other) ≈ `InvalidRequest`;
/// [`UsageLimit`](ChatErrorKind::UsageLimit) ≈ `UsageLimitReached`. The
/// model-specific half of codex's taxonomy (a different model might work) has
/// no counterpart here — hrdr has no model-switch machinery, so all four
/// classes surface rather than switch models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatErrorKind {
    /// The request exceeded the model's context window; compaction may help.
    Overflow,
    /// A transient network or server error worth retrying with backoff.
    Transient,
    /// Any other error (bad request, auth failure, unsupported parameter, …).
    Other,
    /// A usage/quota limit — billing exhausted, a spend cap, or insufficient
    /// quota. Retrying cannot help until the window resets (billing cycle,
    /// plan change), so it is terminal; codex's `UsageLimitReached`.
    UsageLimit,
}

/// A typed chat-endpoint error, emitted by [`Client::chat_stream`] for HTTP
/// non-2xx responses and truncated streams. Prefer matching on [`ChatErrorKind`]
/// for retry/compaction decisions; `message` preserves the full display string
/// for the fallback text-scanner in hrdr-agent (which handles errors that arrive
/// only as mid-stream bodies and never go through this path).
#[derive(Debug)]
pub struct ChatError {
    /// HTTP status code, if this was an HTTP-level error.
    pub status: Option<u16>,
    /// Server-requested retry delay parsed from the `Retry-After` header, if
    /// present (only meaningful for 429 responses). Clamped to 60 s upstream.
    pub retry_after: Option<std::time::Duration>,
    /// Coarse classification for retry/compaction decisions.
    pub kind: ChatErrorKind,
    /// Full display string — preserved so hrdr-agent's text-fallback scanner
    /// sees the same content it used to (and can scan the body text for e.g.
    /// 400-overflow messages whose kind can't be determined from status alone).
    pub message: String,
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChatError {}

/// Map an HTTP status code to a [`ChatErrorKind`]. 413 is always overflow;
/// 429/5xx are transient. Everything else needs body-text analysis (handled
/// by hrdr-agent's fallback scanner on the `Other` path).
pub(crate) fn classify_status(status: u16) -> ChatErrorKind {
    match status {
        413 => ChatErrorKind::Overflow,
        // 408 request timeout and Cloudflare's origin-timeout family (522/524)
        // are transient — gateways in front of OpenAI-compatible providers emit
        // these under load, and the request is safe to retry.
        408 | 429 | 500 | 502 | 503 | 504 | 522 | 524 | 529 => ChatErrorKind::Transient,
        _ => ChatErrorKind::Other,
    }
}

/// Turn a non-2xx HTTP response into the typed error every backend reports.
///
/// One definition, called from every backend (this one, `anthropic.rs`,
/// `codex.rs`), which each carried a byte-identical copy of it. They were
/// identical because they must be — the agent's retry and compaction decisions
/// read `kind`/`retry_after`, so a backend that classified differently would
/// silently retry differently — and a copy per backend is exactly the shape that
/// drifts. Consumes `resp`: the body is read (capped) for the diagnostic.
pub(crate) async fn error_from_response(resp: reqwest::Response) -> anyhow::Error {
    anyhow::Error::new(error_and_body_from_response(resp).await.0)
}

/// [`error_from_response`]'s typed error, and the (capped) body it was read
/// from, for a caller that reads more off the refusal than its class.
async fn error_and_body_from_response(resp: reqwest::Response) -> (ChatError, String) {
    let status = resp.status();
    let retry_after = retry_after_from_headers(resp.headers());
    let text = crate::capped_read::read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await;
    let status_u16 = status.as_u16();
    log_wire(
        "error_response",
        || serde_json::json!({"status": status_u16, "body": text}),
    );
    let mut kind = classify_status(status_u16);
    // A 429 can be a rate limit (retryable) or a spent quota/billing cap
    // (permanent until the window resets); `classify_status` can only see the
    // status, so the body decides which. Only the transient set (408/429/5xx)
    // is even eligible.
    if kind == ChatErrorKind::Transient && crate::retry::is_usage_limit_text(&text) {
        kind = ChatErrorKind::UsageLimit;
    }
    let error = ChatError {
        status: Some(status_u16),
        retry_after,
        kind,
        message: format!(
            "chat endpoint returned {status}: {text}{}",
            retry_after_suffix_from(retry_after)
        ),
    };
    (error, text)
}

/// Parse a `Retry-After` header into a [`Duration`], clamped to
/// [`MAX_BACKOFF`](crate::MAX_BACKOFF) — the same ceiling the computed backoff
/// obeys, so no server can park a turn for longer than our own worst wait.
/// Accepts both delta-seconds (RFC 7231 §7.1.3) and IMF-fixdate formats.
pub(crate) fn retry_after_from_headers(
    headers: &reqwest::header::HeaderMap,
) -> Option<std::time::Duration> {
    let now = now_unix();
    let at = retry_after_unix(headers, now)?;
    Some(std::time::Duration::from_secs(
        (at - now).min(crate::MAX_BACKOFF.as_secs()),
    ))
}

/// The Unix second a `Retry-After` header names, unclamped: `now` plus its
/// delta-seconds, or its IMF-fixdate. `None` when it is absent, unparsable, or
/// not after `now` — the same cases [`retry_after_from_headers`] reads as no
/// delay. Where a refusal's reset time is shown rather than waited for (OpenCode
/// Go's spent limit, which resets hours away), the clamp would be a lie.
pub(crate) fn retry_after_unix(headers: &reqwest::header::HeaderMap, now: u64) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())?;
    let trimmed = raw.trim();
    // Delta-seconds: a bare integer.
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs > 0).then(|| now.saturating_add(secs));
    }
    // IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
    imf_fixdate_unix(trimmed).filter(|&at| at > now)
}

/// Parse an IMF-fixdate per RFC 7231 §7.1.1.1 into a duration-from-now,
/// clamped to 60 s. Returns `None` on parse failure or past dates.
#[cfg(any(test, feature = "fuzzing"))]
fn parse_imf_fixdate(raw: &str) -> Option<std::time::Duration> {
    let delay = imf_fixdate_unix(raw)?.saturating_sub(now_unix());
    (delay > 0).then(|| std::time::Duration::from_secs(delay.min(crate::MAX_BACKOFF.as_secs())))
}

/// Parse an IMF-fixdate per RFC 7231 §7.1.1.1 into Unix seconds. Returns
/// `None` on parse failure and for a date before the epoch.
pub(crate) fn imf_fixdate_unix(raw: &str) -> Option<u64> {
    // Format: `wkday "," SP date SP time SP "GMT"`
    // date = day SP month SP year, e.g. `06 Nov 1994`
    // time = hour ":" minute ":" second, e.g. `08:49:37`
    let raw = raw.strip_suffix(" GMT")?;
    // Strip the leading `wkday, ` prefix. The weekday is discarded without
    // validation — `Xyz, 06 Nov …` parses fine. Laxer than RFC 7231 and
    // harmless (the weekday is redundant with the date), but deliberate: know
    // it before "fixing" a test that relies on the laxness.
    let date_time = raw.split_once(", ").map(|(_, rest)| rest).unwrap_or(raw);
    let (date_str, time_str) = date_time.rsplit_once(' ')?;

    let mut date_parts = date_str.split(' ');
    let day: u64 = date_parts.next()?.parse().ok()?;
    let month = parse_month(date_parts.next()?)?;
    let year: i32 = date_parts.next()?.parse().ok()?;

    let mut parts = time_str.split(':');
    let hour: u64 = parts.next()?.parse().ok()?;
    let min: u64 = parts.next()?.parse().ok()?;
    let sec: u64 = parts.next()?.parse().ok()?;

    // RFC 7231 §7.1.1.1 bounds: year is 4 digits (0000-9999), hour 00-23,
    // minute and second 00-59. Enforcing them keeps the arithmetic below
    // overflow-free: a hostile `Retry-After` — a pre-1970 date, a `year` that
    // is `i32::MIN` (where `days_from_civil` would overflow on `year - 1`), an
    // absurd hour — must parse as a failure, never panic a debug build.
    if !(0..=9999).contains(&year) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    // `days` is negative for pre-1970 dates. Cast to `u64` would wrap to
    // ~2^64 and overflow the ×86400 below — a debug panic on a server-supplied
    // header, or a 2^64-saturated wait otherwise. A pre-epoch date is `None`
    // per the contract above, so refuse it before the multiply.
    let days = u64::try_from(days).ok()?;
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

/// The current Unix time in whole seconds, `0` on a clock before the epoch.
///
/// Shared with the rate-limit reset parser (`ratelimit.rs`), so a provider's
/// reset timestamp and a `Retry-After` are both measured against the same clock.
pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Days since Unix epoch (1970-01-01) from a Gregorian year/month/day.
///
/// Shared with the rate-limit reset parser (`ratelimit.rs`), which decodes RFC
/// 3339 timestamps rather than the IMF-fixdate `Retry-After` sends.
pub(crate) fn days_from_civil(year: i32, month: u64, day: u64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's algorithm: shift so March is month 1, compute eras.
    let y = if month <= 2 { year - 1 } else { year };
    let m = if month <= 2 { month + 12 } else { month };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (m as u32 - 3) + 2) / 5 + day as u32 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let epoch_days = era as i64 * 146097 + doe as i64 - 719468;
    Some(epoch_days)
}

fn parse_month(s: &str) -> Option<u64> {
    match s.to_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Format a retry-after duration as ` (retry-after: Ns)` for embedding in
/// error messages (preserves the text format hrdr-agent's fallback scanner
/// used to rely on).
pub(crate) fn retry_after_suffix_from(d: Option<std::time::Duration>) -> String {
    d.map(|d| format!(" (retry-after: {}s)", d.as_secs()))
        .unwrap_or_default()
}

/// Boxed stream of decoded streaming chunks.
pub type ChatStream = Pin<Box<dyn Stream<Item = Result<ChatChunk>> + Send>>;

/// Which wire protocol the endpoint speaks. Auto-detected from `base_url`
/// (Anthropic's own host → native Messages API; the ChatGPT/Codex `/codex/`
/// endpoint → the OpenAI Responses API), else the OpenAI chat-completions shape
/// every other server uses.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    OpenAi,
    Anthropic,
    /// OpenAI **Responses API** — the ChatGPT/Codex OAuth endpoint
    /// (`https://chatgpt.com/backend-api/codex/responses`). See [`crate::codex`].
    Codex,
}

/// Last-resort `max_tokens` for the native Anthropic backend (the API requires
/// the field). Only used when the models.dev catalog can't name the model's real
/// cap — see [`Client::anthropic_max_tokens`]. It is *far* below every current
/// model's cap (128k on Opus 5 / Sonnet 5 / Opus 4.6-4.8, 64k on the 4.5 family,
/// 32k on Opus 4.1), so relying on it truncates real work.
const ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// The model id that means **"whatever this endpoint serves"** rather than a
/// real model — hrdr's default identity, for a user who has pointed it at a
/// local server and named nothing.
///
/// It is not a name any provider knows, so putting it on the wire is a request
/// that cannot succeed anywhere it is actually read: vLLM validates `model`
/// against its served names and answers `404 The model 'default' does not
/// exist`, and llama.cpp's router (`--models-dir`) selects by the same field.
/// The one server that tolerates it is single-model llama.cpp, which ignores
/// `model` entirely. So the OpenAI-shaped request builder omits the field
/// instead — vLLM's own `model` is nullable and falls back to the served model,
/// which is the same thing the sentinel was trying to say. Native backends
/// require a model; agent configuration rejects this sentinel before reaching
/// them.
///
/// Defined here rather than in hrdr-agent (whose `DEFAULT_MODEL` is the same
/// string) because this crate is what decides whether the field goes on the
/// wire; hrdr-agent's constant is checked against this one in its own tests.
pub const UNNAMED_MODEL: &str = "default";

/// Whether `base_url` points at a server on this machine.
///
/// Local servers differ from hosted ones in ways the request builder cares
/// about — they need no credential, they serve one model whose id is an
/// accident of how they were launched, and OpenAI-specific routing hints mean
/// nothing to them — so the predicate lives next to the code that decides the
/// request shape. `hrdr_agent::is_local_endpoint` delegates here so the two
/// cannot disagree about what "local" is.
pub fn is_local_host(base_url: &str) -> bool {
    let host = url_host(base_url);
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
        || host.ends_with(".local")
        || host.is_empty()
}

/// A configured chat-completions client.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    /// Model id sent with each request (a public field; set it directly).
    pub model: String,
    pub temperature: Option<f32>,
    /// Prompt-caching strategy (default [`CacheMode::Off`]).
    cache: CacheMode,
    /// Use the extended 1-hour cache TTL instead of the ~5-minute default.
    cache_1h: bool,
    /// Reasoning-effort label; sent as `reasoning_effort` when it names a known
    /// level (see [`crate::normalize_effort`]).
    effort: Option<String>,
    /// Opt-in request parameters (`max_tokens`, `top_p`, `seed`, `stop`,
    /// `include_usage`) applied to each request.
    params: crate::RequestParams,
    /// Extra HTTP headers (provider-configured) sent with every request.
    extra_headers: Vec<(String, String)>,
    /// OpenAI's `prompt_cache_key`: a caller-chosen routing hint combined with
    /// the prompt-prefix hash when OpenAI looks for a cache entry. Sent on the
    /// two OpenAI-shaped backends only ([`Backend::OpenAi`], [`Backend::Codex`]);
    /// the native Anthropic Messages API has no such field and would 400 on it.
    /// See [`Client::set_prompt_cache_key`] for why it must be set.
    prompt_cache_key: Option<String>,
    /// Whether Codex requests use the Responses Lite framing advertised by the
    /// authenticated ChatGPT model catalog.
    responses_lite: bool,
    /// Catalog-authoritative modalities for the current authenticated ChatGPT
    /// model. `None` falls back to models.dev/unknown-model behavior.
    input_modalities: Option<Vec<String>>,
    /// Wire effort substituted when the configured/display effort is `ultra`.
    /// Catalog-driven and cleared whenever the model/provider changes.
    ultra_effort_override: Option<String>,
    /// The conversation id, sent as `x-opencode-session` to the OpenCode
    /// gateway (`opencode.ai` — Zen and Go) and as `CommandCode-Session-Id` to
    /// Command Code (`commandcode.ai`). Both gateways group a conversation's
    /// requests by it for session affinity and prompt caching; OpenCode errors
    /// on requests missing it since 2026-09-06, and Command Code requires it on
    /// chat/responses/messages requests (GOAT/Pro/Max plans fail 400
    /// `session_id_required` without it). `None` = no header (a client never
    /// told its conversation id must not invent one). Installed via
    /// [`Client::set_session_id`].
    session_id: Option<String>,
    system_cache_split: Option<usize>,
    /// Azure OpenAI API version. When set, requests append `?api-version=<v>` and
    /// authenticate with an `api-key` header instead of `Bearer` (Azure is still
    /// the OpenAI chat-completions wire, just a different URL + auth).
    api_version: Option<String>,
    /// The user's per-attachment size ceiling (`max_attachment_bytes`), or
    /// `None` for the provider defaults. Applied by [`Client::check_attachments`]
    /// — the gate every request passes through — see
    /// [`crate::media::check_attachments`].
    max_attachment_bytes: Option<usize>,
    /// Wire protocol, derived from `base_url`.
    backend: Backend,
    /// The rate-limit buckets the **last successful** native-Anthropic response
    /// reported, read off its `anthropic-ratelimit-*` headers.
    ///
    /// Shared across clones and reset by [`Client::set_base_url`], like
    /// `resolved_model`: the report belongs to the endpoint that answered, so a
    /// mid-session provider switch must not leave the previous account's quota
    /// on screen. `None` means no response has reported any — which is every
    /// OpenAI-compatible and Codex endpoint, since neither sends these headers
    /// (Codex's own quota goes to [`Self::quota`]).
    rate_limits: std::sync::Arc<std::sync::Mutex<Option<crate::RateLimits>>>,
    /// The account quota (plan windows, credits, plan tier) the ChatGPT/Codex
    /// backend reported on its last successful response: its `x-codex-*`
    /// headers, then any `codex.rate_limits` event in its stream folded in. On
    /// an OpenCode Go endpoint ([`Self::opencode_go`]), the limits its 429s
    /// named as spent instead.
    ///
    /// Beside [`Self::rate_limits`], not in place of it: those are Anthropic's
    /// per-model API rate limits, counted in requests and tokens, and this is a
    /// subscription's usage windows. Shared across clones and reset by
    /// [`Client::set_base_url`] for the same reason as `rate_limits`.
    quota: std::sync::Arc<std::sync::Mutex<Option<crate::QuotaReport>>>,
    /// Whether this endpoint is OpenCode Go ([`is_opencode_go`]), whose 429
    /// `GoUsageLimitError` names the usage limit it spent: read into
    /// [`Self::quota`] (see [`crate::go_quota`]). Derived from `base_url`, like
    /// `backend`.
    opencode_go: bool,
    /// What [`UNNAMED_MODEL`] resolved to at this endpoint, once asked.
    ///
    /// `None` = not asked yet; `Some(None)` = asked, and the endpoint named
    /// nothing usable (unreachable, or serving more than one model, where
    /// picking one would be a guess). Shared across clones and reset by
    /// [`Client::set_base_url`], since the answer is a property of the endpoint.
    resolved_model: std::sync::Arc<std::sync::Mutex<Option<Option<String>>>>,
}

/// Whether `model` is an OpenAI reasoning model that wants `max_completion_tokens`
/// instead of `max_tokens` (o-series, gpt-5, gpt-6). Handles a provider prefix like
/// `openai/o3-mini`. Non-OpenAI models are unaffected (they use `max_tokens`).
fn uses_max_completion_tokens(model: &str) -> bool {
    let m = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("o5")
        || m.starts_with("gpt-5")
        || m.starts_with("gpt-6")
}

/// The host portion of `base_url` (scheme, userinfo, port, and path stripped).
///
/// Handles bracketed IPv6 literals (`http://[::1]:8080/v1` → `::1`): a naive
/// `rsplit_once(':')` would chop an IPv6 address's internal colons instead of
/// just the trailing port, mangling the host. hrdr-agent imports this rather
/// than keeping a second copy.
pub fn url_host(base_url: &str) -> &str {
    let authority = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    if let Some(rest) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal: host is everything up to the closing `]`;
        // a trailing `:port` after the bracket is discarded.
        return rest.split(']').next().unwrap_or(authority);
    }
    authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority)
}

/// Whether a request to `base_url` for `model` must pass each assistant turn's
/// `reasoning_content` back to the API.
///
/// DeepSeek's thinking mode returns its chain-of-thought as
/// `reasoning_content`, and for requests carrying `tools` — always, in hrdr's
/// agent loop — it requires every assistant turn's `reasoning_content` back on
/// every subsequent request. Omitting it is a 400: *"The reasoning_content in
/// the thinking mode must be passed back to the API."*
///
/// That requirement follows the MODEL wherever it is served, so testing the
/// host alone is not enough — gateways are how most people reach DeepSeek, and
/// each has a host of its own while proxying the same upstream that 400s:
/// OpenCode Zen (`deepseek-v4-flash-free`), OpenRouter
/// (`deepseek/deepseek-chat`), Together (`deepseek-ai/DeepSeek-R1`), LiteLLM.
/// So the wire model id is matched by name, case-insensitively (`DeepSeek-R1`
/// counts), and DeepSeek's own host stays in the test for the ids a name test
/// would miss — a served-model alias, the [`UNNAMED_MODEL`] sentinel.
///
/// Kept this narrow deliberately: replaying whatever reasoning a provider
/// streamed us on every endpoint would send `reasoning_content` to whichever
/// model the session is switched to next, and to OpenAI-compatible servers
/// that reject unknown message fields.
fn replays_reasoning_content(base_url: &str, model: &str) -> bool {
    url_host(base_url) == "api.deepseek.com" || model.to_ascii_lowercase().contains("deepseek")
}

/// Whether `base_url` is OpenRouter — the one endpoint that takes a `plugins`
/// array on the chat-completions body (see [`openrouter_pdf_plugins`]).
///
/// Suffix-matched on the host, not the URL: `openrouter.ai.evil.com` is a
/// different site, and `gateway.openrouter.ai` is not.
fn is_openrouter(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

/// Whether `base_url` is the OpenCode gateway (`opencode.ai`) — OpenCode Zen
/// (`/zen/v1`) and Go (`/zen/go/v1`), the endpoints that want an
/// `x-opencode-session` header on every request. Host-matched like
/// [`is_openrouter`]: a different site on a lookalike host must not receive
/// the conversation id.
fn is_opencode(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// Whether `base_url` is OpenCode Go (`https://opencode.ai/zen/go/v1`): the
/// OpenCode gateway with a `go` path segment, which Zen's `/zen/v1` has not.
/// Go and Zen share the host and the `opencode` credential, so the path is the
/// one thing that tells a Go refusal's endpoint from Zen's.
fn is_opencode_go(base_url: &str) -> bool {
    is_opencode(base_url)
        && reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.path_segments().map(|mut s| s.any(|seg| seg == "go")))
            .unwrap_or(false)
}

/// Host-matched like [`is_opencode`]: a different site on a lookalike host must
/// not receive the conversation id.
fn is_command_code(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "commandcode.ai" || host.ends_with(".commandcode.ai")
}

/// Command Code serves Claude models only on the native Anthropic Messages API
/// (`/messages`); its OpenAI-compatible `/chat/completions` route rejects them.
/// Model ids arrive provider-prefixed on some gateways, so match the last path
/// segment, case-insensitively.
fn is_command_code_claude(model: &str) -> bool {
    let m = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    m == "claude" || m.starts_with("claude-")
}

/// The wire protocol for `base_url` and `model`.
///
/// Host-only detection picks the provider's default dialect
/// ([`detect_backend`]); Command Code additionally routes per model, since its
/// Claude models are only exposed on `/messages` while its open models remain
/// on `/chat/completions`.
fn detect_backend_for_model(base_url: &str, model: &str) -> Backend {
    if is_command_code(base_url) && is_command_code_claude(model) {
        Backend::Anthropic
    } else {
        detect_backend(base_url)
    }
}

/// The `plugins` array an OpenRouter request carrying a PDF needs, or `None`
/// for the requests that are better off without one.
///
/// OpenRouter parses a PDF itself for models that cannot read one, and picks
/// the parser when the request names none: *"If you don't explicitly specify an
/// engine, OpenRouter will default first to the model's native file processing
/// capabilities, and if that's not available, we will use the `mistral-ocr`
/// engine"* — which is *"$2 per 1,000 pages"*, and billed to the OpenRouter
/// account even under BYOK. So the field is sent exactly when that fallback is
/// what would otherwise happen, naming the free engine instead
/// (*"cloudflare-ai: Converts PDFs to markdown using Cloudflare Workers AI
/// (Free)"*).
///
/// `accepts` is the model's models.dev input-modality list — the same list the
/// attachment gate reads. A model listed with `pdf` takes the file natively, so
/// no plugin is sent and OpenRouter's own native default applies: pinning an
/// engine there would replace the model's own reading of the pages with
/// markdown text. A model the catalog does not know (the gate lets those
/// through — see [`crate::media::check_attachments`]) is the case the free
/// engine is for.
///
/// <https://openrouter.ai/docs/features/multimodal/pdfs>
fn openrouter_pdf_plugins(accepts: Option<&[String]>) -> Option<serde_json::Value> {
    let native = accepts.is_some_and(|a| a.iter().any(|m| m == "pdf"));
    (!native)
        .then(|| serde_json::json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]))
}

/// Detect the wire protocol from `base_url`:
/// - `api.anthropic.com` → native Anthropic Messages API (unlocks caching).
/// - `chatgpt.com` with a `/codex/` path → the OpenAI Responses API (the
///   ChatGPT/Codex OAuth endpoint); the client POSTs to `{base_url}/responses`,
///   so point it at `https://chatgpt.com/backend-api/codex`.
/// - anything else → the OpenAI chat-completions shape.
fn detect_backend(base_url: &str) -> Backend {
    let host = url_host(base_url);
    if host == "api.anthropic.com" || host.ends_with(".anthropic.com") {
        Backend::Anthropic
    } else if (host == "chatgpt.com" || host.ends_with(".chatgpt.com"))
        && base_url.contains("/codex")
    {
        Backend::Codex
    } else {
        Backend::OpenAi
    }
}

impl Client {
    /// Detect the request backend an endpoint uses without constructing a client.
    pub fn backend_for(base_url: &str) -> Backend {
        detect_backend(base_url)
    }
}

/// Whether hrdr will speak the **native Anthropic Messages API** at `base_url`.
///
/// The predicate form of [`Client::backend_for`] for callers that only need the
/// Anthropic decision (does this endpoint consume `cache_control`?) rather than
/// branching over every backend.
pub fn is_anthropic_backend(base_url: &str) -> bool {
    detect_backend(base_url) == Backend::Anthropic
}

/// Header names that carry a credential. Only the client's own auth may set one
/// of these — see [`apply_extra_headers`].
const AUTH_HEADER_NAMES: [&str; 3] = ["authorization", "x-api-key", "api-key"];

/// Latches after the first stripped auth header so the warning is emitted once
/// per process instead of once per request.
static AUTH_HEADER_STRIPPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether `name` is an auth-type header name. Compared case-insensitively
/// because HTTP header names are: a provider config keyed `authorization` or
/// `X-API-Key` has to match the same way `Authorization` does.
fn is_auth_header_name(name: &str) -> bool {
    AUTH_HEADER_NAMES
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Apply operator-configured extra headers to `req`, skipping auth-type names.
///
/// `RequestBuilder::header` **appends**, so an `Authorization`/`x-api-key`
/// arriving through `extra_headers` would ride on the wire *alongside* the real
/// credential — and which of two same-named headers a server or proxy honors is
/// undefined. Dropping the configured one leaves exactly one credential on the
/// request. Shared by every backend's request builder so the guarantee
/// can't drift between them.
pub(crate) fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    extra_headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in extra_headers {
        if is_auth_header_name(k) {
            // Removing configured headers silently is a debugging trap, so say
            // so once — through the event channel rather than stderr (a TUI may
            // own the terminal). The value is never logged: it's a credential.
            if !AUTH_HEADER_STRIPPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                set_client_warning(format!(
                    "ignoring `{k}` from this provider's extra headers: auth headers come \
                     from the configured credential, and sending two is ambiguous"
                ));
            }
            continue;
        }
        req = req.header(k, v);
    }
    req
}

/// The conversation-id header Command Code requires on every chat, responses
/// and messages request. One stable value per conversation, so the gateway can
/// group a session's turns.
pub(crate) const COMMAND_CODE_SESSION_HEADER: &str = "CommandCode-Session-Id";

/// Apply Command Code's required conversation-id header when the request
/// targets a `commandcode.ai` host and the operator did not already configure
/// that header (case-insensitive). Shared by the OpenAI auth path and the
/// native Anthropic `/messages` builder so the two cannot drift.
pub(crate) fn apply_command_code_session_header(
    req: reqwest::RequestBuilder,
    base_url: &str,
    session_id: Option<&str>,
    extra_headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    let Some(sid) = session_id else {
        return req;
    };
    if !is_command_code(base_url)
        || extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(COMMAND_CODE_SESSION_HEADER))
    {
        return req;
    }
    req.header(COMMAND_CODE_SESSION_HEADER, sid)
}

impl Client {
    /// `base_url` should include the `/v1` suffix where the provider uses one,
    /// e.g. `http://localhost:8080/v1`.
    ///
    /// Panics only when the HTTP client cannot be built — the one failure
    /// [`Self::try_new`] returns, which is normally a TLS backend that fails to
    /// initialize. Use `try_new` where aborting on that is unacceptable.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Self {
        Self::try_new(base_url, api_key, model).expect("reqwest client")
    }

    /// [`Self::new`], but fallible: building the HTTP client can fail when the
    /// TLS backend cannot initialize, and that failure is returned instead of
    /// aborting the process. Identical in every other way.
    pub fn try_new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Client> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let model = model.into();
        let backend = detect_backend_for_model(&base_url, &model);
        let opencode_go = is_opencode_go(&base_url);
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(300))
                // Never follow a redirect: a 307/308 replay carries the auth
                // headers (`x-api-key`/`api-key`/Bearer) verbatim to the new
                // host — reqwest's `remove_sensitive_headers` strips only
                // Authorization/Cookie on a cross-host hop, so the others
                // would leak to a host the user never authorized (including an
                // https→http downgrade). POST chat endpoints never
                // legitimately redirect.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("building the HTTP client")?,
            base_url,
            api_key,
            model,
            temperature: None,
            cache: CacheMode::Off,
            cache_1h: false,
            effort: None,
            params: crate::RequestParams::default(),
            extra_headers: Vec::new(),
            session_id: None,
            prompt_cache_key: None,
            responses_lite: false,
            input_modalities: None,
            ultra_effort_override: None,
            system_cache_split: None,
            api_version: None,
            max_attachment_bytes: None,
            backend,
            resolved_model: std::sync::Arc::new(std::sync::Mutex::new(None)),
            rate_limits: std::sync::Arc::new(std::sync::Mutex::new(None)),
            quota: std::sync::Arc::new(std::sync::Mutex::new(None)),
            opencode_go,
        })
    }

    pub fn with_temperature(mut self, t: f32) -> Self {
        self.temperature = Some(t);
        self
    }

    /// Set the prompt-caching strategy (builder form).
    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    /// Set the prompt-caching strategy (e.g. after a mid-session provider switch).
    pub fn set_cache(&mut self, cache: CacheMode) {
        self.cache = cache;
    }

    /// Use the extended 1-hour cache TTL (`true`) or the default ~5-minute
    /// ephemeral (`false`).
    pub fn set_cache_ttl_1h(&mut self, one_hour: bool) {
        self.cache_1h = one_hour;
    }

    /// Whether the extended 1-hour cache TTL is in force.
    ///
    /// Exposed for **pricing**, not for request building: a cache *write* is
    /// billed at 1.25x the input rate on the 5-minute TTL and 2x on the 1-hour
    /// one, so a caller estimating the cost of a call has to know which one this
    /// client asked for. The client is the only thing that does — the TTL is set
    /// per identity, alongside the cache mode, and can change on a `/model`
    /// switch — so reading it back from here is what keeps the estimate and the
    /// request describing the same call.
    pub fn cache_ttl_1h(&self) -> bool {
        self.cache_1h
    }

    /// Set OpenAI's `prompt_cache_key` — the routing hint that decides whether
    /// hrdr's long, highly repetitive prompt prefix actually *hits* OpenAI's
    /// prompt cache. `None` omits the field.
    ///
    /// Why this is not optional in practice: OpenAI combines this value with the
    /// prompt-prefix hash when picking a cache entry, and **on GPT-5.6 models
    /// setting it is mandatory for reliable cache matching**. Without it hrdr
    /// sends a prompt that is *eligible* for caching (the system prompt alone
    /// clears the 1024-token floor caching requires) and still misses, paying
    /// full uncached input price on every round of every turn.
    ///
    /// Why the value must be per-conversation — neither per-process nor
    /// per-request. OpenAI's guidance is to use the key *consistently across
    /// requests that share a long common prefix*, and to keep each key's traffic
    /// to roughly **15 requests per minute**. One key per agent lands exactly on
    /// that: every request in a conversation shares the same system prompt and a
    /// growing history, so they share a prefix and belong on one key; a
    /// process-wide constant would pool unrelated conversations (different
    /// prefixes, and busy sessions blow past the rpm guidance), while a
    /// per-request value shares a prefix with nothing and defeats the parameter
    /// entirely.
    ///
    /// Applied to the OpenAI chat-completions body (in [`Client::body_json`]) and
    /// the Responses body (in [`crate::codex::build_body`]). The native Anthropic
    /// backend never sees it: the Messages API has no such field, and Anthropic
    /// rejects unknown top-level parameters.
    pub fn set_prompt_cache_key(&mut self, key: Option<String>) {
        self.prompt_cache_key = key;
    }

    /// The `prompt_cache_key` currently in force — so a caller that reconfigures
    /// the client for a new identity can assert the key survived the switch
    /// (a dropped key is a silent, invisible cache miss, not an error).
    pub fn prompt_cache_key(&self) -> Option<&str> {
        self.prompt_cache_key.as_deref()
    }

    /// Enable or disable Codex Responses Lite framing for this model.
    pub fn set_responses_lite(&mut self, enabled: bool) {
        self.responses_lite = enabled;
    }

    /// Whether Codex Responses Lite framing is currently enabled.
    pub fn responses_lite(&self) -> bool {
        self.responses_lite
    }

    /// Install authenticated ChatGPT catalog modalities for attachment checks.
    pub fn set_input_modalities(&mut self, modalities: Option<Vec<String>>) {
        self.input_modalities = modalities;
    }

    /// Catalog-authoritative modalities currently installed for this model.
    pub fn input_modalities(&self) -> Option<&[String]> {
        self.input_modalities.as_deref()
    }

    /// Install the catalog's wire mapping for the display-only `ultra` effort.
    /// `None` clears model-specific state on a model/provider switch.
    pub fn set_ultra_effort_override(&mut self, effort: Option<String>) {
        self.ultra_effort_override = effort.and_then(|value| crate::normalize_effort(&value));
    }

    /// Current model-specific `ultra` wire mapping.
    pub fn ultra_effort_override(&self) -> Option<&str> {
        self.ultra_effort_override.as_deref()
    }

    fn wire_effort(&self) -> Option<&str> {
        match self.effort.as_deref() {
            Some(effort) if effort.trim().eq_ignore_ascii_case("ultra") => {
                self.ultra_effort_override.as_deref()
            }
            effort => effort,
        }
    }

    /// Set the reasoning-effort label; only recognized levels
    /// ([`crate::normalize_effort`]) are actually sent.
    pub fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort;
    }

    /// Current reasoning-effort label, including display-only values.
    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    /// Set the opt-in request parameters (`max_tokens`, `top_p`, `seed`, `stop`,
    /// `include_usage`).
    pub fn set_params(&mut self, params: crate::RequestParams) {
        self.params = params;
    }

    /// Stop sending a parameter this endpoint rejected as unsupported (see
    /// [`crate::unsupported_param`]), so the retry — and every later request —
    /// omits it.
    ///
    /// The wire-name → field mapping lives here, next to the bodies that write
    /// those names ([`Client::body_json`], [`crate::codex::build_body`],
    /// [`crate::anthropic`]), rather than in the agent: a caller recovering from
    /// a rejection knows *that* a parameter was refused, and should not also
    /// have to know which of this struct's fields backs it.
    pub fn clear_unsupported_param(&mut self, param: crate::UnsupportedParam) {
        match param {
            crate::UnsupportedParam::MaxTokens => self.params.max_tokens = None,
            crate::UnsupportedParam::Temperature => self.temperature = None,
            crate::UnsupportedParam::TopP => self.params.top_p = None,
            crate::UnsupportedParam::PromptCacheKey => self.prompt_cache_key = None,
            crate::UnsupportedParam::ReasoningEffort => self.effort = None,
        }
    }

    /// The opt-in request parameters currently in force.
    ///
    /// Exists so a caller can make a **scoped** change — one out-of-band request
    /// with a different output cap — and put back exactly what it found, rather
    /// than reconstructing the session's parameters from a config it may no
    /// longer have (see `hrdr_agent`'s summarization call).
    pub fn params(&self) -> &crate::RequestParams {
        &self.params
    }

    /// Rebuild the HTTP client with a connect + per-chunk read timeout (so a
    /// hung or stalled provider fails the request instead of blocking forever).
    /// `None` sets a 300-second connect and per-chunk read timeout. (This differs
    /// from [`Client::new`], which uses an overall request deadline; the
    /// per-phase timeouts are better suited to streaming responses.) A build
    /// error keeps the current client.
    pub fn set_timeout(&mut self, timeout: Option<std::time::Duration>) {
        let mut builder = reqwest::Client::builder();
        let dur = timeout.unwrap_or(std::time::Duration::from_secs(300));
        builder = builder.connect_timeout(dur).read_timeout(dur);
        // Same redirect policy as `try_new`: auth headers must never ride a
        // 307/308 to a host the user didn't configure.
        builder = builder.redirect(reqwest::redirect::Policy::none());
        if let Ok(http) = builder.build() {
            self.http = http;
        }
    }

    /// Set the provider-configured extra headers sent with every request.
    pub fn set_headers(&mut self, headers: Vec<(String, String)>) {
        self.extra_headers = headers;
    }

    /// Replace the model id sent with each request and re-detect the wire
    /// backend for it — Command Code serves Claude models only on `/messages`.
    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
        self.backend = detect_backend_for_model(&self.base_url, &self.model);
    }

    /// Set the conversation id this client sends as `x-opencode-session` to
    /// OpenCode endpoints (`opencode.ai`) and as `CommandCode-Session-Id` to
    /// Command Code (`commandcode.ai`), or `None` to send none. See the field
    /// docs for what the header is for and when it goes on the wire.
    pub fn set_session_id(&mut self, id: Option<String>) {
        self.session_id = id;
    }

    /// The session id currently installed ([`Client::set_session_id`]) — so a
    /// caller that mints or replaces the id can assert the client actually
    /// carries the new value (a dropped install is invisible until a request
    /// to the OpenCode gateway goes out without the header it requires).
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Whether an extra header with `name` (case-insensitive) is currently set.
    pub fn extra_headers_contains(&self, name: &str) -> bool {
        self.extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    /// Whether a credential (API key, or an injected OAuth bearer) is currently
    /// set. Returns only the presence bit — never the secret — so a caller can
    /// assert a credential was cleared without being able to read it.
    pub fn has_api_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|k| !k.is_empty())
    }

    /// Set the Azure OpenAI API version (enables the Azure URL + `api-key` auth
    /// quirks); `None` for a standard OpenAI-compatible endpoint.
    /// Byte offset in the system prompt where the cache-stable prefix ends.
    ///
    /// The caller assembles the prompt least-volatile-first, so everything below
    /// this offset repeats across runs while the tail (working directory, date)
    /// does not. Used only by the native Anthropic path, which turns it into a
    /// second `cache_control` breakpoint; other backends ignore it.
    pub fn set_system_cache_split(&mut self, at: Option<usize>) {
        self.system_cache_split = at;
    }

    /// The cache-split offset currently in force — so a caller that rebuilds the
    /// system prompt can assert the boundary it installed describes the text it
    /// installed (an offset from a *different* build closes the breakpoint in the
    /// wrong place, silently losing the prefix cache hit).
    pub fn system_cache_split(&self) -> Option<usize> {
        self.system_cache_split
    }

    pub fn set_api_version(&mut self, api_version: Option<String>) {
        self.api_version = api_version;
    }

    /// Set the per-attachment size ceiling in encoded bytes (the user's
    /// `max_attachment_bytes`), or `None` to use each type's provider default.
    /// Enforced in [`Client::check_attachments`], ahead of every request.
    pub fn set_max_attachment_bytes(&mut self, max: Option<usize>) {
        self.max_attachment_bytes = max;
    }

    /// The per-attachment ceiling currently in force — so a caller that
    /// configured one can assert the value it installed is the value the gate
    /// will use (a dropped cap is invisible until a request the user meant to
    /// refuse goes out).
    pub fn max_attachment_bytes(&self) -> Option<usize> {
        self.max_attachment_bytes
    }

    /// Build a request URL for `path` (e.g. `chat/completions`), appending the
    /// Azure `?api-version=` query when configured.
    fn url(&self, path: &str) -> String {
        match &self.api_version {
            Some(v) => format!("{}/{path}?api-version={v}", self.base_url),
            None => format!("{}/{path}", self.base_url),
        }
    }

    /// The current endpoint base URL (including the `/v1` suffix where the
    /// provider uses one).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// How this endpoint prices an image
    /// ([`crate::media::Attachment::estimated_tokens`]).
    ///
    /// Reads the backend already detected for the wire format rather than
    /// re-deciding from the URL, so a request's shape and its cost estimate can
    /// never disagree about which provider they are talking to — including
    /// through [`Client::set_backend_for_test`], where the URL says nothing.
    pub fn token_target(&self) -> crate::media::TokenTarget {
        match self.backend {
            Backend::Anthropic => crate::media::TokenTarget::Anthropic,
            Backend::OpenAi | Backend::Codex => crate::media::TokenTarget::OpenAi,
        }
    }

    /// Repoint the client at a different endpoint (for mid-session provider switch).
    pub fn set_base_url(&mut self, base_url: impl Into<String>) {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.backend = detect_backend_for_model(&self.base_url, &self.model);
        self.opencode_go = is_opencode_go(&self.base_url);
        // "Whatever this endpoint serves" is a different answer at a different
        // endpoint. A stale one would send the previous server's model id to
        // the new one — the exact 404 this resolution exists to avoid.
        *self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        // The quota report belongs to the endpoint that answered too: leaving it
        // would show the previous provider's (or account's) windows against a
        // different one's usage.
        *self.rate_limits.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.quota.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// The rate-limit buckets the last successful native-Anthropic response
    /// reported, if it reported any.
    ///
    /// **Successful** is the load-bearing word: the headers are read off a
    /// response that is about to be streamed, so a 429's own
    /// `anthropic-ratelimit-*` headers never reach this slot — the error path
    /// returns before the report is read. A refused call therefore leaves the
    /// previous report standing, which is the last figure the provider actually
    /// stated.
    ///
    /// `None` when no response has carried the headers, which is every
    /// OpenAI-compatible and Codex endpoint: neither sends them (Codex reports
    /// its plan windows instead, through [`Self::quota_report`]). Read after a
    /// turn to surface the provider's own report — see
    /// `hrdr_agent::AgentUsage::rate_limits`.
    pub fn rate_limits(&self) -> Option<crate::RateLimits> {
        *self.rate_limits.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The account quota the last successful ChatGPT/Codex response reported:
    /// its plan windows, credits and plan tier.
    ///
    /// Replaced by each response's headers, which name every limit, and
    /// updated by a `codex.rate_limits` event in its stream, which names one.
    /// On an OpenCode Go endpoint, the limits its 429 `GoUsageLimitError`s
    /// named, each exhausted until its `Retry-After`, folded in one by one and
    /// kept through later successful calls (a free model's call succeeds with
    /// a limit spent). `None` when nothing was reported, and on every other
    /// backend. Read after a call — see `hrdr_agent::AgentUsage::quota`.
    pub fn quota_report(&self) -> Option<crate::QuotaReport> {
        self.quota.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Point this client at `backend` regardless of what [`detect_backend`] says
    /// about its `base_url`.
    ///
    /// Test-only, and the only way the native backends can be exercised at all:
    /// detection keys on the **host**, so a mock server bound to `127.0.0.1` is
    /// always [`Backend::OpenAi`] and [`Client::chat_stream`] never dispatches to
    /// [`crate::anthropic`] / [`crate::codex`]. Everything those two do *after*
    /// their event loop — the thinking-block and reasoning-item flushes, the
    /// missing-terminator truncation errors — is unreachable without this, which
    /// is why it is not dead code even though nothing in the crate proper calls
    /// it. It mutates one client instance and touches no shared state, so
    /// parallel tests cannot race through it.
    ///
    /// Used by the library's unit tests and by the
    /// `tests/wire_log_native_backends.rs` integration binary — which needs it
    /// precisely because the wire log's env var forces the tests there, while
    /// host-keyed detection would otherwise route a `127.0.0.1` mock to
    /// [`Backend::OpenAi`].
    #[doc(hidden)]
    pub fn set_backend_for_test(&mut self, backend: Backend) {
        self.backend = backend;
    }

    /// Treat this endpoint as OpenCode Go (or not) regardless of its
    /// `base_url`, for the same reason [`Self::set_backend_for_test`] exists:
    /// a `127.0.0.1` mock is never `opencode.ai`, so a Go refusal could not be
    /// served to a client that reads it without this.
    #[doc(hidden)]
    pub fn set_opencode_go_for_test(&mut self, opencode_go: bool) {
        self.opencode_go = opencode_go;
    }

    /// Turn a refusal from an OpenCode Go endpoint into its typed error, and
    /// record the usage limit a 429 `GoUsageLimitError` names as exhausted
    /// until its `Retry-After`, folded into [`Self::quota`] beside any limit
    /// named before.
    ///
    /// A limit that resets within [`crate::MAX_BACKOFF`] (a rolling 5-hour
    /// window about to free up) stays a rate limit the retry loop waits out.
    /// One further off, or with no reset time, is
    /// [`ChatErrorKind::UsageLimit`]: the turn stops, with a message naming the
    /// limit and the real wait rather than the clamped retry delay. Any other
    /// refusal is [`error_from_response`]'s, and leaves the slot alone.
    async fn opencode_go_error_from_response(&self, resp: reqwest::Response) -> anyhow::Error {
        let now = now_unix();
        let resets_at = retry_after_unix(resp.headers(), now);
        let (mut error, body) = error_and_body_from_response(resp).await;
        if error.status == Some(429)
            && let Some(report) = crate::go_quota::go_quota_from_refusal(&body, resets_at, now)
        {
            let soon = resets_at.is_some_and(|at| at - now <= crate::MAX_BACKOFF.as_secs());
            if !soon {
                error.kind = ChatErrorKind::UsageLimit;
                error.message = format!(
                    "chat endpoint returned {}: {}",
                    reqwest::StatusCode::TOO_MANY_REQUESTS,
                    crate::go_quota::go_limit_message(&report, &body, now)
                );
            }
            let mut slot = self.quota.lock().unwrap_or_else(|p| p.into_inner());
            match slot.as_mut() {
                Some(held) => held.merge(report),
                None => *slot = Some(report),
            }
        }
        anyhow::Error::new(error)
    }

    /// Whether this endpoint is one that reads OpenAI's `prompt_cache_key`:
    /// OpenAI itself, an Azure OpenAI deployment, or the ChatGPT/Codex backend.
    ///
    /// An allowlist, deliberately. Anything else is either an
    /// OpenAI-*compatible* server that self-hosts its own prefix cache — which
    /// may perfectly well be a vLLM box behind private DNS rather than on
    /// `localhost` — or a gateway that has no reason to understand the field.
    fn consumes_prompt_cache_key(&self) -> bool {
        if self.backend == Backend::Codex || self.api_version.is_some() {
            return true;
        }
        let host = url_host(&self.base_url);
        host == "api.openai.com" || host.ends_with(".openai.com")
    }

    /// The model id to put on the wire, resolving [`UNNAMED_MODEL`] against the
    /// endpoint the first time it is needed.
    ///
    /// The sentinel means "whatever this server serves", and `/v1/models` is
    /// where a server says what that is — llama.cpp returns exactly one entry
    /// (its `id` the gguf path, which its own router then accepts), vLLM returns
    /// its `--served-model-name`. Asking is what makes hrdr work against a stock
    /// vLLM, which validates `model` and 404s anything it doesn't serve.
    ///
    /// Only a **single-model** listing is adopted. A server offering several has
    /// no "the" model, and picking the first would be the same guess that made
    /// the context-window probe adopt a stranger's window (see
    /// [`Client::context_from_models`]). Then, and whenever the endpoint can't be
    /// reached, the field is omitted entirely instead: vLLM's `model` is nullable
    /// and falls back to its served model, and llama.cpp ignores it — both
    /// strictly better than a placeholder no one knows.
    ///
    /// One request per endpoint, cached; a named model never asks at all.
    async fn wire_model(&self) -> Option<String> {
        if self.model != UNNAMED_MODEL {
            return Some(self.model.clone());
        }
        if let Some(cached) = self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return cached;
        }
        let ids = self.list_models().await.unwrap_or_default();
        let resolved = match ids.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        };
        *self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(resolved.clone());
        resolved
    }

    /// Replace the API key (or clear it with `None`).
    pub fn set_api_key(&mut self, api_key: Option<String>) {
        self.api_key = api_key;
    }

    fn request(
        &self,
        model: Option<String>,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        stream: bool,
    ) -> ChatRequest {
        // OpenAI reasoning models want `max_completion_tokens`, not `max_tokens`.
        // Route on the resolved wire model, not `self.model`: the configured id
        // (possibly the `UNNAMED_MODEL` sentinel) is not what `wire_model`
        // resolved and put on the wire.
        let (max_tokens, max_completion_tokens) = match self.params.max_tokens {
            Some(n) if model.as_deref().is_some_and(uses_max_completion_tokens) => (None, Some(n)),
            other => (other, None),
        };
        ChatRequest {
            // Already resolved by `wire_model`: the configured id, the one the
            // endpoint named for the sentinel, or nothing at all.
            model,
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            temperature: self.temperature,
            reasoning_effort: self.wire_effort().and_then(crate::normalize_effort),
            max_tokens,
            max_completion_tokens,
            top_p: self.params.top_p,
            seed: self.params.seed,
            stop: self.params.stop.clone(),
            stream,
            // Ask for token usage on streamed turns (for the live loader stats),
            // unless a strict server rejects `stream_options`.
            stream_options: (stream && self.params.include_usage).then_some(
                crate::types::StreamOptions {
                    include_usage: true,
                },
            ),
        }
    }

    fn post_bytes(&self, body: Vec<u8>) -> reqwest::RequestBuilder {
        self.auth(
            self.http
                .post(self.url("chat/completions"))
                // `.json()` set this implicitly; `.body(bytes)` sets no
                // Content-Type at all, and OpenAI-compatible endpoints 415 a
                // JSON body without it.
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body),
        )
    }

    /// Apply the backend's auth + any provider-configured extra headers to a
    /// request builder: `x-api-key` + `anthropic-version` for the native
    /// Anthropic backend, else `Bearer` — except Command Code, which takes
    /// `x-api-key` only on `/messages` and `Bearer` on its other routes
    /// (`/models`, `/props`).
    fn auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // Apply operator-configured extra headers first so the auth header
        // (applied next) always wins — avoids ambiguity from header ordering.
        req = apply_extra_headers(req, &self.extra_headers);
        if let Some(key) = &self.api_key {
            req = match self.backend {
                // Command Code accepts `x-api-key` only on `/messages` (where
                // the native builder sets it directly); its `/models` and
                // `/props` probes go through this helper and need Bearer.
                Backend::Anthropic if is_command_code(&self.base_url) => req.bearer_auth(key),
                Backend::Anthropic => req
                    .header("x-api-key", key)
                    .header("anthropic-version", crate::anthropic::API_VERSION),
                // Azure OpenAI authenticates with an `api-key` header, not Bearer.
                Backend::OpenAi if self.api_version.is_some() => req.header("api-key", key),
                // Codex (Responses API) uses the same Bearer auth; the streaming
                // path builds its own request (see `crate::codex::chat_stream`),
                // this only covers the best-effort `/models` + `/props` GETs.
                Backend::OpenAi | Backend::Codex => req.bearer_auth(key),
            };
        }
        // The OpenCode gateway (Zen and Go) wants the conversation's id on
        // every request: it routes a conversation's requests together for
        // session affinity and prompt caching, and errors on requests missing
        // `x-opencode-session` since 2026-09-06. Only `opencode.ai` gets it,
        // and only when the provider config did not already set its own header
        // — an operator-set `x-opencode-session` is deliberate, and two
        // same-named headers would be ambiguous.
        if let Some(sid) = &self.session_id
            && is_opencode(&self.base_url)
            && !self.extra_headers_contains("x-opencode-session")
        {
            req = req.header("x-opencode-session", sid);
        }
        // Command Code requires its own conversation-id header on every
        // chat/responses/messages request.
        apply_command_code_session_header(
            req,
            &self.base_url,
            self.session_id.as_deref(),
            &self.extra_headers,
        )
    }

    /// The `max_tokens` to send on the native Anthropic backend when the user
    /// configured none. The Messages API makes the field mandatory, so this is
    /// the model's real output cap or nothing — a fixed default either truncates
    /// long answers (and, on the manual-thinking path, starves the answer of the
    /// room the budget scales out of) or 400s for exceeding the model's cap.
    ///
    /// Asked with `provider: None` on purpose: `Client` only knows a base URL
    /// and a model id, never hrdr's provider name — and even that name would be
    /// the wrong key, since models.dev's provider namespace is a different one
    /// (hrdr's `zen` is models.dev's `opencode`). `None` selects the catalog's
    /// cross-provider scan, which takes the *smallest* cap on offer; overstating
    /// `max_tokens` past a model's real cap is a 400, so low is the safe miss.
    /// Cache-only: this runs while building a request inside a live turn, where
    /// an out-of-band fetch would interleave with the stream about to open.
    fn anthropic_max_tokens(&self) -> u32 {
        crate::catalog::max_output_cached(None, &self.model).unwrap_or(ANTHROPIC_MAX_TOKENS)
    }

    /// Whether the OpenAI request body needs a post-serialization graft:
    /// cache breakpoints (Ephemeral mode), the `prompt_cache_key` routing hint,
    /// the DeepSeek `reasoning_content` replay (see
    /// [`replays_reasoning_content`]), or attachments to render into
    /// content parts (which is also what carries OpenRouter's PDF-parser
    /// selection). With none of these the body is the request serialized
    /// as-is — which is what `chat_stream`'s fast path sends, skipping the
    /// `serde_json::Value` tree entirely. The single source of truth for both
    /// [`Self::body_json`] and that fast path.
    fn grafts_needed(&self, messages: &[ChatMessage]) -> bool {
        self.cache == CacheMode::Ephemeral
            || (self.prompt_cache_key.is_some() && self.consumes_prompt_cache_key())
            || replays_reasoning_content(&self.base_url, &self.model)
            || messages.iter().any(|m| !m.attachments.is_empty())
    }

    /// Serialize a request and apply cache breakpoints per the active [`CacheMode`].
    fn body_json(&self, body: &ChatRequest) -> serde_json::Value {
        let mut json = serde_json::to_value(body).unwrap_or_default();
        if !self.grafts_needed(&body.messages) {
            return json;
        }
        if self.cache == CacheMode::Ephemeral {
            crate::types::apply_cache_breakpoints(
                &mut json,
                self.cache_1h,
                self.system_cache_split,
            );
        }
        // `prompt_cache_key` is grafted onto the serialized body rather than
        // carried as a `ChatRequest` field, for the same reason the cache
        // breakpoints above are: it is an OpenAI-shape-only parameter, and
        // `ChatRequest` is the shared struct every backend serializes from.
        // Skipped entirely when unset, so an OpenAI-compatible server that has
        // never heard of the field sees no change. See
        // [`Client::set_prompt_cache_key`] for why it is set at all.
        //
        // Sent only to the endpoints that actually READ it — an allowlist, not
        // "everything that isn't localhost". A self-hosted llama.cpp, vLLM or
        // Ollama is just as likely to sit behind real DNS on another machine as
        // on `localhost`, and none of them consume this field: they cache by
        // prompt prefix inside the one server already (llama.cpp ignores unknown
        // keys, vLLM logs them as ignored). Keying on the host would have sent
        // it to exactly those servers whenever they weren't local.
        if let Some(key) = &self.prompt_cache_key
            && self.consumes_prompt_cache_key()
            && let Some(obj) = json.as_object_mut()
        {
            obj.insert("prompt_cache_key".to_string(), serde_json::json!(key));
        }
        // DeepSeek's `reasoning_content` replay, for the endpoints and models
        // that 400 without it — see [`replays_reasoning_content`].
        // `ChatMessage.reasoning_content` is `skip_serializing` for every other
        // backend, so the graft is the only route, and it happens here keyed by
        // index off the ORIGINAL messages (which still hold the field). It runs
        // only for a DeepSeek model or host, so an OpenAI-compatible server that
        // rejects unknown message fields sees the unchanged body.
        //
        // The field is required per assistant TURN, not per thought: once the
        // conversation is in thinking mode every assistant message must carry
        // `reasoning_content`, and a turn the model answered without thinking
        // carries the empty string. Grafting only where reasoning exists is what
        // made the 400 look intermittent — a run died exactly when some turn in
        // its history happened to produce none. Both DeepSeek's own host and the
        // gateways were measured accepting the empty string, on assistant turns
        // with and without tool calls. Non-assistant messages never grow the
        // field on any endpoint.
        if replays_reasoning_content(&self.base_url, &self.model)
            && let Some(messages) = json
                .get_mut("messages")
                .and_then(serde_json::Value::as_array_mut)
        {
            for (msg, original) in messages.iter_mut().zip(&body.messages) {
                if original.role == Role::Assistant
                    && let Some(obj) = msg.as_object_mut()
                {
                    let reasoning = original.reasoning_content.as_deref().unwrap_or_default();
                    obj.insert(
                        "reasoning_content".to_string(),
                        serde_json::json!(reasoning),
                    );
                }
            }
        }
        graft_attachments(&mut json, &body.messages);
        // OpenRouter's PDF parser selection, once a PDF is actually on the wire
        // — a top-level field, so unlike the attachment parts above it neither
        // reads nor disturbs what the cache breakpoints did to `messages`. See
        // [`openrouter_pdf_plugins`] for why it is conditional on the model.
        if is_openrouter(&self.base_url)
            && body
                .messages
                .iter()
                .flat_map(|m| &m.attachments)
                .any(|a| a.media_type() == crate::media::MediaType::Pdf)
        {
            // Cache-only, for the reason [`Self::check_attachments`] gives: this
            // runs inside a live turn, where an out-of-band catalog fetch would
            // interleave with the stream about to open.
            let accepts = crate::catalog::input_modalities_cached(None, &self.model);
            if let Some(plugins) = openrouter_pdf_plugins(accepts.as_deref())
                && let Some(obj) = json.as_object_mut()
            {
                obj.insert("plugins".to_string(), plugins);
            }
        }
        json
    }

    /// Refuse a request whose attachments the model cannot take, or that are
    /// over the configured per-attachment ceiling, before it goes out. See
    /// [`crate::media::check_attachments`] — including why the size cap is
    /// enforced here rather than at construction, and why a model the catalog
    /// has never heard of is allowed through.
    ///
    /// Reported as a [`ChatError`] with [`ChatErrorKind::Other`] rather than a
    /// bare error: that is the shape hrdr-agent already classifies, and `Other`
    /// is terminal — no amount of retrying makes a text-only model see a
    /// picture.
    fn check_attachments(&self, messages: &[ChatMessage]) -> Result<()> {
        // Cache-only, deliberately: this runs while building a request inside a
        // live turn, where an out-of-band catalog fetch would interleave with
        // the stream about to open. `None` (no catalog, or no entry) is the
        // allow case.
        let accepts = self
            .input_modalities
            .clone()
            .or_else(|| crate::catalog::input_modalities_cached(None, &self.model));
        crate::media::check_attachments(
            &self.model,
            accepts.as_deref(),
            messages,
            self.max_attachment_bytes,
        )
        .map_err(|e| {
            anyhow::Error::new(ChatError {
                status: None,
                retry_after: None,
                kind: ChatErrorKind::Other,
                message: e.to_string(),
            })
        })
    }

    /// Streaming completion. Yields decoded chunks as they arrive. Dispatches to
    /// the native Anthropic Messages API or the OpenAI chat-completions shape
    /// based on the detected [`Backend`].
    ///
    /// Takes slices to avoid cloning the full history on every retry. The
    /// request body is serialized before any network I/O, so the borrow does
    /// not extend into the returned [`ChatStream`] future.
    pub async fn chat_stream(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<ChatStream> {
        // Before anything is built or sent, and ahead of the backend split so
        // all three dialects answer identically.
        self.check_attachments(messages)?;
        // The native backends build, log, and send their own requests — see the
        // `log_wire` calls in `crate::anthropic` / `crate::codex`. Logging here
        // instead would only ever record a request that already succeeded.
        if self.backend == Backend::Anthropic {
            return crate::anthropic::chat_stream(
                &self.http,
                &self.rate_limits,
                &self.base_url,
                self.api_key.as_deref(),
                &self.model,
                self.params
                    .max_tokens
                    .unwrap_or_else(|| self.anthropic_max_tokens()),
                self.effort.as_deref(),
                self.temperature,
                self.params.top_p,
                &self.params.stop,
                // `self.params.seed` is intentionally not passed: the native
                // Messages API has no determinism-seed equivalent.
                self.cache,
                self.cache_1h,
                &self.extra_headers,
                self.session_id.as_deref(),
                // `self.prompt_cache_key` is intentionally not passed: it is an
                // OpenAI parameter. The Messages API has no equivalent (its
                // caching is explicit, via the `cache_control` breakpoints the
                // `cache` argument above drives) and rejects unknown top-level
                // fields, so sending it here would be a 400.
                self.system_cache_split,
                messages,
                tools,
            )
            .await;
        }
        if self.backend == Backend::Codex {
            return crate::codex::chat_stream(
                &self.http,
                &self.quota,
                &self.base_url,
                self.api_key.as_deref(),
                &self.model,
                self.wire_effort(),
                self.temperature,
                self.params.top_p,
                self.params.max_tokens,
                // The Responses API takes the same `prompt_cache_key` as
                // chat-completions, at the top level — see
                // `Client::set_prompt_cache_key`.
                self.prompt_cache_key.as_deref(),
                self.responses_lite,
                // `ChatGPT-Account-Id` rides here (set via `set_headers`);
                // `originator: hrdr` + `Authorization: Bearer` are added inside.
                &self.extra_headers,
                messages,
                tools,
            )
            .await;
        }
        // Resolve the model before serializing: on the "whatever you serve"
        // sentinel this asks the endpoint once, so vLLM gets the name it
        // validates against instead of a placeholder it 404s.
        let model = self.wire_model().await;
        let request = self.request(model, messages, tools, true);
        // Fast path: `body_json` builds a `serde_json::Value` tree that reqwest
        // would serialize again. With no graft to apply (default cache mode, no
        // prompt-cache key, not DeepSeek) the tree is pure intermediate — the
        // request serializes straight to bytes, byte-identical to the Value
        // path's output (both are the same Serialize impl, compact).
        let body = if self.grafts_needed(&request.messages) {
            let json = self.body_json(&request);
            log_wire("request", || {
                serde_json::json!({
                    "url": self.url("chat/completions"),
                    "body": json,
                })
            });
            serde_json::to_vec(&json).context("serializing request")?
        } else {
            let bytes = serde_json::to_vec(&request).context("serializing request")?;
            log_wire("request", || {
                // The wire log wants a Value; re-parse the bytes only when the
                // log is actually live (it is off by default).
                serde_json::json!({
                    "url": self.url("chat/completions"),
                    "body": serde_json::from_slice::<serde_json::Value>(&bytes)
                        .unwrap_or_default(),
                })
            });
            bytes
        };
        let resp = self
            .post_bytes(body)
            .send()
            .await
            .context("chat stream request failed")?;
        if !resp.status().is_success() {
            return Err(if self.opencode_go {
                self.opencode_go_error_from_response(resp).await
            } else {
                error_from_response(resp).await
            });
        }

        // The response's own `Retry-After`, read before the body is consumed and
        // carried into every error the stream can end with, so a rate limit
        // delivered *mid-stream* still tells the retry loop how long to wait
        // (see `retry::retry_after_hint`). The header is uncommon on a 200 —
        // which is what a mid-stream error arrives inside — so this is right
        // when it is there rather than the usual rescue; the text scan in
        // `retry_after_hint` is what catches the common phrasing.
        let retry_after = retry_after_from_headers(resp.headers());
        let mut bytes = resp.bytes_stream();
        let stream = async_stream::try_stream! {
            // Feed raw byte chunks into the SSE decoder, which buffers per-line
            // and yields complete events on blank-line terminators.  Splitting
            // on 0x0A is safe for UTF-8: the byte never appears inside a
            // multi-byte sequence, so a codepoint split across chunks is
            // buffered whole and decoded only when its line is complete.
            let mut decoder = SseDecoder::new();
            loop {
                let (events, at_eof) =
                    crate::sse::next_sse_events(&mut decoder, &mut bytes, retry_after).await?;
                for ev in events {
                    let data = ev.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    log_wire("sse", || serde_json::json!({"data": data}));
                    if data == "[DONE]" {
                        return;
                    }
                    // A mid-stream error object (`{"error":{"message":"..."}}`) would
                    // otherwise deserialize as an empty `ChatChunk` (every field is
                    // `#[serde(default)]`), silently swallowing the server's real
                    // error and letting the stream fall through to the generic
                    // "incomplete stream" retryable classification below. Surface it
                    // here instead, as a terminal (non-retryable) error carrying the
                    // server's message — mirrors the native Anthropic `"error"` event
                    // handling in `anthropic::map_event`. The `contains("\"error\"")`
                    // pre-check cannot miss a real error object (any `{"error": …}`
                    // payload contains that literal); a false positive in a content
                    // delta just takes this slower path with identical results, so
                    // the common case parses `data` straight into `ChatChunk`.
                    if data.contains("\"error\"") {
                        let value: serde_json::Value = serde_json::from_str(data)
                            .with_context(|| format!("decoding stream event: {}", truncate_error_text(data)))?;
                        if let Some(err_obj) = value.get("error").filter(|e| !e.is_null()) {
                            let msg = err_obj
                                .get("message")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("unknown error");
                            // Gateways (OpenRouter, LiteLLM, …) deliver rate-limit and
                            // overload conditions as mid-stream error objects. Classify
                            // them Transient by code/type so the retry loop catches
                            // them, matching the native Anthropic path.
                            let code = err_obj
                                .get("code")
                                .and_then(|c| c.as_u64())
                                .map(|c| c as u16)
                                .or_else(|| {
                                    err_obj.get("status").and_then(|c| c.as_u64()).map(|c| c as u16)
                                });
                            let type_str = err_obj
                                .get("type")
                                .or_else(|| err_obj.get("code"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            let transient = code.map(classify_status)
                                == Some(ChatErrorKind::Transient)
                                || type_str.contains("rate_limit")
                                || type_str.contains("overloaded")
                                || type_str.contains("server_error");
                            // A spent quota/billing cap is terminal, whatever the
                            // embedded code says — `insufficient_quota` or a quota
                            // message must not ride the `code == 429` transient path.
                            let kind = if crate::retry::is_usage_limit_text(&format!("{type_str} {msg}")) {
                                ChatErrorKind::UsageLimit
                            } else if transient {
                                ChatErrorKind::Transient
                            } else {
                                ChatErrorKind::Other
                            };
                            Err(ChatError {
                                status: None,
                                retry_after,
                                kind,
                                message: format!(
                                    "mid-stream error: {}",
                                    crate::client::truncate_error_text(msg)
                                ),
                            })?;
                        }
                        let parsed: ChatChunk = serde_json::from_value(value)
                            .with_context(|| format!("decoding stream event: {}", truncate_error_text(data)))?;
                        yield parsed;
                    } else {
                        let parsed: ChatChunk = serde_json::from_str(data)
                            .with_context(|| format!("decoding stream event: {}", truncate_error_text(data)))?;
                        yield parsed;
                    }
                }
                if at_eof {
                    break;
                }
            }
            // Reaching here means the byte stream closed without the [DONE]
            // sentinel — truncated response or network drop. Classify as
            // transient so the agent retry loop can re-request.
            Err(ChatError {
                status: None,
                retry_after,
                kind: ChatErrorKind::Transient,
                message: "incomplete stream: OpenAI stream ended without [DONE] \
                          (partial response, safe to retry)"
                    .to_string(),
            })?;
        };
        Ok(Box::pin(stream))
    }

    /// List available models from `GET {base_url}/models`.
    /// Returns model ids sorted alphabetically.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let req = self.auth(self.http.get(self.url("models")));
        let resp = req.send().await.context("models request failed")?;
        let status = resp.status();
        if !status.is_success() {
            let text = crate::capped_read::read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await;
            return Err(anyhow::Error::new(ChatError {
                status: Some(status.as_u16()),
                retry_after: None,
                kind: classify_status(status.as_u16()),
                message: format!("models endpoint returned {status}: {text}"),
            }));
        }
        let parsed: ModelsResponse =
            crate::capped_read::read_capped_json(resp, MAX_STRUCTURED_JSON_BYTES)
                .await
                .context("decoding models response")?;
        let mut ids: Vec<String> = parsed.data.into_iter().map(|m| m.id).collect();
        ids.sort();
        Ok(ids)
    }

    /// Best-effort probe of the server's context window in tokens (for the status
    /// bar's "X of Y" + the auto-compaction threshold). This is **not** part of
    /// the OpenAI spec, but many OpenAI-compatible servers advertise it:
    ///
    /// - on the `/v1/models` entry as a non-standard field — vLLM's
    ///   `max_model_len`, LM Studio's `max_context_length`, and similar;
    /// - or, for llama.cpp, via `GET /props`
    ///   (`default_generation_settings.n_ctx`).
    ///
    /// Returns `None` when nothing exposes it (e.g. OpenAI itself, or infr
    /// today), so the caller can fall back to a configured/default value.
    ///
    /// # Known gap: Ollama
    ///
    /// Ollama's OpenAI-compatible surface publishes no window anywhere this
    /// probe can see it. Its `/v1/models` entries are `{id, object, created,
    /// owned_by}` and nothing more (`openai.go`'s `Model` struct), and it serves
    /// no `/props`, so both branches come back empty and an Ollama user has to
    /// set `context_window` in config.
    ///
    /// Deliberately not worked around here. Reaching the number means leaving
    /// the OpenAI shape entirely — `POST /api/show`, reading
    /// `model_info["<arch>.context_length"]` — and even that answers the wrong
    /// question: it reports what the MODEL supports, while what a request
    /// actually gets is Ollama's own `num_ctx`, which defaults far below the
    /// model's maximum unless the user raises it. A probe that confidently
    /// returned the model's ceiling would overstate the real window, which is
    /// the direction that overflows rather than compacts (the same trap as
    /// llama.cpp's `n_ctx_train` — see [`context_field`]). An explicitly
    /// configured value is both more honest and more correct.
    pub async fn context_window(&self) -> Option<u32> {
        if let Some(n) = self.context_from_models().await {
            return Some(n);
        }
        self.context_from_props().await
    }

    /// Look for a context-length field on this client's model in `/v1/models`.
    ///
    /// The no-match fallback applies **only when the server lists exactly one
    /// model** — the local-server case it was written for (llama.cpp / vLLM
    /// serving a single model under a name the user's config may not spell the
    /// same way). On a multi-model list it is actively harmful: OpenRouter's
    /// `/v1/models` returns hundreds of entries whose first is an unrelated
    /// 1M-context model, so any id typo, alias, or variant suffix would silently
    /// adopt a 1M window — and because this probe outranks the models.dev
    /// catalog, the agent would then never compact and overflow instead. Return
    /// `None` there and let the catalog answer.
    async fn context_from_models(&self) -> Option<u32> {
        let v = self.get_json(&self.url("models")).await?;
        let data = v.get("data")?.as_array()?;
        let entry = match data
            .iter()
            .find(|e| e.get("id").and_then(|i| i.as_str()) == Some(self.model.as_str()))
        {
            Some(e) => e,
            None if data.len() == 1 => data.first()?,
            None => return None,
        };
        context_field(entry)
    }

    /// llama.cpp exposes the loaded context via `GET /props` (served at the root,
    /// not under `/v1`), either top-level or under `default_generation_settings`.
    ///
    /// `GET /props` is available by default — the `--props` flag only unlocks the
    /// POST form — so this works against a stock `llama-server`.
    ///
    /// The number it reports is the **per-slot** context: a server started
    /// `--parallel 4 -c 32768` gives each concurrent request 8192, and 8192 is
    /// what lands here. That is the right figure for hrdr (one request occupies
    /// one slot), and it is why a user who raises `--parallel` sees the context
    /// gauge shrink by the same factor.
    async fn context_from_props(&self) -> Option<u32> {
        let root = self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url);
        let v = self.get_json(&format!("{root}/props")).await?;
        context_field(&v).or_else(|| v.get("default_generation_settings").and_then(context_field))
    }

    /// GET `url` with the backend's auth and decode JSON; `None` on any error
    /// (unreachable endpoint, non-2xx, unparseable body, or one over the
    /// structured cap) — detection is best-effort and never fails the caller.
    /// The body is bounded by the same [`MAX_STRUCTURED_JSON_BYTES`] cap the
    /// models list uses, so a hostile endpoint cannot make the probe buffer an
    /// unbounded body.
    async fn get_json(&self, url: &str) -> Option<serde_json::Value> {
        let resp = self.auth(self.http.get(url)).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        crate::capped_read::read_capped_json(resp, MAX_STRUCTURED_JSON_BYTES)
            .await
            .ok()
    }
}

/// Rewrite `content` into a content-parts array for every message carrying
/// attachments, and leave every other message untouched.
///
/// A post-serialization graft, for the same reason the DeepSeek
/// `reasoning_content` replay above is one: `ChatMessage.attachments` is
/// `skip_serializing`, so the derived body never mentions it, and each dialect
/// renders it itself. Keyed by index off the ORIGINAL messages — which still
/// hold the attachments — exactly as that graft is.
///
/// Runs **after** [`crate::types::apply_cache_breakpoints`], and handles the
/// array `content` that leaves behind by prepending to it rather than replacing
/// it: the breakpoint has already been placed on the text part, and rebuilding
/// the array would silently drop it. Attachments go first, matching the other
/// two dialects.
fn graft_attachments(json: &mut serde_json::Value, originals: &[ChatMessage]) {
    let Some(messages) = json
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for (msg, original) in messages.iter_mut().zip(originals) {
        if original.attachments.is_empty() {
            continue;
        }
        let mut parts: Vec<serde_json::Value> = original
            .attachments
            .iter()
            .map(crate::media::Attachment::openai_part)
            .collect();
        match msg.get_mut("content") {
            // Already a parts array (a cache breakpoint landed here): keep it.
            Some(serde_json::Value::Array(existing)) => parts.append(existing),
            // The ordinary case: a plain string becomes a `text` part.
            Some(serde_json::Value::String(text)) => parts.push(serde_json::json!({
                "type": "text",
                "text": std::mem::take(text),
            })),
            // Absent or null — an attachment-only message. The parts array is
            // the whole content.
            _ => {}
        }
        msg["content"] = serde_json::Value::Array(parts);
    }
}

// --- /v1/models response types (local to this module) ---

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

/// Pull a context-window value from a JSON object, trying the field names the
/// various OpenAI-compatible servers use. Accepts a number or a numeric string;
/// ignores non-positive values.
///
/// Note what is *not* here, in both directions:
///
/// * Anthropic's `/v1/models` publishes both `max_input_tokens` (the window,
///   listed below) and `max_tokens` (the largest value the `max_tokens` request
///   param may take). Reading the latter as a window would understate it by an
///   order of magnitude, so only the former is a key.
/// * llama.cpp's `/v1/models` publishes `meta.n_ctx_train` — the context the
///   model was **trained** at, not the one the server was started with. It is
///   deliberately not read (nor is `meta` descended into): a server run with
///   `-c 8192` on a 131072-train model would otherwise advertise 131072, and the
///   agent would fill a window four times larger than the one that exists. The
///   loaded figure comes from `/props` instead — see
///   [`Client::context_from_props`]. Do not "fix" this omission.
///
/// The result is clamped at [`MAX_ADVERTISED_CONTEXT`]: a hostile or
/// misconfigured local server could otherwise advertise a window of up to
/// `u32::MAX` and inflate the compaction threshold.
fn context_field(v: &serde_json::Value) -> Option<u32> {
    const KEYS: &[&str] = &[
        "max_model_len",      // vLLM
        "max_context_length", // LM Studio et al.
        "context_length",     // Ollama-style model_info; OpenRouter
        "max_input_tokens",   // Anthropic's own /v1/models
        "context_window",     // generic
        "n_ctx",              // llama.cpp
        "context_size",
        "max_context",
    ];
    let find = |obj: &serde_json::Value| {
        KEYS.iter()
            .find_map(|k| obj.get(k).and_then(json_u32).filter(|n| *n > 0))
    };
    // OpenRouter nests a second copy of the window under `top_provider`
    // (`top_provider.context_length`), which is the one that survives when the
    // top-level field is absent for a given entry.
    find(v)
        .or_else(|| v.get("top_provider").and_then(find))
        .map(|n| n.min(MAX_ADVERTISED_CONTEXT))
}

/// Sanity ceiling on a server-advertised context window. No real model
/// approaches this (the largest shipped windows are ~2M tokens), so a larger
/// claim is a misconfiguration or a hostile local server — clamping it keeps
/// the compaction threshold sane without rejecting the server.
const MAX_ADVERTISED_CONTEXT: u32 = 4_000_000;

/// Read a `u32` from a JSON number or numeric string.
fn json_u32(v: &serde_json::Value) -> Option<u32> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_openai_chunks(payloads: &[&str]) {
    let mut acc = crate::types::Accumulator::new();
    for payload in payloads {
        if let Ok(chunk) = serde_json::from_str::<ChatChunk>(payload) {
            let _ = acc.absorb(&chunk);
        }
        let _ = truncate_error_text(payload);
        let _ = crate::retry::is_usage_limit_text(payload);
    }
    let msg = acc.into_message();
    if let Some(calls) = &msg.tool_calls {
        assert!(calls.len() <= 1024);
        for call in calls {
            let _ = call.function.parsed_input();
        }
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_openai_meta_and_headers(raw: &str) {
    let _ = serde_json::from_str::<ModelsResponse>(raw);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(ctx) = context_field(&val)
    {
        assert!((1..=MAX_ADVERTISED_CONTEXT).contains(&ctx));
    }
    if let Some(d) = parse_imf_fixdate(raw) {
        assert!(d <= crate::MAX_BACKOFF);
    }
    // The same header bytes can be a rate-limit reset instead: a bare delta or
    // an RFC 3339 timestamp, and neither may panic on a hostile offset.
    let _ = crate::ratelimit::reset_in_seconds(raw, 0);
    let _ = crate::ratelimit::rfc3339_unix(raw);
}

/// Minimal in-process HTTP server used to exercise the SSE decoding and error
/// paths in the `chat_stream` implementations (mirrors the mock server in
/// hrdr-agent's test module, trimmed to a single canned response).
///
/// Lives outside `mod tests` because [`crate::anthropic`] and [`crate::codex`]
/// drive their own streams through it too — the path is ignored, so the same
/// server answers `/v1/chat/completions`, `/v1/messages` and `/v1/responses`.
/// The response carries no `Content-Length` and closes the connection, so the
/// client reads to EOF: a body that stops short of its terminator is exactly a
/// truncated stream.
///
/// `status_line` is the raw HTTP status line (`"HTTP/1.1 200 OK"`, or a non-2xx
/// like `"HTTP/1.1 401 Unauthorized"`), so the same server can serve a healthy
/// SSE stream or the error body a provider sends for a rejected request. The
/// `Content-Type` stays `text/event-stream` either way — the native code paths
/// read the body as text regardless of status.
///
/// Public (`#[doc(hidden)]`) for the `tests/wire_log_native_backends.rs`
/// integration binary, which drives the native backends through a `127.0.0.1`
/// mock to assert the wire log's `sse` and `error_response` records.
#[doc(hidden)]
pub async fn serve_response(status_line: &'static str, body: impl Into<String>) -> String {
    serve_response_with_headers(status_line, "", body).await
}

/// [`serve_response`] with `extra_headers` inserted verbatim after the status
/// line — each one `Name: value\r\n`-terminated, or `""` for none. Needed to
/// serve a `Retry-After` alongside a 200 SSE body, which is how a rate limit
/// delivered mid-stream carries its delay.
pub(crate) async fn serve_response_with_headers(
    status_line: &'static str,
    extra_headers: &'static str,
    body: impl Into<String>,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let body = body.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        // Read (and discard) the request headers + body; we don't care
        // about the request shape for this test.
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let headers_end = loop {
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                }
            }
        };
        let hdrs = String::from_utf8_lossy(&buf[..headers_end]);
        let content_len: usize = hdrs
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        let body_so_far = buf.len().saturating_sub(headers_end);
        let remaining = content_len.saturating_sub(body_so_far);
        if remaining > 0 {
            let mut body_buf = vec![0u8; remaining];
            let _ = stream.read_exact(&mut body_buf).await;
        }
        let resp = format!(
            "{status_line}\r\n\
             {extra_headers}\
             Content-Type: text/event-stream\r\n\
             Connection: close\r\n\
             \r\n\
             {body}"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

/// Serve one canned `200 OK` SSE body like [`serve_response`], for the
/// library's own unit tests.
#[cfg(test)]
pub(crate) async fn serve_once(body: impl Into<String>) -> String {
    serve_response("HTTP/1.1 200 OK", body).await
}

#[cfg(test)]
mod tests;
