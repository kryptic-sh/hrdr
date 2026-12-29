//! The config watcher against a real filesystem: a save burst must collapse into
//! far fewer reloads than the events the OS emits for it.
//!
//! Lives in its own integration binary because it sets `XDG_CONFIG_HOME` for the
//! whole process (`config_file_path()` reads it), which would race the unit
//! tests running in the library's test binary.

// This is its own test binary: it does NOT get the library's `#[cfg(test)]` code, so it
// links the sandbox ctor itself. Without this line the test would run against the
// developer's real `$HOME`. Every `tests/*.rs` in the workspace carries it, and
// `every_test_binary_is_sandboxed` fails the build for one that does not.
extern crate hrdr_test_support;

use std::path::Path;
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
    MutexGuard,
};
use std::time::{
    Duration,
    Instant,
};

/// The tests here share the process-wide `XDG_CONFIG_HOME` that resolves
/// hrdr's own config path, so they take turns: one test's watcher must not be
/// aimed at another test's writes, and no read of the variable may race the
/// `set_var` below. nextest runs each test in its own process, where the lock
/// is uncontended and costs nothing.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Hold [`ENV_LOCK`] for a whole test: every test in this binary that reads or
/// writes `XDG_CONFIG_HOME` takes it. A poisoned lock means an earlier test
/// failed while holding it; its own failure is reported separately, so carry
/// on rather than hiding it behind a second one.
fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Point `XDG_CONFIG_HOME` at the calling test's own directory:
/// `watch_config` creates the config directory it resolves, so a value an
/// earlier test left behind would re-create a directory whose TempDir owner
/// already dropped it — the leak `leak_guard` reports as a directory no test
/// removed.
///
/// # Safety
///
/// Caller holds [`ENV_LOCK`]: every test in this binary that reads or writes
/// the variable takes it, so no read races this write.
unsafe fn set_config_home(dir: &Path) {
    // SAFETY: the caller holds `ENV_LOCK` (see above).
    unsafe { std::env::set_var("XDG_CONFIG_HOME", dir) };
}

/// Generous ceiling for a wait that stops the moment its event arrives: on a
/// loaded machine filesystem-notify delivery and a 2s poll tick can both lag
/// well past a fixed sleep (docs/testing.md on short limits).
const WAIT: Duration = Duration::from_secs(30);

/// How long an edit of a file that must stay silent gets to prove it stays
/// silent — several poll ticks and any notify delivery, short enough to keep
/// the suite quick.
const SILENT: Duration = Duration::from_secs(5);

/// How long with no further call before the calls so far count as over. It has
/// to outlast the poll interval plus [`CONFIG_DEBOUNCE`](hrdr_app::CONFIG_DEBOUNCE):
/// an event and the next poll can both call back for one change.
const QUIET: Duration = Duration::from_secs(5);

/// Poll `cond` every 20ms until it holds or `timeout` elapses. Returns whether
/// it became true. Filesystem-notify delivery is asynchronous and, on macOS
/// (FSEvents) and Windows or a loaded CI runner, can lag well past a fixed
/// sleep — so the tests below wait for the invariant rather than asserting after
/// an arbitrary nap (the historical source of CI-only flakes).
///
/// A test that calls [`hrdr_app::watch_config`] and waits here blocks the
/// thread it runs on, so it runs as `#[tokio::test(flavor = "multi_thread")]`:
/// the poller is a tokio task, which a current-thread runtime never schedules
/// while the test body holds that thread.
fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

/// Wait until no call has arrived for [`QUIET`], so one still on its way is not
/// counted as the answer to the next edit.
fn wait_for_quiet(hits: &AtomicUsize) {
    let mut seen = hits.load(Ordering::SeqCst);
    let mut since = Instant::now();
    let quiet = wait_until(WAIT, || {
        let now = hits.load(Ordering::SeqCst);
        if now != seen {
            seen = now;
            since = Instant::now();
        }
        since.elapsed() >= QUIET
    });
    assert!(
        quiet,
        "the calls never stopped for {QUIET:?} within {WAIT:?} ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );
}

/// Edit a covered file of a fresh watch and see its calls through, before a
/// test measures anything. The call proves the watch or poll is live; the quiet
/// after it gives a late event for the file's creation time to arrive: macOS'
/// FSEvents may deliver one after the watch has started.
fn settle(path: &Path, contents: &str, hits: &AtomicUsize) {
    let before = hits.load(Ordering::SeqCst);
    std::fs::write(path, contents).unwrap();
    assert!(
        wait_until(WAIT, || hits.load(Ordering::SeqCst) > before),
        "an edit of a covered file must call back while settling the watch"
    );
    wait_for_quiet(hits);
}

/// Writing the config file a few times in quick succession — what an editor
/// save looks like from the outside — coalesces into a single reload, or at
/// worst a couple when the OS batches the events across the debounce window.
///
/// Regression: the watcher invoked its callback per raw inotify event, so a
/// single save reloaded the config and printed its "config reloaded" notice
/// several times in a burst.
///
/// The bound is `< raw events` rather than `== 1` because the exact count is not
/// ours to control: [`CONFIG_DEBOUNCE`](hrdr_app::CONFIG_DEBOUNCE) is the real
/// 100ms production window, and macOS' FSEvents delivers in latency-batched
/// clumps that can straddle it. Coalescing is the invariant; the precise
/// coalesced count is the OS'. The exact-once behaviour of the debouncer itself
/// is pinned by `util::debounce_tests`, which drives it off a channel with no
/// filesystem in the loop.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_burst_collapses_into_far_fewer_reloads() {
    let _lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: `ENV_LOCK` is held for this whole test.
    unsafe { set_config_home(tmp.path()) };
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "model = 'a'\n").unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let _guard = hrdr_app::watch_config(
        move || {
            h.fetch_add(1, Ordering::SeqCst);
        },
        &[],
    );
    settle(&path, "model = 'settled'\n", &hits);
    let before = hits.load(Ordering::SeqCst);

    const WRITES: usize = 8;
    for i in 0..WRITES {
        std::fs::write(&path, format!("model = 'b{i}'\n")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    // Wait for the burst to land at least one reload — however long the OS takes
    // to deliver the events — then let the debouncer settle any tail before
    // reading the final count.
    let reloaded = wait_until(Duration::from_secs(10), || {
        hits.load(Ordering::SeqCst) > before
    });
    std::thread::sleep(hrdr_app::CONFIG_DEBOUNCE * 4);

    let n = hits.load(Ordering::SeqCst) - before;
    assert!(
        reloaded && n >= 1,
        "the burst reloaded the config at least once"
    );
    assert!(
        n < WRITES,
        "{WRITES} writes inside the debounce window → {n} reloads (not coalesced)"
    );
}

/// Guards the integration: the filesystem watcher detects a write on the watched
/// path — at least one notify event arrives for a single write. Without this, a
/// broken watcher could make the debounce test above pass vacuously.
#[tokio::test]
async fn a_file_write_is_detected_by_the_watcher() {
    use notify::{
        RecursiveMode,
        Watcher,
    };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    std::fs::write(&path, "a\n").unwrap();

    let raw = Arc::new(AtomicUsize::new(0));
    let r = raw.clone();
    let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            r.fetch_add(1, Ordering::SeqCst);
        }
    })
    .unwrap();
    w.watch(tmp.path(), RecursiveMode::NonRecursive).unwrap();
    // A late event for the creation above must not count as the write's.
    wait_for_quiet(&raw);

    let before = raw.load(Ordering::SeqCst);
    std::fs::write(&path, "b\n").unwrap();

    // Wait for the event to arrive rather than asserting after a fixed nap:
    // on macOS/Windows or a loaded runner they can be delivered late.
    let detected = wait_until(Duration::from_secs(10), || {
        raw.load(Ordering::SeqCst) > before
    });
    let n = raw.load(Ordering::SeqCst) - before;
    assert!(
        detected,
        "writing to a watched file should trigger at least one notify event, got {n} — \
         the debounce test would prove nothing"
    );
}

/// A further file handed to `watch_config` is covered like hrdr's own: an edit
/// of it calls back.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_a_further_file_calls_back() {
    let _lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: `ENV_LOCK` is held for this whole test.
    unsafe { set_config_home(tmp.path()) };
    let path = tmp.path().join("extra.toml");
    std::fs::write(&path, "a\n").unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let _guard = hrdr_app::watch_config(
        move || {
            h.fetch_add(1, Ordering::SeqCst);
        },
        std::slice::from_ref(&path),
    );
    settle(&path, "settled\n", &hits);

    let before = hits.load(Ordering::SeqCst);
    std::fs::write(&path, "b\n").unwrap();
    let called = wait_until(WAIT, || hits.load(Ordering::SeqCst) > before);
    assert!(
        called,
        "an edit of a further file must call back ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );
}

/// A file whose directory did not exist at the start is polled, so an edit of
/// it calls back too once the directory and the file are made. The calls for
/// the file's appearance are over before the edit, so the second wait measures
/// the edit alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_calls_back_after_its_directory_is_made() {
    let _lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: `ENV_LOCK` is held for this whole test.
    unsafe { set_config_home(tmp.path()) };
    let dir = tmp.path().join("late");
    let path = dir.join("late.toml");

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let _guard = hrdr_app::watch_config(
        move || {
            h.fetch_add(1, Ordering::SeqCst);
        },
        std::slice::from_ref(&path),
    );
    std::thread::sleep(Duration::from_millis(200));

    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, "a\n").unwrap();
    let appeared = wait_until(WAIT, || hits.load(Ordering::SeqCst) >= 1);
    assert!(
        appeared,
        "the file appearing in its new directory must call back (polling the file)"
    );
    // A poll between the file's creation and its write sees two changes.
    wait_for_quiet(&hits);

    let before = hits.load(Ordering::SeqCst);
    std::fs::write(&path, "b\n").unwrap();
    let called = wait_until(WAIT, || hits.load(Ordering::SeqCst) > before);
    assert!(
        called,
        "an edit of a polled file must call back ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );
}

/// A file next to a covered one, under another name, is not covered: its edit
/// must stay silent for the whole window (which ends at once if an event does
/// fire). The covered file is edited afterwards so a dead watch and poll fails
/// here instead of the silence passing for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_another_name_in_the_same_directory_stays_silent() {
    let _lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: `ENV_LOCK` is held for this whole test.
    unsafe { set_config_home(tmp.path()) };
    let extra = tmp.path().join("extra.toml");
    let other = tmp.path().join("other.toml");
    std::fs::write(&extra, "a\n").unwrap();
    std::fs::write(&other, "a\n").unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let _guard = hrdr_app::watch_config(
        move || {
            h.fetch_add(1, Ordering::SeqCst);
        },
        std::slice::from_ref(&extra),
    );
    settle(&extra, "settled\n", &hits);

    let before = hits.load(Ordering::SeqCst);
    std::fs::write(&other, "b\n").unwrap();
    let fired = wait_until(SILENT, || hits.load(Ordering::SeqCst) > before);
    assert!(
        !fired,
        "a file with another name in the same directory must not call back \
         ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );

    let before = hits.load(Ordering::SeqCst);
    std::fs::write(&extra, "b\n").unwrap();
    let called = wait_until(WAIT, || hits.load(Ordering::SeqCst) > before);
    assert!(
        called,
        "the covered file beside it still calls back — the watcher was live \
         during the silence above ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );
}

/// A covered file that is a link calls back when the link is swapped to
/// another file with the same length and the same modified time: only the
/// path `canonicalize` resolves differs, so a `(time, length)` stamp alone
/// cannot see the swap.
///
/// The link sits in a directory made after `watch_config`, whose watch cannot
/// be taken, so no event can carry the swap either — the poll and the resolved
/// path in its stamp are all that can call back.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_swapped_to_another_file_with_the_same_stamp_calls_back() {
    let _lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: `ENV_LOCK` is held for this whole test.
    unsafe { set_config_home(tmp.path()) };
    let dir = tmp.path().join("late");
    let path = dir.join("covered.toml");

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let _guard = hrdr_app::watch_config(
        move || {
            h.fetch_add(1, Ordering::SeqCst);
        },
        std::slice::from_ref(&path),
    );
    std::thread::sleep(Duration::from_millis(200));

    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("first.toml");
    let second = dir.join("second.toml");
    std::fs::write(&first, "same bytes\n").unwrap();
    std::fs::write(&second, "same bytes\n").unwrap();
    // Same length, same modified time: only the resolved path separates them.
    let stamp = std::fs::metadata(&first).unwrap().modified().unwrap();
    let file = std::fs::File::options().write(true).open(&second).unwrap();
    file.set_modified(stamp).unwrap();
    if !hrdr_test_support::symlink_or_skip(&first, &path) {
        return;
    }
    let appeared = wait_until(WAIT, || hits.load(Ordering::SeqCst) >= 1);
    assert!(appeared, "the link appearing must call back (polling it)");

    let before = hits.load(Ordering::SeqCst);
    // Swap by renaming a fresh link over the old one, so the covered path is
    // never missing; renaming over a link is not reliable on Windows, where the
    // link is removed and recreated instead.
    #[cfg(windows)]
    {
        std::fs::remove_file(&path).unwrap();
        if !hrdr_test_support::symlink_or_skip(&second, &path) {
            return;
        }
    }
    #[cfg(not(windows))]
    {
        let swap = dir.join("swap.toml");
        if !hrdr_test_support::symlink_or_skip(&second, &swap) {
            return;
        }
        std::fs::rename(&swap, &path).unwrap();
    }
    let called = wait_until(WAIT, || hits.load(Ordering::SeqCst) > before);
    assert!(
        called,
        "a link swapped to another file with the same stamp must call back \
         ({} calls so far)",
        hits.load(Ordering::SeqCst)
    );
}
