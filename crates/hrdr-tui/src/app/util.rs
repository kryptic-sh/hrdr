//! Free helper functions with no `App` receiver.

/// Split a `$VISUAL`/`$EDITOR` value into words, by this platform's convention
/// for a backslash: an escape on unix, a path separator on Windows — where
/// `EDITOR=C:\tools\vim.exe` is the value people actually set. See
/// [`split_words`].
pub(crate) fn split_shell_words(input: &str) -> Vec<String> {
    split_words(input, !cfg!(windows))
}

/// Split a command string into words using POSIX-ish shell rules.
///
/// Handles the quoting seen in `$EDITOR`/`$VISUAL` values without shelling
/// out to a real shell (which would add injection/quoting hazards):
/// - whitespace separates words;
/// - double quotes group text; a backslash inside them escapes `"` (and, with
///   `backslash_escapes`, `\`);
/// - single quotes group text literally (no escapes recognized inside);
/// - with `backslash_escapes`, a backslash outside quotes escapes the next
///   character verbatim; without it, a backslash is an ordinary character.
///
/// Unterminated quote handling: if the string ends while still inside a
/// quote (or right after a trailing backslash), the accumulated text is
/// emitted as-is rather than erroring. `$EDITOR` is trusted local config,
/// so best-effort recovery beats failing to launch the editor.
///
/// `cmd`-style `%VAR%` expansion and caret (`^`) quoting are out of scope.
fn split_words(input: &str, backslash_escapes: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut has_word = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if has_word {
                    words.push(std::mem::take(&mut cur));
                    has_word = false;
                }
            }
            '\'' => {
                has_word = true;
                // Single quotes: everything is literal until the next quote.
                for sc in chars.by_ref() {
                    if sc == '\'' {
                        break;
                    }
                    cur.push(sc);
                }
            }
            '"' => {
                has_word = true;
                while let Some(dc) = chars.next() {
                    match dc {
                        '"' => break,
                        '\\' => match chars.peek() {
                            Some('"') => cur.push(chars.next().unwrap()),
                            Some('\\') if backslash_escapes => cur.push(chars.next().unwrap()),
                            _ => cur.push('\\'),
                        },
                        _ => cur.push(dc),
                    }
                }
            }
            '\\' if backslash_escapes => {
                has_word = true;
                // Outside quotes a backslash escapes the next char verbatim;
                // a trailing backslash is emitted literally.
                match chars.next() {
                    Some(next) => cur.push(next),
                    None => cur.push('\\'),
                }
            }
            _ => {
                has_word = true;
                cur.push(c);
            }
        }
    }

    if has_word {
        words.push(cur);
    }
    words
}

/// The editor used when neither `$VISUAL` nor `$EDITOR` names one: the one every
/// install of the platform has.
const DEFAULT_EDITOR: &str = if cfg!(windows) { "notepad.exe" } else { "vi" };

/// Run `$VISUAL`/`$EDITOR` (falling back to [`DEFAULT_EDITOR`]) on `path`,
/// inheriting stdio. The command string may carry quoted args and paths with
/// spaces (e.g. `code --profile "Work Profile" -w`); it is parsed with
/// [`split_shell_words`], and the program is resolved through
/// [`hrdr_tools::find_program`] — a bare name through the absolute entries of
/// `PATH` (VS Code's `code` is `code.cmd` on Windows), a path made absolute
/// first.
///
/// `jailed` starts the editor in the edited file's own directory instead of
/// hrdr's working directory: the Ctrl+G draft starts in the temporary
/// directory, and a file inside the open folder starts in its own directory.
pub(crate) fn run_editor(
    path: &std::path::Path,
    jailed: bool,
) -> std::io::Result<std::process::ExitStatus> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| DEFAULT_EDITOR.to_string());
    run_editor_with(path, &editor, jailed)
}

/// [`run_editor`] with the editor value passed in, so the start directory is
/// testable without touching process-global environment.
fn run_editor_with(
    path: &std::path::Path,
    editor: &str,
    jailed: bool,
) -> std::io::Result<std::process::ExitStatus> {
    // The working directory changes below in jail, so a relative path would
    // open (or create) the wrong file there. Make it absolute against hrdr's
    // working directory first.
    let path = std::path::absolute(path)?;
    let mut parts = split_shell_words(editor);
    // Empty/whitespace-only value parses to no words; fall back to the default.
    let program_name = if parts.is_empty() {
        DEFAULT_EDITOR.to_string()
    } else {
        parts.remove(0)
    };
    // A relative program path with a separator resolves against the child's
    // working directory (or, on Windows, hrdr's own), so make it absolute
    // against hrdr's working directory before the start directory changes
    // below. A bare name and an absolute path need no working directory, which
    // may have been deleted on Unix.
    let program = std::path::Path::new(&program_name);
    let program_path = if program.components().count() > 1 && !program.is_absolute() {
        hrdr_tools::program_path(&program_name, &std::env::current_dir()?)
    } else {
        program.to_path_buf()
    };
    let program = hrdr_tools::program_from_path(&program_path, None).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("launching `{program_name}`: not found on PATH"),
        )
    })?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(parts).arg(&path);
    if let Some(dir) = editor_start_dir(&path, jailed) {
        cmd.current_dir(dir);
    }
    cmd.status()
        .map_err(|e| std::io::Error::new(e.kind(), format!("launching `{program_name}`: {e}")))
}

/// Where the editor starts: `None` outside jail (inherits hrdr's working
/// directory), or in jail the file's own directory — the temporary draft's
/// directory for Ctrl+G — so the editor does not start from hrdr's working
/// directory. A file that lives inside the open folder still starts in that
/// directory, because it is the file's own.
fn editor_start_dir(path: &std::path::Path, jailed: bool) -> Option<std::path::PathBuf> {
    if !jailed {
        return None;
    }
    Some(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir),
    )
}

/// The draft an editor saved, as the input box should hold it: CRLF line endings
/// (Notepad's, or any editor configured for them) folded to `\n`, and the one
/// trailing newline editors append dropped so the draft doesn't submit blank.
pub(crate) fn draft_from_editor(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    match text.strip_suffix('\n') {
        Some(trimmed) => trimmed.to_string(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::run_editor_with;
    use super::{draft_from_editor, editor_start_dir, split_words};

    /// The editor starts in the draft file's directory in jail; outside jail it
    /// inherits hrdr's working directory (`None`).
    #[test]
    fn the_editor_start_directory_changes_only_in_jail() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("hrdr-input-test.md");
        assert_eq!(
            editor_start_dir(&draft, false),
            None,
            "outside jail the editor keeps hrdr's working directory"
        );
        assert_eq!(
            editor_start_dir(&draft, true),
            Some(dir.path().to_path_buf()),
            "in jail the editor starts in the temporary file's directory"
        );
    }

    /// The running editor receives that start directory through the real
    /// spawn, and inherits the test process cwd outside jail.
    #[cfg(unix)]
    #[test]
    fn the_editor_process_starts_in_the_draft_directory_in_jail() {
        use std::os::unix::fs::PermissionsExt;
        let draft_dir = tempfile::tempdir().unwrap();
        let draft = draft_dir.path().join("draft.md");
        std::fs::write(&draft, "").unwrap();
        let script_dir = tempfile::tempdir().unwrap();
        let marker = script_dir.path().join("pwd.txt");
        let script = script_dir.path().join("editor.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\npwd -P > '{}'\n", marker.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let editor = script.display().to_string();

        run_editor_with(&draft, &editor, true).expect("the jailed editor runs");
        let jailed_pwd = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            std::fs::canonicalize(jailed_pwd.trim()).unwrap(),
            std::fs::canonicalize(draft_dir.path()).unwrap(),
            "the jailed editor starts in the draft file's directory"
        );

        run_editor_with(&draft, &editor, false).expect("the editor runs outside jail");
        let open_pwd = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            std::fs::canonicalize(open_pwd.trim()).unwrap(),
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            "outside jail the editor inherits hrdr's working directory"
        );
    }

    /// A relative file path is made absolute before the jailed start directory
    /// changes, so the editor receives the path relative to hrdr's working
    /// directory resolved to the real file, not re-resolved under the draft
    /// directory.
    #[cfg(unix)]
    #[test]
    fn a_relative_file_path_is_made_absolute_before_the_jailed_start_directory() {
        use std::os::unix::fs::PermissionsExt;
        let draft_dir = tempfile::tempdir().unwrap();
        let draft = draft_dir.path().join("draft.md");
        std::fs::write(&draft, "").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let Some(relative_dir) = hrdr_test_support::relative_path(&cwd, draft_dir.path()) else {
            eprintln!(
                "skipping: the temp directory is on a different drive than the working directory"
            );
            return;
        };
        let relative = relative_dir.join("draft.md");
        let script_dir = tempfile::tempdir().unwrap();
        let arg_marker = script_dir.path().join("arg.txt");
        let pwd_marker = script_dir.path().join("pwd.txt");
        let script = script_dir.path().join("editor.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\npwd -P > '{}'\nprintf '%s' \"$1\" > '{}'\n",
                pwd_marker.display(),
                arg_marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        run_editor_with(&relative, &script.display().to_string(), true)
            .expect("the jailed editor runs");
        let received = std::fs::read_to_string(&arg_marker).unwrap();
        assert!(
            std::path::Path::new(&received).is_absolute(),
            "the editor receives an absolute path: {received}"
        );
        assert_eq!(
            std::fs::canonicalize(&received).unwrap(),
            std::fs::canonicalize(&draft).unwrap(),
            "the absolute path names the same file"
        );
        let pwd = std::fs::read_to_string(&pwd_marker).unwrap();
        assert_eq!(
            std::fs::canonicalize(pwd.trim()).unwrap(),
            std::fs::canonicalize(draft_dir.path()).unwrap(),
            "and the editor still starts in the draft file's directory"
        );
    }

    /// `$EDITOR` given as a relative path with a separator is made absolute
    /// before the jailed start directory changes, so it still launches from
    /// hrdr's working directory.
    #[cfg(unix)]
    #[test]
    fn a_relative_editor_program_is_made_absolute_before_the_jailed_start_directory() {
        use std::os::unix::fs::PermissionsExt;
        let draft_dir = tempfile::tempdir().unwrap();
        let script_dir = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let Some(relative_dir) = hrdr_test_support::relative_path(&cwd, script_dir.path()) else {
            eprintln!(
                "skipping: the temp directory is on a different drive than the working directory"
            );
            return;
        };
        // Deep enough that the relative path's `..` components, resolved from
        // the draft's directory instead of hrdr's cwd, do not land back at the
        // script's directory.
        let ups = relative_dir
            .components()
            .filter(|c| matches!(c, std::path::Component::ParentDir))
            .count();
        let mut nested = draft_dir.path().to_path_buf();
        for i in 0..=ups {
            nested.push(format!("d{i}"));
        }
        std::fs::create_dir_all(&nested).unwrap();
        let draft = nested.join("draft.md");
        std::fs::write(&draft, "").unwrap();
        let marker = script_dir.path().join("ran.txt");
        let script = script_dir.path().join("editor.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > '{}'\n", marker.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let relative = relative_dir.join("editor.sh");

        run_editor_with(&draft, &relative.to_string_lossy(), true)
            .expect("a relative editor program with a separator still launches in jail");
        assert!(
            marker.exists(),
            "the relative editor program ran from hrdr's working directory"
        );
    }

    /// A relative editor program still launches when the working directory is
    /// not valid UTF-8: the path is kept as a `PathBuf` instead of round-tripping
    /// through `to_string_lossy()`.
    ///
    /// Linux only: APFS on macOS refuses to create a file name that is not
    /// UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relative_editor_program_survives_a_non_utf8_working_directory() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"non-utf8-\xff"));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("editor.sh");
        std::fs::write(&script, "#!/bin/sh\n: > ran\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::util::tests::relative_editor_in_non_utf8_cwd_child",
                "--nocapture",
            ])
            .current_dir(&dir)
            .env("HRDR_TEST_NON_UTF8_CWD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            dir.join("ran").exists(),
            "the relative editor program ran in the non-UTF-8 directory"
        );
    }

    /// Runs only in the child process above, whose working directory is not
    /// valid UTF-8.
    ///
    /// Linux only: its parent creates a non-UTF-8 directory, which APFS on
    /// macOS refuses.
    #[cfg(target_os = "linux")]
    #[test]
    fn relative_editor_in_non_utf8_cwd_child() {
        if std::env::var_os("HRDR_TEST_NON_UTF8_CWD").is_none() {
            return;
        }
        run_editor_with(std::path::Path::new("draft.md"), "./editor.sh", false)
            .expect("the editor launches from a non-UTF-8 directory");
    }

    /// A bare editor name and an absolute editor path still open an absolute
    /// draft when hrdr's working directory has been deleted: only a relative
    /// editor path needs the working directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absolute_draft_and_non_relative_editor_survive_a_deleted_working_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        std::fs::create_dir(&gone).unwrap();
        let draft = root.path().join("draft.md");
        std::fs::write(&draft, "").unwrap();
        let marker = root.path().join("arg.txt");
        let script = root.path().join("editor.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n", marker.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::util::tests::deleted_cwd_editor_child",
                "--nocapture",
            ])
            .current_dir(&gone)
            .env("HRDR_TEST_DELETED_CWD_DIR", &gone)
            .env("HRDR_TEST_DELETED_CWD_DRAFT", &draft)
            .env("HRDR_TEST_DELETED_CWD_EDITOR", &script)
            .env("HRDR_TEST_DELETED_CWD_MARKER", &marker)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            draft.display().to_string(),
            "the absolute editor ran and received the absolute draft path"
        );
    }

    /// Runs only in the child process above, whose working directory has been
    /// deleted before any editor runs.
    ///
    /// Linux only: this child process deletes its own working directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn deleted_cwd_editor_child() {
        let Some(gone) = std::env::var_os("HRDR_TEST_DELETED_CWD_DIR") else {
            return;
        };
        let draft = std::path::PathBuf::from(
            std::env::var_os("HRDR_TEST_DELETED_CWD_DRAFT").expect("draft path"),
        );
        let editor = std::env::var("HRDR_TEST_DELETED_CWD_EDITOR").expect("absolute editor path");
        let marker = std::path::PathBuf::from(
            std::env::var_os("HRDR_TEST_DELETED_CWD_MARKER").expect("marker path"),
        );
        std::fs::remove_dir(&gone).expect("delete the working directory");
        run_editor_with(&draft, &editor, true)
            .expect("an absolute editor opens an absolute draft without a working directory");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            draft.display().to_string(),
            "the absolute editor received the absolute draft path"
        );
        for jailed in [true, false] {
            run_editor_with(&draft, "sh", jailed)
                .expect("a bare editor name opens an absolute draft without a working directory");
        }
        assert_eq!(
            std::env::current_dir().unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "the working directory is really gone"
        );
    }

    /// The unix convention, which every test below exercises unless it says
    /// otherwise.
    fn split_shell_words(input: &str) -> Vec<String> {
        split_words(input, true)
    }

    /// Windows: a backslash is a path separator, not an escape, so the value
    /// people set there survives whole — quoted or not.
    #[test]
    fn windows_paths_keep_their_backslashes() {
        assert_eq!(
            split_words(r"C:\tools\vim.exe -f", false),
            [r"C:\tools\vim.exe", "-f"]
        );
        assert_eq!(
            split_words(r#""C:\Program Files\Neovim\bin\nvim.exe" --clean"#, false),
            [r"C:\Program Files\Neovim\bin\nvim.exe", "--clean"]
        );
        // An escaped quote inside double quotes is still a quote.
        assert_eq!(split_words(r#""a\"b""#, false), [r#"a"b"#]);
    }

    /// What an editor saved comes back as the draft: CRLF folded, one trailing
    /// newline dropped, anything else kept.
    #[test]
    fn a_saved_draft_folds_crlf_and_drops_one_trailing_newline() {
        assert_eq!(
            draft_from_editor("line one\r\nline two\r\n"),
            "line one\nline two"
        );
        assert_eq!(draft_from_editor("kept\n\n"), "kept\n");
        assert_eq!(draft_from_editor("no newline"), "no newline");
    }

    #[test]
    fn simple_flag() {
        assert_eq!(split_shell_words("code -w"), ["code", "-w"]);
    }

    #[test]
    fn double_quoted_arg_preserves_space() {
        assert_eq!(
            split_shell_words(r#"code --profile "Work Profile" -w"#),
            ["code", "--profile", "Work Profile", "-w"]
        );
    }

    #[test]
    fn double_quoted_program_with_spaces() {
        assert_eq!(
            split_shell_words(r#""/path with spaces/editor" --wait"#),
            ["/path with spaces/editor", "--wait"]
        );
    }

    #[test]
    fn backslash_escaped_spaces() {
        assert_eq!(
            split_shell_words(r"/path\ with\ spaces/editor"),
            ["/path with spaces/editor"]
        );
    }

    #[test]
    fn single_quoted_program() {
        assert_eq!(split_shell_words("'my editor' -x"), ["my editor", "-x"]);
    }

    #[test]
    fn single_quotes_are_literal() {
        // No escapes inside single quotes: backslash stays verbatim.
        assert_eq!(split_shell_words(r"'a\b'"), [r"a\b"]);
    }

    #[test]
    fn escaped_quote_inside_double_quotes() {
        assert_eq!(split_shell_words(r#""a\"b""#), [r#"a"b"#]);
    }

    #[test]
    fn empty_string_yields_no_words() {
        assert!(split_shell_words("").is_empty());
    }

    #[test]
    fn whitespace_only_yields_no_words() {
        assert!(split_shell_words("   \t  ").is_empty());
    }

    #[test]
    fn unterminated_double_quote_emits_rest() {
        // Documented choice: leftover text is emitted, not rejected.
        assert_eq!(
            split_shell_words(r#"code "Work Profile"#),
            ["code", "Work Profile"]
        );
    }

    #[test]
    fn unterminated_single_quote_emits_rest() {
        assert_eq!(split_shell_words("code 'work"), ["code", "work"]);
    }

    #[test]
    fn trailing_backslash_is_literal() {
        assert_eq!(split_shell_words(r"code\"), [r"code\"]);
    }
}
