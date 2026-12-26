//! Executable script fixtures that a test can start as soon as they are written.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Write `body` to `path` as an executable script, ready to be started.
///
/// A script written with [`std::fs::write`] and then started can fail with
/// `ETXTBSY` ("Text file busy"). Here a `/bin/sh` child writes the file, so this
/// process never has it open for writing. `docs/testing.md`, "Test-binary
/// traps", explains the race and which fixtures need this.
///
/// # Panics
///
/// If `/bin/sh` cannot be started (also when `path` or `body` holds a NUL byte,
/// or `body` is too long for one argument), if the write fails, or if setting
/// the mode fails.
pub fn write_script(path: &Path, body: &str) {
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "write_script"])
        .arg(path)
        .arg(body)
        .output()
        .expect("/bin/sh starts");
    assert!(
        output.status.success(),
        "writing the script {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|err| panic!("setting the mode of the script {}: {err}", path.display()));
}
