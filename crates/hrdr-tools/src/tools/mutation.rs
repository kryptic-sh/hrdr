use std::path::Path;

use anyhow::{Context, Result};

use crate::ToolContext;

pub struct FileChange {
    pub content_after: String,
    pub notes: Vec<String>,
}

impl FileChange {
    /// The notes as one block ready to splice into a tool's success message: one
    /// per line behind a leading newline, or empty when there are none.
    pub fn formatted_notes(&self) -> String {
        let mut out = self.notes.join("\n");
        if !out.is_empty() {
            out.insert(0, '\n');
        }
        out
    }
}

/// RAII guard that removes the temp file on drop unless kept.
struct TempFile {
    path: std::path::PathBuf,
    keep: bool,
}

impl TempFile {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path, keep: false }
    }
    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Checkpoint the file, write `content`, run post-edit hooks, re-read if hooks
/// ran, then collect LSP diagnostics for the final content. Returns the
/// post-hook content plus hook/diagnostic notes (if any).
pub async fn apply_file_change(
    ctx: &ToolContext,
    path: &Path,
    hook_event: &str,
    content: &str,
) -> Result<FileChange> {
    // Snapshot the prior content for the test nudge, but only when a note could
    // actually be owed — see `nudge_baseline`. A `rename`/rollback is excluded
    // there: those rewrite files the model did not choose to change, so counting
    // them as "changed code without a test" would be a lie about what it did.
    let nudge_before = nudge_baseline(ctx, path, hook_event).await;
    // Re-check immediately before the pathname operation. This portable guard
    // cannot make arbitrary filesystems transactional, but closes the long
    // validation/planning window and refuses any symlink inserted meanwhile.
    atomic_write(path, content).await.with_context(|| {
        format!(
            "writing {}",
            crate::display_path(path, ctx.unix_style_paths)
        )
    })?;
    finish_file_change(ctx, path, hook_event, content, nudge_before).await
}

/// Why [`create_file_change`] failed: something already exists at the
/// destination, or the create itself failed.
pub(crate) enum CreateFailure {
    AlreadyExists,
    Failed(anyhow::Error),
}

/// Create `path` as a new file, refusing any path that already exists, then
/// run the same verification/hook/LSP/test-nudge steps as
/// [`apply_file_change`].
///
/// Unlike `apply_file_change` the destination is never replaced or written
/// through: [`create_new_file`] refuses an existing file, directory or symlink
/// (even a dangling one) atomically.
pub(crate) async fn create_file_change(
    ctx: &ToolContext,
    path: &Path,
    hook_event: &str,
    content: &str,
) -> std::result::Result<FileChange, CreateFailure> {
    let nudge_before = nudge_baseline(ctx, path, hook_event).await;
    if let Err(e) = create_new_file(path, content).await {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            CreateFailure::AlreadyExists
        } else {
            CreateFailure::Failed(anyhow::Error::new(e).context(format!(
                "writing {}",
                crate::display_path(path, ctx.unix_style_paths)
            )))
        });
    }
    finish_file_change(ctx, path, hook_event, content, nudge_before)
        .await
        .map_err(CreateFailure::Failed)
}

/// The shared tail of every content mutation: bump the verification ledger,
/// run the file hooks, re-read post-hook content, and collect LSP diagnostics
/// and the test nudge.
async fn finish_file_change(
    ctx: &ToolContext,
    path: &Path,
    hook_event: &str,
    content: &str,
    nudge_before: Option<String>,
) -> Result<FileChange> {
    // The write landed, so whatever this session had verified is now verified
    // about older code. Same gate as the nudge — a `rename`/rollback is not the
    // model changing code, and a file with no test idiom is not code — and the
    // same `markers` table, so the two features can never disagree about what
    // counts as source. Only on the success path: a failed write invalidates
    // nothing.
    if matches!(hook_event, "edit" | "write" | "replace")
        && !crate::test_nudge::markers(path).is_empty()
    {
        ctx.verification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bump_source();
    }
    let mut notes = crate::run_file_hooks(&ctx.hooks, hook_event, path, &ctx.cwd).await;
    let content_after = if !ctx.hooks.is_empty() {
        tokio::fs::read_to_string(path).await.with_context(|| {
            format!(
                "rereading {} after {hook_event} hook",
                crate::display_path(path, ctx.unix_style_paths)
            )
        })?
    } else {
        content.to_string()
    };
    // Diagnostics run on the *post-hook* content — what's actually on disk.
    if let Some(lsp) = &ctx.lsp
        && let Some(note) = lsp
            .diagnostics_note(path, &content_after, ctx.unix_style_paths)
            .await
    {
        notes.push(note);
    }
    // Last, so a compile error the model must act on is never pushed down the
    // result by a reminder it can act on afterwards.
    if let Some(before) = nudge_before
        && let Some(note) = ctx
            .test_nudge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(path, &before, &content_after)
    {
        notes.push(note.to_string());
    }
    Ok(FileChange {
        content_after,
        notes,
    })
}

/// The file's content before this change, when the test nudge might have
/// something to say about it — and `None` when it certainly won't, which is the
/// point: that answer costs a lock and no I/O, so a session that writes tests
/// (or edits config, or renames a symbol) never pays for the read.
///
/// A missing file reads as empty rather than failing: creating a new source file
/// with no test is exactly the case worth a note, and it is not this function's
/// job to decide whether the write itself will succeed.
async fn nudge_baseline(ctx: &ToolContext, path: &Path, hook_event: &str) -> Option<String> {
    if !matches!(hook_event, "edit" | "write" | "replace") {
        return None;
    }
    let might = ctx
        .test_nudge
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .might_nudge(path);
    if !might {
        return None;
    }
    Some(tokio::fs::read_to_string(path).await.unwrap_or_default())
}

/// Write `content` to `path` crash-safely: build the new bytes in a sibling temp
/// file, fsync it, preserve the target's existing permission mode, then `rename`
/// it over the target. A rename is atomic on the same filesystem, so a
/// SIGKILL/OOM/power-loss mid-write leaves the target either wholly the old file
/// or wholly the new one — never truncated or half-written, which the old
/// `open(O_TRUNC)+write` in place could.
///
/// Falls back to an in-place write when a rename would change the file's
/// identity rather than its contents: a symlink — where rename would replace the
/// link with a regular file instead of updating its target — or a hardlinked
/// target (link count `> 1`) — where rename would detach this name from its
/// siblings. Both cases are detected on every platform: symlinks and hard links
/// exist on Windows too, and silently converting one into a regular file is the
/// same data loss there as anywhere else.
pub(crate) async fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    // Design note — accepted write-path TOCTOU: the sandbox check
    // (`resolve_write`) canonicalizes and validates the target, then this
    // function re-opens it by path, so a same-user symlink swap in between can
    // redirect the write. There is no privilege boundary here (it takes a
    // hostile process racing the agent's own edits), and closing it would take
    // handle-relative no-follow opens (`openat` / `NtCreateFile` relative to a
    // directory handle), which the owner declined for hrdr's own state files;
    // see `docs/security.md`, "Hardening notes" and "Declined findings".
    // `symlink_metadata` is an lstat and portable: it describes the link
    // itself, not its destination, and `is_symlink` reports Windows symlinks as
    // well. Ask it first — one cheap call that needs no open — because reading
    // the link count opens the path on Windows and would follow the very link
    // being checked.
    let existing = tokio::fs::symlink_metadata(path).await.ok();
    // `is_ok_and`, not `?`, on the link count: one we cannot read (a Windows
    // sharing violation, say) must not fail the write — fall through to the
    // temp+rename path, which is what a single-linked file wants anyway. The `||`
    // also short-circuits, which is what keeps the count from being asked for a
    // symlink.
    if let Some(meta) = &existing
        && (meta.file_type().is_symlink() || crate::hardlink_count(path).is_ok_and(|n| n > 1))
    {
        return tokio::fs::write(path, content).await;
    }
    write_via_temp(path, content, preserved_permissions(existing.as_ref())).await
}

/// The permissions to carry from an existing target onto its replacement, or
/// `None` to leave the temp file's own.
///
/// On unix that is the target's mode, so an executable script stays executable
/// across an edit; a brand-new file keeps whatever mode the temp was created
/// with.
#[cfg(unix)]
fn preserved_permissions(existing: Option<&std::fs::Metadata>) -> Option<std::fs::Permissions> {
    existing.map(|m| m.permissions())
}

/// The permissions to carry from an existing target onto its replacement.
///
/// Always `None` on Windows: the only bit `Permissions` carries there is
/// read-only, and copying that onto the temp file would make the temp
/// un-renameable — the write would fail on exactly the files it was trying to
/// preserve something about. Access is governed by the ACL, which the rename
/// leaves to the containing directory's inheritance either way.
#[cfg(not(unix))]
fn preserved_permissions(_existing: Option<&std::fs::Metadata>) -> Option<std::fs::Permissions> {
    None
}

/// Whether a `hard_link` failure means the filesystem does not support hard
/// links, so the publish step should fall back to creating the destination
/// directly.
///
/// * `Unsupported`: Unix maps `EOPNOTSUPP`, `ENOTSUP` and `ENOSYS` here, which
///   is what FUSE and some SMB mounts return for an unimplemented link.
/// * `PermissionDenied`: Linux vfat/exfat implement no link operation, so the
///   VFS returns `EPERM` (mapped here). Falling back permits nothing the
///   earlier create did not: it creates the destination only in the directory
///   where the temp file was just created by this process with `create_new`.
/// * Windows raw codes `ERROR_INVALID_FUNCTION` (1) and `ERROR_NOT_SUPPORTED`
///   (50): `CreateHardLinkW` returns one of these on FAT32/exFAT. The raw codes
///   are matched directly so the check does not depend on how std classifies
///   them.
fn hard_link_unsupported(err: &std::io::Error) -> bool {
    let std_kind = matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    );
    #[cfg(windows)]
    {
        std_kind || matches!(err.raw_os_error(), Some(1 | 50))
    }
    #[cfg(not(windows))]
    {
        std_kind
    }
}

/// Create `path` with `content`, atomically refusing anything already there
/// — a file, directory or symlink, dangling included. The bytes go to a
/// sibling temp file first and `hard_link` publishes that inode at `path`:
/// the link fails with `AlreadyExists` rather than replacing or following a
/// link at the destination, and the temp file is removed on every outcome.
/// On a filesystem without hard links, see [`publish_new_file`].
async fn create_new_file(path: &Path, content: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let tmp = hrdr_llm::unique_sibling_path(path, "hrdr-tmp");
    let _guard = TempFile::new(tmp.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await?;
    file.write_all(content.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    let link = tokio::fs::hard_link(&tmp, path).await;
    publish_new_file(path, content, link).await
}

/// Publish the temp file at `path` if the hard link succeeded, or fall back to
/// [`write_new_file_at`] when the filesystem has no hard links.
///
/// The fallback's exclusive create still refuses an existing path atomically;
/// the content write that follows is not atomic, so a crash mid-write can
/// leave a partial new file — the trade the hard-link publish avoids where it
/// is available.
async fn publish_new_file(
    path: &Path,
    content: &str,
    link: std::io::Result<()>,
) -> std::io::Result<()> {
    match link {
        Ok(()) => Ok(()),
        Err(e) if hard_link_unsupported(&e) => write_new_file_at(path, content).await,
        Err(e) => Err(e),
    }
}

/// Fallback publish for filesystems without hard links (FAT32/exFAT, some
/// SMB/FUSE mounts): create the destination with `create_new(true)` — which
/// atomically refuses anything already there — and write `content` into it.
/// The content write is not atomic; a failure removes the partial file so no
/// truncated file is left behind.
async fn write_new_file_at(path: &Path, content: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    if let Err(e) = file.write_all(content.as_bytes()).await {
        drop(file);
        let _ = tokio::fs::remove_file(path).await;
        return Err(e);
    }
    if let Err(e) = file.sync_all().await {
        drop(file);
        let _ = tokio::fs::remove_file(path).await;
        return Err(e);
    }
    Ok(())
}

/// Write `content` to a sibling temp file, fsync it, apply `perms` (if any), and
/// rename it over `path`. Any error removes the temp file so a failed write
/// leaves no `.hrdr-tmp` litter behind.
async fn write_via_temp(
    path: &Path,
    content: &str,
    perms: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    // Same directory as the target, so the final `rename` is intra-filesystem
    // (hence atomic) and unique per call — two concurrent writes to the *same*
    // path must not share a temp name, or one would truncate the other's
    // in-flight file and the renames would race.
    let tmp = hrdr_llm::unique_sibling_path(path, "hrdr-tmp");

    let mut _guard = TempFile::new(tmp.clone());

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await?;
    file.write_all(content.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    if let Some(perms) = perms {
        tokio::fs::set_permissions(&tmp, perms).await?;
    }
    tokio::fs::rename(&tmp, path).await?;
    _guard.keep();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_write_preserves_mode_and_replaces_content() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        tokio::fs::write(&path, "old").await.unwrap();
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        atomic_write(&path, "new content").await.unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "new content"
        );
        let mode = tokio::fs::metadata(&path)
            .await
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o755,
            "the executable bit must survive the write"
        );
        // No temp litter is left behind.
        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        while let Some(e) = entries.next_entry().await.unwrap() {
            assert!(
                !e.file_name().to_string_lossy().contains("hrdr-tmp"),
                "temp file leaked: {:?}",
                e.file_name()
            );
        }
    }

    /// A hardlinked target keeps both names pointing at the same bytes: the
    /// in-place fallback updates the shared inode instead of renaming a fresh
    /// inode over one name (which would silently split the link).
    #[tokio::test]
    async fn atomic_write_keeps_hardlinks_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        tokio::fs::write(&a, "old").await.unwrap();
        tokio::fs::hard_link(&a, &b).await.unwrap();

        atomic_write(&a, "shared new").await.unwrap();

        assert_eq!(tokio::fs::read_to_string(&a).await.unwrap(), "shared new");
        assert_eq!(
            tokio::fs::read_to_string(&b).await.unwrap(),
            "shared new",
            "the hardlinked twin must see the update too"
        );
    }

    /// A symlinked target keeps being a symlink: the in-place fallback writes
    /// *through* the link to its destination, where a temp+rename would have
    /// replaced the link itself with a regular file and orphaned the real file.
    #[tokio::test]
    async fn atomic_write_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        tokio::fs::write(&target, "old").await.unwrap();
        if !hrdr_test_support::symlink_or_skip(&target, &link) {
            return;
        }

        atomic_write(&link, "through the link").await.unwrap();

        assert!(
            tokio::fs::symlink_metadata(&link)
                .await
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must survive the write, not be replaced by a file"
        );
        assert_eq!(
            tokio::fs::read_to_string(&target).await.unwrap(),
            "through the link",
            "the link's destination must have received the content"
        );
    }

    #[tokio::test]
    async fn atomic_write_creates_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.txt");
        atomic_write(&path, "brand new").await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "brand new");
    }

    /// The no-replace create refuses a path that exists — a regular file or a
    /// symlink (including a dangling one) — with `AlreadyExists`, leaves the
    /// existing bytes untouched, and cleans up its temp file.
    #[tokio::test]
    async fn create_new_file_refuses_an_existing_path_and_leaves_it_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exists.txt");
        std::fs::write(&path, "keep me\n").unwrap();
        let err = create_new_file(&path, "replacement\n").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me\n");
        assert!(
            !dir.path().read_dir().unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("hrdr-tmp")),
            "temp file leaked"
        );

        let target = dir.path().join("target.txt");
        std::fs::write(&target, "target bytes\n").unwrap();
        let link = dir.path().join("link.txt");
        if hrdr_test_support::symlink_or_skip(&target, &link) {
            let err = create_new_file(&link, "replacement\n").await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "target bytes\n",
                "the symlink's target must be untouched"
            );
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the symlink itself must survive"
            );

            let dangling = dir.path().join("dangling.txt");
            let vanishing = dir.path().join("vanished.txt");
            if hrdr_test_support::symlink_or_skip(&vanishing, &dangling) {
                let err = create_new_file(&dangling, "replacement\n")
                    .await
                    .unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
                assert!(
                    std::fs::symlink_metadata(&dangling)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "a dangling symlink is still an existing path"
                );
                assert!(!vanishing.exists(), "nothing was created at the target");
            }
        }
    }

    #[tokio::test]
    async fn create_new_file_creates_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.txt");
        create_new_file(&path, "brand new").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "brand new");
        assert!(
            !dir.path().read_dir().unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("hrdr-tmp")),
            "temp file leaked"
        );
    }

    /// On a filesystem without hard links (FAT32/exFAT, some SMB/FUSE mounts),
    /// publishing falls back to an exclusive create at the destination and
    /// writes the content there.
    #[tokio::test]
    async fn create_new_file_falls_back_when_hard_links_are_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        for (name, kind) in [
            ("unsupported.txt", std::io::ErrorKind::Unsupported),
            ("denied.txt", std::io::ErrorKind::PermissionDenied),
        ] {
            let path = dir.path().join(name);
            publish_new_file(&path, "fallback content\n", Err(std::io::Error::from(kind)))
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "fallback content\n"
            );
        }
    }

    /// The fallback still refuses an existing path with `AlreadyExists` and
    /// leaves it untouched — the exclusive create is atomic.
    #[tokio::test]
    async fn fallback_publish_refuses_an_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exists.txt");
        std::fs::write(&path, "keep me\n").unwrap();
        let err = publish_new_file(
            &path,
            "replacement\n",
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me\n");
    }

    /// A hard-link error that does not mean "links unsupported" propagates
    /// unchanged rather than silently trying a direct write.
    #[tokio::test]
    async fn publish_propagates_other_link_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.txt");
        let err = publish_new_file(
            &path,
            "content\n",
            Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn hard_link_unsupported_matches_windows_fat_error_codes() {
        for code in [1, 50] {
            assert!(hard_link_unsupported(&std::io::Error::from_raw_os_error(
                code
            )));
        }
    }
}
