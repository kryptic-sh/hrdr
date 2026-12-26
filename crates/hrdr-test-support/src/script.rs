//! Executable script fixtures that a test can start as soon as they are written.

use std::path::Path;

/// Write `body` to `path` as an executable script, ready to be started.
///
/// A test that writes a script with `std::fs::write` and then starts it fails
/// now and then with `ETXTBSY` ("Text file busy"). While the file is open for
/// writing, a sibling test thread may fork; the child inherits the descriptor
/// and holds it until its own exec (close-on-exec does not act before that),
/// and Linux refuses to exec a file that anyone has open for writing. The fork
/// has to come from another thread of the same process: in practice a sibling
/// test under `cargo test`. nextest runs each test in a process of its own, so a
/// green nextest run says nothing about races between separate tests.
///
/// So this process never opens the script for writing: a shell does, and it has
/// exited before this returns. No sibling can inherit a descriptor that was
/// never in this process.
///
/// A fixture that is only looked up, never started, does not need this.
///
/// # Panics
///
/// If `/bin/sh` cannot be started (also when `path` or `body` holds a NUL byte,
/// or `body` is too long for one argument), or if the write or the chmod fails.
pub fn write_script(path: &Path, body: &str) {
    let output = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$2" > "$1" && /bin/chmod 755 "$1""#,
            "write_script",
        ])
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
}
