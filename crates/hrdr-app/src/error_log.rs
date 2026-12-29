//! The process-wide diagnostics ring: the most recent warnings and errors the
//! `tracing` subscriber captured, readable by a frontend without touching the
//! log file.
//!
//! The TUI's subscriber writes formatted records to a state-directory file and
//! hands a copy of every `WARN`/`ERROR` event to [`global`]. `/errors` renders
//! that ring, so a diagnostic that would once have painted over the alternate
//! screen is still findable after it scrolled away.

use std::collections::VecDeque;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
    MutexGuard,
    OnceLock,
    PoisonError,
};

/// How many records the ring keeps. Old enough to hold a session's warnings,
/// small enough that the panel stays a page or two and the copy is cheap.
pub const RING_CAPACITY: usize = 200;

/// Where a message is cut, in bytes. A dependency's error can carry a whole
/// response body, and the ring holds a copy of every record; the backlog's
/// design settled on this cap.
///
/// A record cut here then gains [`TRUNCATION_MARKER`] on top, so the most one
/// stored message holds is `MESSAGE_MAX_BYTES` bytes plus the marker's length.
pub const MESSAGE_MAX_BYTES: usize = 4096;

/// Appended to a message that had to be cut at [`MESSAGE_MAX_BYTES`].
pub const TRUNCATION_MARKER: &str = " … [truncated]";

/// The severities the ring keeps. `INFO` and below never enter it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

/// One captured diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Monotonic across the process; the panel's unseen cursor is one of these.
    pub id: u64,
    /// Local wall-clock time, `HH:MM:SS`.
    pub time: String,
    pub level: Level,
    /// The `tracing` target (`notify::inotify`, a module path, …).
    pub target: String,
    pub message: String,
}

#[derive(Debug, Default)]
struct Inner {
    last_id: u64,
    records: VecDeque<Record>,
}

/// A bounded, thread-safe ring of warnings and errors.
#[derive(Debug)]
pub struct ErrorLog {
    capacity: usize,
    inner: Mutex<Inner>,
}

impl ErrorLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Append a record, dropping the oldest once the ring is full. Returns its
    /// id.
    pub fn push(&self, level: Level, target: impl Into<String>, message: impl Into<String>) -> u64 {
        let mut inner = self.lock();
        let id = inner.last_id + 1;
        inner.last_id = id;
        if inner.records.len() == self.capacity {
            inner.records.pop_front();
        }
        inner.records.push_back(Record {
            id,
            time: jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string(),
            level,
            target: target.into(),
            message: capped(message.into()),
        });
        id
    }

    /// The ring's records, oldest first.
    pub fn snapshot(&self) -> Vec<Record> {
        self.lock().records.iter().cloned().collect()
    }

    /// The id of the newest record, or `0` when nothing has been captured.
    pub fn latest_id(&self) -> u64 {
        self.lock().last_id
    }

    /// Records newer than `seen` (the last id a caller acknowledged), oldest
    /// first.
    pub fn newer_than(&self, seen: u64) -> Vec<Record> {
        self.lock()
            .records
            .iter()
            .filter(|record| record.id > seen)
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.lock().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().records.is_empty()
    }
}

/// The process-wide ring the subscriber writes and every frontend reads.
pub fn global() -> &'static Arc<ErrorLog> {
    static LOG: OnceLock<Arc<ErrorLog>> = OnceLock::new();
    LOG.get_or_init(|| Arc::new(ErrorLog::new(RING_CAPACITY)))
}

/// Where the TUI's log file lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogLocation {
    /// `<XDG_STATE_HOME>/hrdr/hrdr.log` (default `~/.local/state/hrdr/hrdr.log`).
    State(PathBuf),
    /// The state root could not be resolved: a private per-process directory
    /// under the system temp root, so a log there is never shared with another
    /// run.
    ///
    /// The TUI log writer opens the file per record so no handle is held open
    /// across the process lifetime, and its exit guard removes the per-process
    /// temp directory when the process exits cleanly. `/errors` names such a
    /// log as temporary rather than pretending it is not there.
    Temp(PathBuf),
}

impl LogLocation {
    pub fn path(&self) -> &Path {
        match self {
            LogLocation::State(path) | LogLocation::Temp(path) => path,
        }
    }
}

/// Resolve [`LogLocation`] from the state directory, which is `None` when the
/// state root could not be resolved.
fn log_location(state: Option<PathBuf>) -> LogLocation {
    match state {
        Some(dir) => LogLocation::State(dir.join("hrdr.log")),
        None => LogLocation::Temp(
            std::env::temp_dir()
                .join(format!("hrdr-{}", std::process::id()))
                .join("hrdr.log"),
        ),
    }
}

/// The TUI log file's location: the state directory, or a private per-process
/// directory under the system temp root when the state root cannot be resolved.
pub fn default_log_location() -> LogLocation {
    log_location(hjkl_xdg::state_dir("hrdr").ok())
}

/// [`default_log_location`]'s path.
pub fn default_log_path() -> PathBuf {
    default_log_location().path().to_path_buf()
}

/// The log file this run's subscriber opened, recorded once by the code that
/// opened it (`logging::open_log`).
static OPENED_LOG: OnceLock<Option<LogLocation>> = OnceLock::new();

/// Record which log file this run opened, or that it opened none.
///
/// A process opens its log once, so the first call is the answer and a later
/// one is ignored. Returns whether this call is the one that recorded it, so a
/// caller that also announces the file can stay quiet when the outcome it saw
/// was ignored.
pub fn record_opened_log(opened: Option<LogLocation>) -> bool {
    OPENED_LOG.set(opened).is_ok()
}

/// [`record_opened_log`]'s answer: this run's log file, `None` when it opened
/// none.
pub fn opened_log() -> Option<&'static LogLocation> {
    OPENED_LOG.get().and_then(Option::as_ref)
}

/// The `/errors` page body: one line per record, newest last, then where the
/// full log is.
///
/// `opened` is [`opened_log`] — the file this run actually opened, not a path to
/// be looked up. The filesystem cannot answer that question: opening the log
/// renames the previous run's aside before truncating, so a failed rename leaves
/// a `hrdr.log` in place that this run never writes to, and offering it would
/// send the reader to the wrong run's log.
pub fn records_text(records: &[Record], opened: Option<&LogLocation>) -> String {
    let mut out = if records.is_empty() {
        "diagnostics: nothing captured yet".to_string()
    } else {
        // The count alone does not say the ring is bounded: a reader who knows
        // the bound can tell "that is all of them" from "older ones were
        // dropped".
        let mut text = format!(
            "diagnostics ({}; newest last; at most {} kept)",
            records.len(),
            RING_CAPACITY
        );
        for record in records {
            text.push('\n');
            text.push_str(&format!(
                "{} {:<5} {}: {}",
                record.time,
                record.level.as_str(),
                record.target,
                one_line(&record.message),
            ));
        }
        text
    };
    out.push_str("\n\n");
    out.push_str(&log_file_line(opened));
    out
}

/// The panel's last line: where the rest of the diagnostics went.
///
/// A `Temp` log is named, not withheld: it is the file this run is writing to
/// right now, so calling it unavailable would contradict the log the ring was
/// filled from. It is labelled as temporary because it lives under the temp
/// root and is removed when this run exits cleanly.
fn log_file_line(opened: Option<&LogLocation>) -> String {
    match opened {
        Some(LogLocation::State(path)) => format!("log file: {}", path.display()),
        Some(LogLocation::Temp(path)) => format!(
            "log file: {} (temporary — the state directory could not be resolved)",
            path.display()
        ),
        None => "log file: unavailable — the log file could not be opened".to_string(),
    }
}

/// The toast a frontend shows for a batch of records it has not acknowledged.
pub fn unseen_notice(new: &[Record]) -> String {
    let noun = if new.len() == 1 {
        "diagnostic"
    } else {
        "diagnostics"
    };
    format!("{} new {noun} — /errors to view", new.len())
}

/// A captured message is one panel row, whatever the event wrote into it.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cut a message at [`MESSAGE_MAX_BYTES`] on a character boundary and mark it, so the
/// ring never stores a dependency's whole response body.
fn capped(mut message: String) -> String {
    if message.len() <= MESSAGE_MAX_BYTES {
        return message;
    }
    let mut cut = MESSAGE_MAX_BYTES;
    while !message.is_char_boundary(cut) {
        cut -= 1;
    }
    message.truncate(cut);
    message.push_str(TRUNCATION_MARKER);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_warn_and_error_in_order_with_monotonic_ids() {
        let log = ErrorLog::new(8);
        let warn = log.push(Level::Warn, "notify::inotify", "watch vanished");
        let error = log.push(Level::Error, "hrdr::turn", "request failed");

        assert!(error > warn, "ids are monotonic: {warn} then {error}");
        let records = log.snapshot();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].id, warn);
        assert_eq!(records[0].level, Level::Warn);
        assert_eq!(records[0].target, "notify::inotify");
        assert_eq!(records[0].message, "watch vanished");
        assert_eq!(records[1].level, Level::Error);
        assert_eq!(log.latest_id(), error);
        assert!(!log.is_empty());
    }

    #[test]
    fn ring_drops_the_oldest_past_its_capacity() {
        let log = ErrorLog::new(2);
        log.push(Level::Warn, "a", "first");
        log.push(Level::Warn, "a", "second");
        log.push(Level::Warn, "a", "third");

        let messages: Vec<_> = log
            .snapshot()
            .into_iter()
            .map(|record| record.message)
            .collect();
        assert_eq!(messages, ["second", "third"], "the oldest record is gone");
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn newer_than_returns_only_the_unacknowledged_records() {
        let log = ErrorLog::new(8);
        log.push(Level::Warn, "a", "seen");
        let seen = log.latest_id();
        log.push(Level::Error, "b", "fresh one");
        log.push(Level::Warn, "c", "fresh two");

        let fresh = log.newer_than(seen);
        assert_eq!(fresh.len(), 2, "{fresh:?}");
        assert_eq!(fresh[0].target, "b");
        assert_eq!(fresh[1].target, "c");
        assert!(log.newer_than(log.latest_id()).is_empty());
    }

    #[test]
    fn panel_text_carries_time_level_target_and_message_newest_last() {
        let log = ErrorLog::new(8);
        log.push(Level::Warn, "notify::inotify", "old warning");
        log.push(Level::Error, "hrdr::turn", "new error");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        let text = records_text(&log.snapshot(), Some(&LogLocation::State(path.clone())));

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!("diagnostics (2; newest last; at most {RING_CAPACITY} kept)"),
            "the header names the ring's bound: {text}"
        );
        let old = lines
            .iter()
            .position(|line| line.contains("old warning"))
            .expect("the warning is listed");
        let new = lines
            .iter()
            .position(|line| line.contains("new error"))
            .expect("the error is listed");
        assert!(old < new, "newest last: {text}");
        assert!(lines[old].contains("WARN"), "{}", lines[old]);
        assert!(lines[old].contains("notify::inotify"), "{}", lines[old]);
        let time = lines[old].split_once(' ').expect("a time column").0;
        assert_eq!(time.len(), 8, "HH:MM:SS: {time:?}");
        assert_eq!(&time[2..3], ":");
        assert_eq!(&time[5..6], ":");
        assert!(time.replace(':', "").chars().all(|c| c.is_ascii_digit()));
        assert!(text.contains(&path.display().to_string()), "{text}");
    }

    /// The footer names the file this run's subscriber opened, and nothing else:
    /// a run that opened none has nowhere to send the reader.
    #[test]
    fn the_panel_names_only_the_log_file_this_run_opened() {
        let dir = tempfile::tempdir().unwrap();
        let opened = dir.path().join("hrdr.log");
        assert_eq!(
            log_file_line(Some(&LogLocation::State(opened.clone()))),
            format!("log file: {}", opened.display())
        );

        let line = log_file_line(None);
        assert!(
            line.starts_with("log file: unavailable"),
            "a run that opened no file offers none: {line}"
        );
        assert!(line.contains("could not be opened"), "{line}");
    }

    /// A `Temp` fallback log is a file this run IS writing to, so the panel names
    /// it and says what it is: calling it unavailable (while the file sits under
    /// the temp root) tells the reader the opposite of the truth.
    #[test]
    fn a_temp_log_is_named_as_the_file_this_run_is_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr-1").join("hrdr.log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "written by this run\n").unwrap();

        let line = log_file_line(Some(&LogLocation::Temp(path.clone())));

        assert!(line.contains(&path.display().to_string()), "{line}");
        assert!(
            !line.contains("unavailable"),
            "the file this run is writing is not unavailable: {line}"
        );
        assert!(line.contains("temporary"), "{line}");
        assert!(line.contains("state directory"), "{line}");
    }

    /// A failed rotation is the case a `Path::exists` check gets wrong:
    /// `LogFile::open` renames the old file aside before truncating, so a failed
    /// rename leaves the previous run's `hrdr.log` on disk while this run writes
    /// nothing into it. The panel is told the open outcome, not asked about the
    /// filesystem, so it does not advertise that file — even when the stale file
    /// sits exactly where a lookup would find it.
    #[test]
    fn a_log_left_behind_by_a_failed_rotation_is_not_offered() {
        let stale = default_log_path();
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "previous run\n").unwrap();
        assert!(stale.exists(), "the failed rotation leaves the old file");

        let text = records_text(&[], None);
        assert!(
            !text.contains(&stale.display().to_string()),
            "this run opened nothing, so its file is not named: {text}"
        );
        assert!(text.contains("log file: unavailable"), "{text}");
    }

    #[test]
    fn the_log_location_follows_the_state_root_or_a_private_temp_dir() {
        let state = PathBuf::from("/state-root");
        assert_eq!(
            log_location(Some(state.clone())),
            LogLocation::State(state.join("hrdr.log")),
            "the log lives under the state root, not another XDG root"
        );

        let fallback = log_location(None);
        assert!(
            matches!(fallback, LogLocation::Temp(_)),
            "an unresolved state root falls back to the temp root"
        );
        let path = fallback.path();
        assert_eq!(path.file_name().unwrap(), "hrdr.log");
        assert!(path.starts_with(std::env::temp_dir()), "{}", path.display());
        let dir = path.parent().unwrap().file_name().unwrap();
        assert_eq!(
            dir,
            std::ffi::OsStr::new(&format!("hrdr-{}", std::process::id())),
            "the fallback directory is private to this process"
        );

        // The sandbox sets XDG_STATE_HOME before any test runs, so the real
        // resolver can be checked against it: a log under the config or data
        // root fails here.
        let state = std::env::var_os("XDG_STATE_HOME").expect("hrdr-test-support sets it");
        assert!(
            default_log_path().starts_with(PathBuf::from(state)),
            "{}",
            default_log_path().display()
        );
    }

    #[test]
    fn an_overlong_message_is_cut_at_the_cap_with_a_marker() {
        let log = ErrorLog::new(4);

        let at_cap = "a".repeat(MESSAGE_MAX_BYTES);
        log.push(Level::Warn, "dep", at_cap.clone());
        assert_eq!(
            log.snapshot()[0].message,
            at_cap,
            "a message at the cap is untouched"
        );

        // A two-byte character straddling the cap must not be split.
        let long = format!("{}é{}", "a".repeat(MESSAGE_MAX_BYTES - 1), "b".repeat(1024));
        log.push(Level::Error, "dep", long);
        let message = &log.snapshot()[1].message;
        assert!(message.ends_with(TRUNCATION_MARKER), "{message}");
        assert!(message.len() <= MESSAGE_MAX_BYTES + TRUNCATION_MARKER.len());
        assert_eq!(
            &message[..MESSAGE_MAX_BYTES - 1],
            "a".repeat(MESSAGE_MAX_BYTES - 1)
        );
    }

    #[test]
    fn unseen_notice_counts_a_batch_with_singular_and_plural() {
        let one = [Record {
            id: 1,
            time: "00:00:00".into(),
            level: Level::Warn,
            target: "a".into(),
            message: "one".into(),
        }];
        assert!(unseen_notice(&one).contains("1 new diagnostic "));
        let two = [one[0].clone(), one[0].clone()];
        assert!(unseen_notice(&two).contains("2 new diagnostics "));
    }
}
