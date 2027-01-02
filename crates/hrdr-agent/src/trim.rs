//! Handing memory freed by dropped agents back to the system.

use std::sync::atomic::{
    AtomicBool,
    Ordering,
};
use std::time::Duration;

/// How long a trim waits for more drops before it runs.
const TRIM_COALESCE_DELAY: Duration = Duration::from_secs(1);

/// Trim the allocator soon, on a thread of its own: agents dropped close
/// together cause one trim.
pub(crate) fn request() {
    static PENDING: AtomicBool = AtomicBool::new(false);
    if PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("hrdr-trim".to_string())
        .spawn(|| {
            std::thread::sleep(TRIM_COALESCE_DELAY);
            // Cleared first: a drop during the trim asks for another.
            PENDING.store(false, Ordering::Release);
            trim();
        });
    if spawned.is_err() {
        PENDING.store(false, Ordering::Release);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() {
    // SAFETY: `malloc_trim` takes no pointer, is thread-safe, and only returns
    // free memory of glibc's allocator to the system.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Other allocators have no such call.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}
