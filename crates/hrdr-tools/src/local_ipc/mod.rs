//! Same-user local IPC directories and authenticated, bounded byte transport.

use std::{
    fs::File,
    io,
    path::Path,
};

mod registration;
mod storage;
pub use hrdr_transcript::{
    DeliveryShape,
    Harness,
};
pub use registration::{
    MAX_DIRECTORY_ENTRIES,
    MAX_RECORD_BYTES,
    MAX_SESSION_ID_BYTES,
    MAX_SESSION_NAME_BYTES,
    MAX_WORKING_DIRECTORY_BYTES,
    Registration,
    SessionDescriptor,
};

mod transport;
pub use transport::{
    Connection,
    EndpointId,
    Listener,
    MAX_FRAME_BYTES,
};

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

/// Environment variable naming the parent of the discovery directory, overriding
/// the platform default. The parent must already exist.
pub const PARENT_ENV: &str = "HRDR_IPC_DIR";

/// An open, validated per-user discovery directory.
///
/// The retained handle identifies the validated object even if its pathname changes.
/// Registration reads and atomic writes must be anchored to this handle, not
/// reopen an unchecked pathname. Unix socket operations revalidate its identity
/// around pathname calls; callers must keep the trusted parent stable throughout.
#[derive(Debug)]
pub struct UserDirectory {
    _directory: File,
    path: std::path::PathBuf,
}

impl UserDirectory {
    /// Open the platform's private discovery directory, creating it if absent.
    /// Existing insecure directories are rejected without changing their permissions.
    ///
    /// [`PARENT_ENV`] replaces the system parent when it is set and non-empty, so a
    /// test suite (or anyone wanting a private group of sessions) gets its own
    /// discovery scope. Only sessions sharing a parent can see one another.
    pub fn open() -> io::Result<Self> {
        match std::env::var_os(PARENT_ENV).filter(|parent| !parent.is_empty()) {
            Some(parent) => Self::open_in(Path::new(&parent)),
            None => Self::open_in(&platform::system_parent()?),
        }
    }

    /// Open under an existing trusted parent instead of the system location.
    ///
    /// Intended for isolated test roots. The caller must control the parent or trust
    /// its protection against replacement; the final child is independently validated.
    /// Canonicalizing the parent permits the system `/tmp` symlink on macOS.
    pub fn open_in(parent: &Path) -> io::Result<Self> {
        let parent = parent.canonicalize()?;
        Ok(Self {
            _directory: platform::open(&parent)?,
            path: parent.join(platform::name()),
        })
    }
}

fn insecure() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "insecure IPC directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_reopens_private_directory() {
        let root = tempfile::tempdir().unwrap();
        let first = UserDirectory::open_in(root.path()).unwrap();
        let second = UserDirectory::open_in(root.path()).unwrap();
        assert!(first._directory.metadata().unwrap().is_dir());
        assert!(second._directory.metadata().unwrap().is_dir());
    }

    /// `hrdr-test-support` points the override at the suite's sandbox, so this
    /// also proves no test registers in the real per-user directory.
    #[test]
    fn the_parent_override_scopes_discovery() {
        let parent = std::env::var_os(PARENT_ENV).expect("the test sandbox sets the override");
        let directory = UserDirectory::open().unwrap();
        assert_eq!(
            directory.path,
            Path::new(&parent)
                .canonicalize()
                .unwrap()
                .join(platform::name())
        );
    }

    #[test]
    fn rejects_regular_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(platform::name()), b"not a directory").unwrap();
        assert!(UserDirectory::open_in(root.path()).is_err());
    }
}
