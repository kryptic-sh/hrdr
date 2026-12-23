//! Attachment readers: the media, text and directory listings that ride beside
//! a message. Every read goes through the guarded open in [`crate::file_read`].

use super::*;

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
/// A sniffer match is read bounded by the largest raw attachment any request
/// can carry — the request gate ([`hrdr_llm::media::check_attachments`]) would
/// refuse a larger encoding, so reading past it would only spend memory on a
/// file that cannot be sent. A file over that bound is refused with a message
/// naming the bound; a smaller one is read whole and the request's own
/// per-model/per-settings ceiling is applied later, as before.
pub fn read_attach_media(
    policy: &SandboxPolicy,
    path_str: impl AsRef<std::path::Path>,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<Option<Attachment>> {
    use std::io::Read;

    let path_str = path_str.as_ref();
    let shown = resolve_under(cwd, path_str);
    let label = display_path(&shown, unix_style_paths);
    let (mut file, _resolved) = open_read_file(policy, cwd, path_str, unix_style_paths)?;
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
                return Err(anyhow::anyhow!("can't read {label}: {e}"));
            }
        }
    }
    let Some(media_type) = MediaType::sniff(&head[..filled]) else {
        return Ok(None);
    };

    let max_raw = hrdr_llm::media::MAX_ATTACHMENT_RAW_BYTES;
    let mut bytes = head[..filled].to_vec();
    let remaining = max_raw.saturating_sub(bytes.len()) as u64;
    let mut tail = Vec::new();
    file.by_ref()
        .take(remaining.saturating_add(1))
        .read_to_end(&mut tail)
        .map_err(|e| anyhow::anyhow!("can't read {label}: {e}"))?;
    bytes.extend_from_slice(&tail);
    if bytes.len() > max_raw {
        anyhow::bail!(
            "can't attach {label}: too large — over the {max_raw}-byte raw limit the request's \
             encoded attachment ceiling can carry"
        );
    }
    let filename = shown
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path_str, unix_style_paths));
    Attachment::new(bytes, media_type, filename)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("can't attach {label}: {e}"))
}

/// Open and read a file that is safe to attach to a model request.
///
/// With `max_bytes`, reads at most that many bytes (plus one to detect
/// truncation) and returns the text cut on a char boundary with a trailing
/// truncation marker. A cap landing inside a 2-, 3- or 4-byte character drops
/// that partial character; a file whose first `max_bytes` bytes are text is
/// attached as cut text whatever follows them, while invalid UTF-8 within the
/// kept prefix is refused.
pub fn read_attach_file(
    policy: &SandboxPolicy,
    path_str: impl AsRef<std::path::Path>,
    cwd: &std::path::Path,
    max_bytes: Option<usize>,
    unix_style_paths: bool,
) -> anyhow::Result<String> {
    use std::io::Read;

    let path_str = path_str.as_ref();
    let shown = resolve_under(cwd, path_str);
    let label = display_path(&shown, unix_style_paths);
    let (mut file, _resolved) = open_read_file(policy, cwd, path_str, unix_style_paths)?;
    match max_bytes {
        None => {
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|e| anyhow::anyhow!("can't read {label}: {e}"))?;
            Ok(text)
        }
        Some(max) => {
            let mut bytes = Vec::new();
            file.by_ref()
                .take(max.saturating_add(1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| anyhow::anyhow!("can't read {label}: {e}"))?;
            let truncated = bytes.len() > max;
            bytes.truncate(max);
            match String::from_utf8(bytes) {
                Ok(text) if truncated => Ok(format!("{text}\n…[truncated]")),
                Ok(text) => Ok(text),
                Err(err) if truncated && err.utf8_error().error_len().is_none() => {
                    let valid = err.utf8_error().valid_up_to();
                    let bytes = err.into_bytes();
                    let text = String::from_utf8_lossy(&bytes[..valid]);
                    Ok(format!("{text}\n…[truncated]"))
                }
                Err(_) => Err(anyhow::anyhow!(
                    "can't read {label}: stream did not contain valid UTF-8"
                )),
            }
        }
    }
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
/// `secret_dir_reason` recognises (`~/.ssh`, `~/.gnupg`, a password store):
/// the file *names* in a key directory are not something to volunteer. An
/// ordinary folder named `identity` or ending in `.key`/`.pem` is listed.
///
/// Listed through the open handle (Linux `/proc/self/fd/N`; elsewhere the
/// canonical path with its identity compared to the handle again after the
/// listing, discarded on a mismatch). Entries past [`ATTACH_DIR_MAX_ENTRIES`]
/// are dropped and counted in a trailing line, so a truncated listing always
/// says so.
pub fn read_attach_dir(
    policy: &SandboxPolicy,
    path_str: impl AsRef<std::path::Path>,
    cwd: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<String> {
    let path_str = path_str.as_ref();
    let shown = resolve_under(cwd, path_str);
    let (handle, resolved) = open_read_dir(policy, cwd, path_str, unix_style_paths)?;
    guard_secret_dir_reason(&resolved, &shown, unix_style_paths)?;
    let mut entries: Vec<String> =
        crate::file_read::list_open_dir(&handle, &resolved, &shown, unix_style_paths)?
            .into_iter()
            .map(|entry| {
                let suffix = if entry.is_dir {
                    "/"
                } else if entry.is_symlink {
                    "@"
                } else {
                    ""
                };
                format!("{}{suffix}", entry.name)
            })
            .collect();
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

#[cfg(test)]
mod tests {
    use super::*;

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
                read_attach_file(&SandboxPolicy::unconfined(), missing, root, None, style)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(
                read_attach_media(&SandboxPolicy::unconfined(), missing, root, style)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(
                read_attach_file(
                    &SandboxPolicy::unconfined(),
                    "nested/child",
                    root,
                    None,
                    style
                )
                .unwrap_err()
                .to_string(),
                format!("not a regular file: {}", label("nested/child"))
            );
            assert_eq!(
                read_attach_dir(&SandboxPolicy::unconfined(), "nested/note.txt", root, style)
                    .unwrap_err()
                    .to_string(),
                format!("not a directory: {}", label("nested/note.txt"))
            );
            for err in [
                read_attach_file(
                    &SandboxPolicy::unconfined(),
                    "nested/.env",
                    root,
                    None,
                    style,
                )
                .unwrap_err(),
                read_attach_media(&SandboxPolicy::unconfined(), "nested/.env", root, style)
                    .unwrap_err(),
            ] {
                assert!(
                    err.to_string()
                        .starts_with(&format!("refusing to read {}:", label("nested/.env"))),
                    "{err}"
                );
                assert!(err.to_string().ends_with("they must provide it"), "{err}");
            }
            assert_eq!(
                read_attach_file(
                    &SandboxPolicy::unconfined(),
                    "nested/note.txt",
                    root,
                    Some(1),
                    style
                )
                .unwrap(),
                "b\n…[truncated]"
            );
            let utf8_error = std::fs::read_to_string(root.join("nested/bad.txt")).unwrap_err();
            assert_eq!(
                read_attach_file(
                    &SandboxPolicy::unconfined(),
                    "nested/bad.txt",
                    root,
                    None,
                    style
                )
                .unwrap_err()
                .to_string(),
                format!("can't read {}: {utf8_error}", label("nested/bad.txt"))
            );
            let (_file, target) =
                open_read_file(&SandboxPolicy::unconfined(), root, "nested/note.txt", style)
                    .unwrap();
            assert_eq!(
                target,
                crate::canonicalize_nearest(&resolve_under(root, "nested/note.txt"))
            );
            assert_eq!(
                read_attach_file(
                    &SandboxPolicy::unconfined(),
                    "nested/note.txt",
                    root,
                    None,
                    style
                )
                .unwrap(),
                body
            );
            assert_eq!(
                read_attach_media(&SandboxPolicy::unconfined(), "nested/shot.png", root, style)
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
                read_attach_dir(&SandboxPolicy::unconfined(), "nested", root, style).unwrap(),
                expected.join("\n")
            );
            #[cfg(unix)]
            {
                assert_eq!(
                    read_attach_file(
                        &SandboxPolicy::unconfined(),
                        r"nested/literal\name",
                        root,
                        None,
                        style
                    )
                    .unwrap(),
                    "body"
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
                read_attach_dir(&SandboxPolicy::unconfined(), ".", root, style).unwrap(),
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

        let img = read_attach_media(&SandboxPolicy::unconfined(), "shot.png", cwd, true)
            .unwrap()
            .expect("a png");
        assert_eq!(img.media_type(), MediaType::Png);
        assert_eq!(img.filename(), "shot.png");
        let doc = read_attach_media(&SandboxPolicy::unconfined(), "report.pdf", cwd, true)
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
            read_attach_media(&SandboxPolicy::unconfined(), "liar.png", cwd, true)
                .unwrap()
                .is_none(),
            "a .png holding text is not an image"
        );
        assert_eq!(
            read_attach_media(&SandboxPolicy::unconfined(), "screenshot", cwd, true)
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
                read_attach_media(&SandboxPolicy::unconfined(), name, cwd, true)
                    .unwrap()
                    .is_none(),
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
        assert!(read_attach_media(&SandboxPolicy::unconfined(), "nope.png", cwd, true).is_err());

        // A secret file whose bytes *are* a PNG is still off-limits.
        std::fs::write(cwd.join(".env"), png_bytes(8)).unwrap();
        let err = read_attach_media(&SandboxPolicy::unconfined(), ".env", cwd, true).unwrap_err();
        assert!(
            err.to_string().contains("secret"),
            "expected the secret-file refusal, got: {err}"
        );
    }

    /// The reader stops at the raw ceiling the request gate applies (a larger
    /// file could never be sent) and refuses it with a message; a smaller image
    /// still comes back whole, with its per-type ceiling left to the gate.
    #[test]
    fn read_attach_media_is_bounded_by_the_request_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let big = 300 * 1024;
        std::fs::write(cwd.join("big.png"), png_bytes(big)).unwrap();

        let a = read_attach_media(&SandboxPolicy::unconfined(), "big.png", cwd, true)
            .unwrap()
            .expect("a png");
        // 4 encoded bytes per 3 raw: the whole file arrived, not a prefix.
        assert_eq!(a.encoded_len(), (big + 8).div_ceil(3) * 4);

        let max_raw = hrdr_llm::media::MAX_ATTACHMENT_RAW_BYTES;
        let huge = cwd.join("huge.png");
        let mut file = std::fs::File::create(&huge).unwrap();
        std::io::Write::write_all(&mut file, &png_bytes(0)).unwrap();
        file.set_len((max_raw + 1) as u64).unwrap();
        drop(file);
        let err = read_attach_media(&SandboxPolicy::unconfined(), "huge.png", cwd, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("too large") && err.contains(&max_raw.to_string()),
            "the over-limit refusal names the bound: {err}"
        );
    }

    /// A cap inside a 2-, 3- or 4-byte character drops the partial character
    /// and marks the cut; a valid prefix stays attached as cut text whatever
    /// follows the cap, while invalid UTF-8 inside the cap is refused.
    #[test]
    fn read_attach_file_cuts_on_a_char_boundary_and_refuses_invalid_utf8_before_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for (name, ch, len) in [
            ("two.txt", 'é', 2),
            ("three.txt", '€', 3),
            ("four.txt", '😀', 4),
        ] {
            let body = format!("a{ch}b");
            std::fs::write(cwd.join(name), body.as_bytes()).unwrap();
            assert_eq!(
                read_attach_file(&SandboxPolicy::unconfined(), name, cwd, Some(len), true).unwrap(),
                "a\n…[truncated]",
                "{len}-byte character cut inside"
            );
        }

        let mut tail = "a".repeat(10).into_bytes();
        tail.push(0xff);
        std::fs::write(cwd.join("tail.txt"), &tail).unwrap();
        assert_eq!(
            read_attach_file(
                &SandboxPolicy::unconfined(),
                "tail.txt",
                cwd,
                Some(10),
                true
            )
            .unwrap(),
            format!("{}\n…[truncated]", "a".repeat(10)),
            "first ten bytes are text, the tail after the cap is not"
        );

        std::fs::write(cwd.join("bad.txt"), b"ok\xffrest").unwrap();
        let err = read_attach_file(&SandboxPolicy::unconfined(), "bad.txt", cwd, Some(10), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("stream did not contain valid UTF-8"), "{err}");
    }

    /// `@dir` refuses the whole keyring directories only: a directory named
    /// `identity` or ending in `.key`/`.pem` is an ordinary folder and lists.
    #[test]
    fn attach_directory_refuses_keyring_directories_and_lists_ordinary_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in [".ssh", ".gnupg", ".password-store"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("secret"), "x").unwrap();
            let err = read_attach_dir(&SandboxPolicy::unconfined(), name, root, true)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("refusing to read") && err.contains(name),
                "{err}"
            );
            assert!(
                open_read_dir(&SandboxPolicy::unconfined(), root, name, true).is_ok(),
                "the shared directory open leaves the secret decision to the caller"
            );
        }
        for name in ["src/identity", "certs.key", "bundle.pem"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("listed.txt"), "x").unwrap();
            let listing = read_attach_dir(&SandboxPolicy::unconfined(), name, root, true)
                .unwrap_or_else(|e| panic!("{name} is an ordinary folder: {e}"));
            assert!(listing.contains("listed.txt"), "{name}: {listing}");
            let ctx_cwd = root.to_path_buf();
            let ctx = crate::ToolContext::new(ctx_cwd);
            let out = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(<crate::tools::LsTool as crate::Tool>::execute(
                    &crate::tools::LsTool,
                    serde_json::json!({"path": name}),
                    &ctx,
                ))
                .unwrap();
            assert!(out.contains("listed.txt"), "{name}: {out}");
        }
    }
}
