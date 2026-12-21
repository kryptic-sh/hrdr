use std::path::PathBuf;

use super::*;
use crate::paths::{file_identity, path_identity};

/// Open a file that is safe to attach to a model request, returning the handle
/// and the path it resolved to.
///
/// The handle is opened *before* validation and everything downstream reads
/// through that same handle, so the validated path cannot be swapped for another
/// file between the check and the read.
fn open_attach_file(
    path_str: &str,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<(std::fs::File, PathBuf)> {
    let resolved = resolve_under(cwd, path_str);
    let file = std::fs::File::open(&resolved).map_err(|e| {
        anyhow::anyhow!(
            "can't open {}: {e}",
            display_path(&resolved, unix_style_paths)
        )
    })?;
    let canon = validate_attach_path(path_str, cwd, unix_style_paths)?;

    // Prove the opened handle is the same object canonicalization validated. If
    // any path component changed during validation, reject it. Compared through
    // [`FileIdentity`], which both platforms implement — this check was once
    // unix-only while the Windows identity helpers sat unused beside it.
    if file_identity(&file)? != path_identity(&canon)? {
        anyhow::bail!(
            "{} changed while it was being validated",
            display_path(&resolved, unix_style_paths)
        );
    }
    Ok((file, resolved))
}

/// How many leading bytes are enough to identify every type
/// [`hrdr_llm::media::MediaType::sniff`] knows: the longest signature it checks
/// is WebP's, which needs the RIFF header plus the form type at bytes 8..12.
const SNIFF_BYTES: usize = 12;

/// Read a file as an image/PDF [`Attachment`] when its **bytes** say it is one.
///
/// `Ok(None)` means "not something hrdr can attach" — the leading bytes match no
/// [`MediaType`] — and the caller should fall back to the text path
/// ([`read_attach_file`]). The extension is never consulted: a `.png` holding a
/// text file reads as text, and a screenshot saved without an extension still
/// attaches.
///
/// **No size cap here.** How large an attachment may be belongs to the request it
/// is headed for — the endpoint's limit and the user's `max_attachment_bytes`
/// over it — and that is enforced once, at the gate every request passes through
/// ([`hrdr_llm::media::check_attachments`]). The text cap
/// (`hrdr_app::MAX_ATTACH_BYTES`) is a context-window guard for inlined *text*
/// and has nothing to say about an image, whose bytes never enter the text at
/// all.
pub fn read_attach_media(
    path_str: &str,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<Option<Attachment>> {
    use std::io::Read;

    let (mut file, resolved) = open_attach_file(path_str, cwd, unix_style_paths)?;
    let mut head = [0u8; SNIFF_BYTES];
    let mut filled = 0;
    // One `read` may return fewer bytes than asked for even mid-file; loop until
    // the header is complete or the file ends (a file shorter than any signature
    // simply sniffs to `None`).
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "can't read {}: {e}",
                    display_path(&resolved, unix_style_paths)
                ));
            }
        }
    }
    let Some(media_type) = MediaType::sniff(&head[..filled]) else {
        return Ok(None);
    };

    let mut bytes = head[..filled].to_vec();
    file.read_to_end(&mut bytes).map_err(|e| {
        anyhow::anyhow!(
            "can't read {}: {e}",
            display_path(&resolved, unix_style_paths)
        )
    })?;
    let filename = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_str.to_string());
    Attachment::new(bytes, media_type, filename)
        .map(Some)
        .map_err(|e| {
            anyhow::anyhow!(
                "can't attach {}: {e}",
                display_path(&resolved, unix_style_paths)
            )
        })
}

/// Open and read a file that is safe to attach to a model request.
///
/// The file handle is opened before validation and read through that same handle,
/// preventing the validated path from being replaced between validation and read.
pub fn read_attach_file(
    path_str: &str,
    cwd: &std::path::Path,
    max_bytes: Option<usize>,
    unix_style_paths: bool,
) -> anyhow::Result<String> {
    use std::io::Read;

    let (mut file, resolved) = open_attach_file(path_str, cwd, unix_style_paths)?;

    if let Some(max) = max_bytes {
        let len = file
            .metadata()
            .map_err(|e| {
                anyhow::anyhow!(
                    "can't stat {}: {e}",
                    display_path(&resolved, unix_style_paths)
                )
            })?
            .len() as usize;
        if len > max {
            anyhow::bail!(
                "{} is {} bytes, over the {max} byte limit for attachments",
                display_path(&resolved, unix_style_paths),
                len
            );
        }
    }

    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| {
        anyhow::anyhow!(
            "can't read {}: {e}",
            display_path(&resolved, unix_style_paths)
        )
    })?;
    Ok(text)
}

/// How many entries an attached directory listing shows before it is cut short.
///
/// A directory mention is a *pointer* — enough for the model to know what is
/// there and read what it wants — not an inventory, so a `node_modules` or a
/// 5000-file asset dir costs a bounded amount of context.
pub const ATTACH_DIR_MAX_ENTRIES: usize = 200;

/// List a directory that is safe to attach to a model request: one level, names
/// only, separator-suffixed for subdirectories and `@` for symlinks — the same shape
/// the `ls` tool returns, so the model reads one format either way.
///
/// Used for an `@dir` mention, where inlining content makes no sense but the
/// contents are exactly what the user is pointing at. Refuses a directory that
/// [`secret_file_reason`] recognises (`~/.ssh`, `~/.gnupg`, a password store):
/// the file *names* in a key directory are not something to volunteer.
///
/// Entries past [`ATTACH_DIR_MAX_ENTRIES`] are dropped and counted in a trailing
/// line, so a truncated listing always says so.
pub fn read_attach_dir(
    path_str: &str,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<String> {
    let resolved = resolve_under(cwd, path_str);
    if !resolved.is_dir() {
        anyhow::bail!(
            "not a directory: {}",
            display_path(&resolved, unix_style_paths)
        );
    }
    let canon = resolved.canonicalize().map_err(|e| {
        anyhow::anyhow!(
            "can't resolve {}: {e}",
            display_path(&resolved, unix_style_paths)
        )
    })?;
    if let Some(reason) = secret_file_reason(&canon) {
        anyhow::bail!(
            "refusing to list {}: {reason} — secret/credential paths are off-limits",
            display_path(&resolved, unix_style_paths),
        );
    }
    let mut entries: Vec<String> = Vec::new();
    for e in std::fs::read_dir(&canon)
        .map_err(|e| {
            anyhow::anyhow!(
                "can't list {}: {e}",
                display_path(&resolved, unix_style_paths)
            )
        })?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_string();
        let suffix = match e.file_type() {
            Ok(t) if t.is_dir() => "/",
            Ok(t) if t.is_symlink() => "@",
            _ => "",
        };
        entries.push(format!("{name}{suffix}"));
    }
    if entries.is_empty() {
        return Ok("(empty directory)".to_string());
    }
    entries.sort();
    let total = entries.len();
    entries.truncate(ATTACH_DIR_MAX_ENTRIES);
    for entry in &mut entries {
        *entry = display_path(std::path::Path::new(entry), unix_style_paths);
    }
    let mut out = entries.join("\n");
    if total > ATTACH_DIR_MAX_ENTRIES {
        out.push_str(&format!(
            "\n…[{} more of {total} entries not shown]",
            total - ATTACH_DIR_MAX_ENTRIES
        ));
    }
    Ok(out)
}

/// Validate that a file path is safe to attach (read and share with the model).
///
/// `path_str` is the user-provided path (e.g., from `@file.txt` or `/add file.txt`).
/// It is resolved against `cwd`, canonicalized, and checked against security policies:
///
/// * Must be a regular, readable file (not a directory, socket, etc.)
/// * Must not be a secret/credential file (see [`secret_file_reason`])
///
/// Returns the canonicalized [`PathBuf`] on success.
pub fn validate_attach_path(
    path_str: &str,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<PathBuf> {
    let resolved = resolve_under(cwd, path_str);
    // Reject non-regular files (directories, sockets, etc.).
    if !resolved.is_file() {
        anyhow::bail!(
            "not a regular file: {}",
            display_path(&resolved, unix_style_paths)
        );
    }
    // Canonicalize — resolves symlinks and `..` components.
    let canon = resolved.canonicalize().map_err(|e| {
        anyhow::anyhow!(
            "can't resolve {}: {e}",
            display_path(&resolved, unix_style_paths)
        )
    })?;
    // Reject secret/credential files.
    if let Some(reason) = secret_file_reason(&canon) {
        anyhow::bail!(
            "refusing to attach {}: {reason} — secret/credential files are off-limits",
            display_path(&resolved, unix_style_paths),
        );
    }
    Ok(canon)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- validate_attach_path ----

    /// Attachments are no longer confined to cwd (full-access default): a file
    /// above cwd, reached by `..` or an absolute path, attaches fine. Only the
    /// secret-file and is-file gates remain.
    #[test]
    fn validate_attach_path_allows_outside_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "data").unwrap();

        // Relative `..` escape.
        assert!(validate_attach_path("../outside.txt", &cwd, true).is_ok());
        // Absolute path outside cwd.
        assert!(validate_attach_path(&outside.to_string_lossy(), &cwd, true).is_ok());
    }

    #[test]
    fn validate_attach_path_rejects_secret_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join(".env"), "SECRET=1").unwrap();

        let err = validate_attach_path(".env", &cwd, true).unwrap_err();
        assert!(
            err.to_string().contains("secret"),
            "expected secret-file error, got: {err}"
        );
    }

    #[test]
    fn validate_attach_path_accepts_valid_nested_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let sub = cwd.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("notes.txt"), "hello").unwrap();

        let canon = validate_attach_path("sub/notes.txt", &cwd, true).unwrap();
        assert!(canon.exists());
        assert_eq!(std::fs::read_to_string(&canon).unwrap(), "hello");
    }

    #[test]
    fn validate_attach_path_rejects_nonexistent_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        let err = validate_attach_path("nope.txt", &cwd, true).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected not-a-file error, got: {err}"
        );
    }

    #[test]
    fn validate_attach_path_rejects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir(cwd.join("subdir")).unwrap();

        let err = validate_attach_path("subdir", &cwd, true).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected not-a-file error, got: {err}"
        );
    }

    #[test]
    fn attachment_presentation_preserves_targets_and_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("nested/child")).unwrap();
        let body = r"body\with/mixed separators";
        std::fs::write(root.join("nested/note.txt"), body).unwrap();
        std::fs::write(root.join("nested/bad.txt"), [0xff]).unwrap();
        std::fs::write(root.join("nested/.env"), "FAKE=fixture").unwrap();
        let bytes = png_bytes(16);
        std::fs::write(root.join("nested/shot.png"), &bytes).unwrap();
        for style in [false, true] {
            let label = |rel: &str| {
                let raw = resolve_under(root, rel).display().to_string();
                if cfg!(windows) {
                    if style {
                        raw.replace('\\', "/")
                    } else {
                        raw.replace('/', "\\")
                    }
                } else {
                    raw
                }
            };
            let missing = "nested/missing.txt";
            let os_error = std::fs::File::open(root.join(missing)).unwrap_err();
            let expected = format!("can't open {}: {os_error}", label(missing));
            assert_eq!(
                read_attach_file(missing, root, None, style)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(
                read_attach_media(missing, root, style)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            for rel in [missing, "nested/child"] {
                assert_eq!(
                    validate_attach_path(rel, root, style)
                        .unwrap_err()
                        .to_string(),
                    format!("not a regular file: {}", label(rel))
                );
            }
            assert_eq!(
                read_attach_dir("nested/note.txt", root, style)
                    .unwrap_err()
                    .to_string(),
                format!("not a directory: {}", label("nested/note.txt"))
            );
            for err in [
                validate_attach_path("nested/.env", root, style).unwrap_err(),
                read_attach_file("nested/.env", root, None, style).unwrap_err(),
                read_attach_media("nested/.env", root, style).unwrap_err(),
            ] {
                assert!(
                    err.to_string()
                        .starts_with(&format!("refusing to attach {}:", label("nested/.env"))),
                    "{err}"
                );
                assert!(
                    err.to_string()
                        .ends_with("secret/credential files are off-limits"),
                    "{err}"
                );
            }
            assert_eq!(
                read_attach_file("nested/note.txt", root, Some(1), style)
                    .unwrap_err()
                    .to_string(),
                format!(
                    "{} is {} bytes, over the 1 byte limit for attachments",
                    label("nested/note.txt"),
                    body.len()
                )
            );
            let utf8_error = std::fs::read_to_string(root.join("nested/bad.txt")).unwrap_err();
            assert_eq!(
                read_attach_file("nested/bad.txt", root, None, style)
                    .unwrap_err()
                    .to_string(),
                format!("can't read {}: {utf8_error}", label("nested/bad.txt"))
            );
            assert_eq!(
                validate_attach_path("nested/note.txt", root, style).unwrap(),
                root.join("nested/note.txt").canonicalize().unwrap()
            );
            let (file, target) = open_attach_file("nested/note.txt", root, style).unwrap();
            assert_eq!(target, resolve_under(root, "nested/note.txt"));
            assert_eq!(
                file_identity(&file).unwrap(),
                path_identity(&target).unwrap()
            );
            assert_eq!(
                read_attach_file("nested/note.txt", root, None, style).unwrap(),
                body
            );
            assert_eq!(
                read_attach_media("nested/shot.png", root, style)
                    .unwrap()
                    .unwrap(),
                Attachment::new(bytes.clone(), MediaType::Png, "shot.png").unwrap()
            );
        }
    }

    #[test]
    fn attachment_presentation_directory_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("nested/child")).unwrap();
        std::fs::write(root.join("nested/note.txt"), "body").unwrap();
        #[cfg(unix)]
        std::fs::write(root.join(r"nested/literal\name"), "body").unwrap();
        let linked = hrdr_test_support::symlink_or_skip(
            std::path::Path::new("note.txt"),
            &root.join("nested/link"),
        );
        for style in [false, true] {
            let mut expected = vec![
                if cfg!(windows) && !style {
                    "child\\"
                } else {
                    "child/"
                },
                "note.txt",
                #[cfg(unix)]
                r"literal\name",
            ];
            if linked {
                expected.push("link@");
            }
            expected.sort();
            assert_eq!(
                read_attach_dir("nested", root, style).unwrap(),
                expected.join("\n")
            );
            #[cfg(unix)]
            {
                assert_eq!(
                    read_attach_file(r"nested/literal\name", root, None, style).unwrap(),
                    "body"
                );
                assert_eq!(
                    validate_attach_path(r"nested/literal\name", root, style).unwrap(),
                    root.join(r"nested/literal\name").canonicalize().unwrap()
                );
            }
        }
    }

    #[test]
    fn attachment_presentation_directory_order_and_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("foo")).unwrap();
        std::fs::write(root.join("foo0"), "body").unwrap();
        let mut earlier = Vec::new();
        for i in 0..ATTACH_DIR_MAX_ENTRIES - 1 {
            let name = format!("a{i:04}");
            std::fs::write(root.join(&name), "body").unwrap();
            earlier.push(name);
        }
        for style in [true, false] {
            let suffix = if cfg!(windows) && !style { "\\" } else { "/" };
            assert_eq!(
                read_attach_dir(".", root, style).unwrap(),
                format!(
                    "{}\nfoo{suffix}\n…[1 more of {} entries not shown]",
                    earlier.join("\n"),
                    ATTACH_DIR_MAX_ENTRIES + 1
                )
            );
        }
    }

    // ---- read_attach_media ----

    /// A PNG header followed by filler, and a PDF header followed by text — the
    /// smallest byte strings each sniffs as.
    fn png_bytes(pad: usize) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.resize(v.len() + pad, 0);
        v
    }

    /// An image and a PDF each come back as an attachment of the type their
    /// **bytes** say, named for the file they came from.
    #[test]
    fn read_attach_media_returns_an_attachment_for_image_and_pdf_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("shot.png"), png_bytes(64)).unwrap();
        std::fs::write(cwd.join("report.pdf"), b"%PDF-1.7\nbody\n%%EOF\n").unwrap();

        let img = read_attach_media("shot.png", cwd, true)
            .unwrap()
            .expect("a png");
        assert_eq!(img.media_type(), MediaType::Png);
        assert_eq!(img.filename(), "shot.png");
        let doc = read_attach_media("report.pdf", cwd, true)
            .unwrap()
            .expect("a pdf");
        assert_eq!(doc.media_type(), MediaType::Pdf);
        assert_eq!(doc.filename(), "report.pdf");
    }

    /// The extension is a claim and the bytes are the fact — in both directions.
    /// A text file named `.png` is not an image, and a screenshot saved without
    /// an extension still is one.
    #[test]
    fn read_attach_media_reads_the_bytes_not_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("liar.png"), "just text, no signature").unwrap();
        std::fs::write(cwd.join("screenshot"), png_bytes(16)).unwrap();

        assert!(
            read_attach_media("liar.png", cwd, true).unwrap().is_none(),
            "a .png holding text is not an image"
        );
        assert_eq!(
            read_attach_media("screenshot", cwd, true)
                .unwrap()
                .expect("bytes are a png")
                .media_type(),
            MediaType::Png
        );
    }

    /// Anything the sniffer does not know is `None` (the caller reads it as
    /// text), including a file too short to carry a signature at all.
    #[test]
    fn read_attach_media_returns_none_for_unsupported_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("notes.md"), "# hello\n").unwrap();
        std::fs::write(cwd.join("tiny.bin"), b"\x89PN").unwrap();
        // A RIFF container that is not WebP — a .wav — is a real near-miss.
        std::fs::write(cwd.join("clip.wav"), b"RIFF\x24\x08\x00\x00WAVEfmt ").unwrap();
        std::fs::write(cwd.join("empty.png"), b"").unwrap();

        for name in ["notes.md", "tiny.bin", "clip.wav", "empty.png"] {
            assert!(
                read_attach_media(name, cwd, true).unwrap().is_none(),
                "{name} is not something hrdr can attach"
            );
        }
    }

    /// The same refusals the text path makes: a missing file and a secret file
    /// are errors, not attachments — the media reader goes through the same
    /// open-then-validate handle as [`read_attach_file`].
    #[test]
    fn read_attach_media_refuses_what_the_text_path_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(read_attach_media("nope.png", cwd, true).is_err());

        // A secret file whose bytes *are* a PNG is still off-limits.
        std::fs::write(cwd.join(".env"), png_bytes(8)).unwrap();
        let err = read_attach_media(".env", cwd, true).unwrap_err();
        assert!(
            err.to_string().contains("secret"),
            "expected the secret-file refusal, got: {err}"
        );
    }

    /// No size cap of its own: a file far past the *text* attach cap comes back
    /// whole, because an image's ceiling belongs to the request gate
    /// (`check_attachments`), not to the reader.
    #[test]
    fn read_attach_media_applies_no_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let big = 300 * 1024;
        std::fs::write(cwd.join("big.png"), png_bytes(big)).unwrap();

        let a = read_attach_media("big.png", cwd, true)
            .unwrap()
            .expect("a png");
        // 4 encoded bytes per 3 raw: the whole file arrived, not a prefix.
        assert_eq!(a.encoded_len(), (big + 8).div_ceil(3) * 4);
    }
}
