//! Where the TUI's `tracing` diagnostics go.
//!
//! The interactive frontend owns the alternate screen, so a formatted warning
//! written to stderr lands on top of the transcript. [`init`] installs two
//! layers instead:
//!
//! * the formatted `fmt` layer, filtered by `RUST_LOG` (default
//!   `warn,notify=error`), writes to a rotated state-directory file in the TUI
//!   and stays on stderr for the headless commands — the existing behaviour;
//! * [`ErrorRingLayer`] copies every `WARN`/`ERROR` event into the process-wide
//!   [`hrdr_app::error_log`] ring, whatever `RUST_LOG` says and even when the
//!   target is one the file filter drops (`notify`), so `/errors` can show it
//!   without it ever reaching the terminal.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hrdr_app::error_log::{ErrorLog, Level};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

/// The subscriber filter: `RUST_LOG` when set, else the default that keeps the
/// `notify` inotify warning out of the file and the headless stderr.
fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,notify=error"))
}

/// Install the process's subscriber: file + ring for the TUI, stderr + ring for
/// a headless run.
///
/// `try_init`'s result is discarded on purpose: this runs once, before anything
/// else, and it fails only when one of the two global slots is already taken —
/// another `tracing` subscriber is installed, or a `log` logger is, which the
/// `LogTracer` it then installs cannot replace: the subscriber is in place and
/// every `log` record is lost. Neither leaves a reporter that would not itself
/// need one.
// test gap: no test drives `init`. It installs a process-wide subscriber, which
// a test binary can install only once for its whole run, so `init`'s ring-only
// `None` branch is covered by inspection rather than by a test. Both of
// `open_log`'s arms are tested directly; its success arm runs in a child process
// because a run records one log outcome, and this binary's other logging tests
// assert the failure one.
pub(crate) fn init(tui: bool) {
    let ring = hrdr_app::error_log::global().clone();
    let filter = env_filter();
    if tui {
        let location = hrdr_app::error_log::default_log_location();
        match open_log(&ring, &location) {
            Some(file) => {
                let fmt = tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file)
                    .with_filter(filter);
                let _ = tracing_subscriber::registry()
                    .with(fmt)
                    .with(ErrorRingLayer::new(ring))
                    .try_init();
            }
            None => {
                // The ring still works, and `open_log` put the reason in it; the
                // alt screen is never painted over.
                let _ = tracing_subscriber::registry()
                    .with(ErrorRingLayer::new(ring))
                    .try_init();
            }
        }
    } else {
        let fmt = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter);
        let _ = tracing_subscriber::registry()
            .with(fmt)
            .with(ErrorRingLayer::new(ring))
            .try_init();
    }
}

/// Open the TUI log file, reporting a failure through the ring: the file is the
/// only thing that would otherwise have carried the message.
///
/// The outcome is also what `/errors` names ([`hrdr_app::error_log::opened_log`]):
/// this is the one place that knows whether this run has a log file at all.
///
/// A `Temp` fallback is announced here, after the open succeeds: the ring is what
/// a reader sees, and a notice pushed before the open would claim this run is
/// writing to the temp file right above its own "could not open".
fn open_log(ring: &ErrorLog, location: &hrdr_app::error_log::LogLocation) -> Option<LogFile> {
    let path = location.path();
    match LogFile::open(path) {
        Ok(file) => {
            // Only the open that set the slot is this run's file. A second open
            // whose outcome is ignored (the first answer stands) must not
            // announce itself as the fallback this run is writing to.
            let recorded = hrdr_app::error_log::record_opened_log(Some(location.clone()));
            if recorded && let hrdr_app::error_log::LogLocation::Temp(path) = location {
                // The state root failed to resolve; say where the log went, because
                // nothing else would.
                ring.push(
                    Level::Warn,
                    "hrdr::logging",
                    format!(
                        "state directory unavailable; writing the log to {}",
                        path.display()
                    ),
                );
            }
            Some(file)
        }
        Err(error) => {
            hrdr_app::error_log::record_opened_log(None);
            ring.push(
                Level::Error,
                "hrdr::logging",
                format!("could not open {}: {error}", path.display()),
            );
            None
        }
    }
}

/// Copies `WARN`/`ERROR` events into the in-memory ring. It leaves `enabled`
/// alone on purpose: it sits outermost in the layer stack, and a veto there
/// would switch off the layers inside it too — a filter of `info` or `debug`
/// would write nothing anywhere. `on_event` drops the levels below `WARN`.
pub(crate) struct ErrorRingLayer {
    log: Arc<ErrorLog>,
}

impl ErrorRingLayer {
    fn new(log: Arc<ErrorLog>) -> Self {
        Self { log }
    }
}

impl<S: Subscriber> Layer<S> for ErrorRingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let level = match *event.metadata().level() {
            tracing::Level::WARN => Level::Warn,
            tracing::Level::ERROR => Level::Error,
            _ => return,
        };
        let mut fields = MessageField::default();
        event.record(&mut fields);
        self.log.push(
            level,
            event.metadata().target(),
            fields.message.unwrap_or_default(),
        );
    }
}

/// Pulls the `message` field out of an event; other structured fields are not
/// part of a panel row.
#[derive(Default)]
struct MessageField {
    message: Option<String>,
}

impl Visit for MessageField {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

/// The TUI's file sink. Opening it rotates the previous run's log aside; every
/// later write appends through the shared handle.
#[derive(Clone)]
pub(crate) struct LogFile {
    file: Arc<Mutex<std::fs::File>>,
}

impl LogFile {
    /// Create `path`, moving an existing file to `<name>.1` first. The directory
    /// is created on demand.
    ///
    /// Rotation failures are errors, never best-effort: the file is opened with
    /// `truncate`, so carrying on after a failed rename would destroy the log
    /// rotation exists to keep.
    fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                // Owner-only, whatever the caller's umask. Windows has no mode
                // here: the directory inherits its parent's ACL.
                builder.mode(0o700);
            }
            builder.create(parent)?;
        }
        let previous = previous_path(path);
        if previous.exists() {
            std::fs::remove_file(&previous)?;
        }
        if path.exists() {
            std::fs::rename(path, &previous)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A log can carry provider and file paths; keep it owner-only, so the
            // mode does not depend on the caller's umask. Windows has no mode
            // here: the file inherits the directory's ACL.
            options.mode(0o600);
        }
        let file = options.open(path)?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }
}

/// `<name>.1` beside the current log — the one previous run kept.
fn previous_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

/// The locked file handle a formatted record is written through.
pub(crate) struct LogWriter<'a>(MutexGuard<'a, std::fs::File>);

impl Write for LogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = LogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter(self.file.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_app::error_log::LogLocation;

    /// A cloneable in-memory sink standing in for the screen: whatever the
    /// filtered `fmt` layer writes lands here instead of the terminal.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned()
        }
    }

    fn subscriber<W>(
        ring: Arc<ErrorLog>,
        writer: W,
        filter: &str,
    ) -> impl Subscriber + Send + Sync + 'static
    where
        W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
    {
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(writer)
                    .with_filter(EnvFilter::new(filter)),
            )
            .with(ErrorRingLayer::new(ring))
    }

    #[test]
    fn a_warn_and_an_error_reach_the_ring_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        let file = LogFile::open(&path).unwrap();
        let ring = Arc::new(ErrorLog::new(8));

        tracing::subscriber::with_default(
            subscriber(ring.clone(), file, "warn,notify=error"),
            || {
                tracing::warn!(target: "hrdr::test", "WARN-MARKER");
                tracing::error!(target: "hrdr::test", "ERROR-MARKER");
                tracing::info!(target: "hrdr::test", "INFO-MARKER");
                tracing::debug!(target: "hrdr::test", "DEBUG-MARKER");
            },
        );

        let records = ring.snapshot();
        assert_eq!(
            records.len(),
            2,
            "only warn/error enter the ring: {records:?}"
        );
        assert_eq!(records[0].level, Level::Warn);
        assert!(records[0].message.contains("WARN-MARKER"));
        assert_eq!(records[1].level, Level::Error);
        assert!(records[1].message.contains("ERROR-MARKER"));

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("WARN-MARKER"), "{written}");
        assert!(written.contains("ERROR-MARKER"), "{written}");
        assert!(!written.contains("INFO-MARKER"), "{written}");
        assert!(!written.contains("DEBUG-MARKER"), "{written}");
    }

    /// The ring layer is outermost, so it must not veto a level the file filter
    /// let through: `RUST_LOG=info` writes `INFO` to the sink and keeps it out
    /// of the ring, which only ever holds `WARN`/`ERROR`.
    #[test]
    fn info_reaches_the_filtered_sink_but_not_the_ring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        let file = LogFile::open(&path).unwrap();
        let ring = Arc::new(ErrorLog::new(8));

        tracing::subscriber::with_default(
            subscriber(ring.clone(), file, "info,notify=error"),
            || {
                tracing::info!(target: "hrdr::test", "INFO-VISIBLE");
                tracing::debug!(target: "hrdr::test", "DEBUG-HIDDEN");
            },
        );

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("INFO-VISIBLE"),
            "a filter of `info` reaches the file sink: {written}"
        );
        assert!(!written.contains("DEBUG-HIDDEN"), "{written}");
        assert!(
            ring.is_empty(),
            "info/debug never enter the ring: {:?}",
            ring.snapshot()
        );
    }

    /// The warning this phase exists for: `notify`'s target is suppressed on
    /// screen (and in the file) by the default filter, but the ring keeps it, so
    /// `/errors` can show it without painting over the alt screen.
    #[test]
    fn a_notify_warning_reaches_the_ring_but_not_the_screen_sink() {
        let capture = Capture::default();
        let sink = capture.clone();
        let ring = Arc::new(ErrorLog::new(8));

        tracing::subscriber::with_default(
            subscriber(
                ring.clone(),
                move || SharedWriter(sink.0.clone()),
                "warn,notify=error",
            ),
            || {
                tracing::warn!(
                    target: "notify::inotify",
                    "INOTIFY-WATCH-GONE"
                );
            },
        );

        let records = ring.snapshot();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].target, "notify::inotify");
        assert!(records[0].message.contains("INOTIFY-WATCH-GONE"));
        assert!(
            capture.text().is_empty(),
            "the screen sink is untouched: {}",
            capture.text()
        );
    }

    #[test]
    fn rotation_keeps_one_previous_file_and_a_readable_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        std::fs::write(&path, "previous run\n").unwrap();
        let file = LogFile::open(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(previous_path(&path)).unwrap(),
            "previous run\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        tracing::subscriber::with_default(
            subscriber(Arc::new(ErrorLog::new(8)), file, "warn,notify=error"),
            || tracing::error!(target: "hrdr::test", "AFTER-ROTATION"),
        );

        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains("AFTER-ROTATION"), "{current}");
        assert_eq!(
            std::fs::read_to_string(previous_path(&path)).unwrap(),
            "previous run\n",
            "the previous run's log is not overwritten"
        );
    }

    /// A rotation that cannot happen must surface, must not truncate what it
    /// failed to move aside, and must not leave this run naming a file it never
    /// opened: the previous run's log is still on disk, and `/errors` must not
    /// send the reader there.
    #[test]
    fn a_failed_rotation_is_reported_and_leaves_the_old_log_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        std::fs::write(&path, "previous run\n").unwrap();
        // A directory where the rotated file belongs makes removing the old
        // `.1` and renaming onto it fail on every platform.
        std::fs::create_dir(previous_path(&path)).unwrap();

        let ring = Arc::new(ErrorLog::new(8));
        assert!(
            open_log(&ring, &LogLocation::State(path.clone())).is_none(),
            "the failed rotation is propagated, not swallowed"
        );

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "previous run\n",
            "the log the rename failed to move is still intact"
        );
        assert!(
            ring.snapshot()
                .iter()
                .any(|record| record.message.contains("could not open")),
            "the failure reaches the ring: {:?}",
            ring.snapshot()
        );
        assert!(
            hrdr_app::error_log::opened_log().is_none(),
            "a run that opened no file records none"
        );
        let text =
            hrdr_app::error_log::records_text(&ring.snapshot(), hrdr_app::error_log::opened_log());
        assert!(
            !text.contains(&format!("log file: {}", path.display())),
            "the panel does not offer the file this run failed to open: {text}"
        );
        assert!(
            text.ends_with("log file: unavailable — the log file could not be opened"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hrdr.log");
        let _file = LogFile::open(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the log is not readable by others: {mode:o}");
    }

    /// The file is the sink; when it cannot open, the open failure is recorded
    /// in the ring and a ring-only subscriber still captures events. A `Temp`
    /// fallback that fails is not announced as the file this run is writing.
    #[test]
    fn an_unopenable_log_file_is_recorded_in_the_ring_and_the_ring_still_captures() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let path = blocked.join("hrdr.log");
        let ring = Arc::new(ErrorLog::new(8));

        assert!(
            open_log(&ring, &LogLocation::Temp(path.clone())).is_none(),
            "the file cannot open"
        );
        let records = ring.snapshot();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].level, Level::Error);
        assert_eq!(records[0].target, "hrdr::logging");
        assert!(records[0].message.contains("could not open"), "{records:?}");
        assert!(
            records[0].message.contains(&path.display().to_string()),
            "{records:?}"
        );
        assert!(
            !records[0].message.contains("writing the log to"),
            "a fallback that never opened is not announced: {records:?}"
        );

        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(ErrorRingLayer::new(ring.clone())),
            || tracing::warn!(target: "hrdr::test", "RING-ONLY-MARKER"),
        );

        let records = ring.snapshot();
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(
            records[1].message.contains("RING-ONLY-MARKER"),
            "{records:?}"
        );
    }

    /// The success arm — the one that makes `/errors` name a file — in a process
    /// of its own. A run records one log outcome (`OPENED_LOG` holds the first
    /// answer), and the tests above assert the failure one, so the success arm
    /// cannot share their process: under `cargo test` every unit test in this
    /// binary runs in one, and whichever arm ran first would decide the other's
    /// result.
    #[test]
    fn a_successful_open_log_is_named_by_the_panel_and_announces_a_temp_fallback() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::open_log_success_child",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("the test binary spawns its own child");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the child test ran: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    #[ignore = "child of a_successful_open_log_is_named_by_the_panel_and_announces_a_temp_fallback"]
    fn open_log_success_child() {
        let dir = tempfile::tempdir().unwrap();
        let ring = Arc::new(ErrorLog::new(8));

        // The open that works is the file `/errors` names, and a `Temp` one is
        // announced as the file this run is writing.
        let path = dir.path().join("hrdr.log");
        let opened = LogLocation::Temp(path.clone());
        let _file = open_log(&ring, &opened).expect("the fallback log opens");
        assert_eq!(
            hrdr_app::error_log::opened_log(),
            Some(&opened),
            "the successful open is what the panel is told"
        );
        let records = ring.snapshot();
        let notice = records
            .iter()
            .find(|record| record.message.contains("writing the log to"))
            .expect("the temp fallback is announced");
        assert_eq!(notice.level, Level::Warn);
        assert_eq!(notice.target, "hrdr::logging");
        assert!(notice.message.contains(&path.display().to_string()));
        assert!(path.exists(), "the notice follows a file this run opened");

        // An open whose outcome was ignored is not the file this run recorded, so
        // it must not be announced as the fallback either — even though it opened.
        let ignored = LogLocation::Temp(dir.path().join("second.log"));
        let _second = open_log(&ring, &ignored).expect("the second file opens");
        assert_eq!(
            ring.snapshot().len(),
            1,
            "the ignored open added no fallback notice: {:?}",
            ring.snapshot()
        );
        assert_eq!(
            hrdr_app::error_log::opened_log(),
            Some(&opened),
            "the first recorded outcome still stands"
        );

        let text = hrdr_app::error_log::records_text(&records, hrdr_app::error_log::opened_log());
        assert!(
            text.contains(&format!("log file: {}", path.display())),
            "the panel names the file this run opened: {text}"
        );
        assert!(text.contains("temporary"), "{text}");

        // A `Temp` path that cannot open adds only its failure: nothing here says
        // this run is writing to a file it never opened.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let unwritable = LogLocation::Temp(blocked.join("hrdr.log"));
        assert!(
            open_log(&ring, &unwritable).is_none(),
            "the fallback file cannot open"
        );
        let messages: Vec<String> = ring.snapshot().into_iter().map(|r| r.message).collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[1].contains("could not open"), "{messages:?}");
        assert!(
            !messages[1].contains("writing the log to"),
            "no notice for a file that never opened: {messages:?}"
        );
        assert_eq!(
            hrdr_app::error_log::opened_log(),
            Some(&opened),
            "a run keeps the outcome it recorded first"
        );
    }

    /// Dependencies record through `log`, not `tracing`; the subscriber installs
    /// a `LogTracer` at init, so their warnings must reach the ring like any
    /// other. This test installs the bridge by hand because a scoped subscriber
    /// does not.
    #[test]
    fn a_log_record_reaches_the_ring_through_the_log_tracer() {
        static INSTALL: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        INSTALL.get_or_init(|| {
            tracing_log::LogTracer::init().expect("no other log logger is installed");
        });

        let ring = Arc::new(ErrorLog::new(8));
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(ErrorRingLayer::new(ring.clone())),
            || log::warn!(target: "dependency", "LOG-WARN-MARKER"),
        );

        let records = ring.snapshot();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].level, Level::Warn);
        assert!(
            records[0].message.contains("LOG-WARN-MARKER"),
            "{records:?}"
        );
    }
}
