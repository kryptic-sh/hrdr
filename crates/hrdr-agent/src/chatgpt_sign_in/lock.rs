//! The lock every change to the credential file is made under.
//!
//! An operating system lock, not [`StoreLock`](crate::store_lock::StoreLock):
//! it is held across a token request, and it goes away with its process, so
//! there is no staleness to judge.

use std::fmt;
use std::fs::{
    File,
    TryLockError,
};
use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use anyhow::{
    Context,
    Result,
};

const LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Another holder kept the lock for the whole wait.
#[derive(Debug)]
pub(super) struct LockTimeout {
    path: PathBuf,
    waited: Duration,
}

impl fmt::Display for LockTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "another hrdr process has held {} for over {}s",
            self.path.display(),
            self.waited.as_secs()
        )
    }
}

impl std::error::Error for LockTimeout {}

/// Take the lock for `store`, waiting up to `timeout` without blocking the
/// runtime. Dropping the file releases it. The lock file stays: removing it
/// would let two holders lock two different files.
pub(super) async fn acquire(store: &Path, timeout: Duration) -> Result<File> {
    let parent = store.parent().context("the store path has no directory")?;
    crate::auth::create_dir_owner_only(parent).context("creating the credential directory")?;
    let path = hrdr_llm::sibling_with_suffix(store, ".flock");
    let file = hrdr_llm::owner_only_options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let started = tokio::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if started.elapsed() < timeout => {
                tokio::time::sleep(LOCK_RETRY_DELAY).await;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(anyhow::Error::new(LockTimeout {
                    path,
                    waited: timeout,
                }));
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}
