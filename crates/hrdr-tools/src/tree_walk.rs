//! The one guarded, ignore-aware tree walker: every ignore-aware walker goes
//! through this builder.
//!
//! `ignore::WalkBuilder` opens ignore files by path and reads them line by line
//! with no bound, so a `.gitignore` or `.ignore` that is a symlink, a device, a
//! FIFO, a share or a huge file would be followed or read without limit. This
//! builder checks those files before the walker can read them. It also guards
//! the `.git` and `.jj` markers `ignore` probes (a symlink, a non-regular file,
//! an oversized `.git` file, or the `gitdir:`/`commondir`/`info/exclude` chain
//! one names) and `.git/info/exclude`, keeps a jailed walk off ancestor, global
//! and `.git/info/exclude` ignore rules, and disables global gitignore rules,
//! whose discovery reads the user's and system's git config files unbounded.

use std::io::Read;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;

use crate::{
    SandboxMode,
    SandboxPolicy,
};

/// Largest ignore file (`.gitignore`, `.ignore`, a `.git` file, `commondir` or
/// `info/exclude`) the walker will let `ignore` read; a bigger one is rejected
/// rather than parsed in full.
pub const IGNORE_FILE_MAX_BYTES: u64 = 256 * 1024;

/// The ignore file names the walker guards and reads.
const IGNORE_FILE_NAMES: [&str; 2] = [".gitignore", ".ignore"];

type EntryFilter = Arc<dyn Fn(&ignore::DirEntry) -> bool + Send + Sync>;

/// Builder for a guarded, ignore-aware [`ignore::Walk`].
pub struct TreeWalkBuilder<'a> {
    root: PathBuf,
    policy: &'a SandboxPolicy,
    hidden: Option<bool>,
    no_ignore: bool,
    standard_filters: bool,
    max_depth: Option<usize>,
    sort_by_file_path: bool,
    filter: Option<EntryFilter>,
}

impl<'a> TreeWalkBuilder<'a> {
    /// Start a walk rooted at `root` under `policy`.
    pub fn new(root: impl Into<PathBuf>, policy: &'a SandboxPolicy) -> Self {
        Self {
            root: root.into(),
            policy,
            hidden: None,
            no_ignore: false,
            standard_filters: true,
            max_depth: None,
            sort_by_file_path: false,
            filter: None,
        }
    }

    /// Hide dotfiles when `hidden` is true (the default).
    pub fn hidden(mut self, hidden: bool) -> Self {
        self.hidden = Some(hidden);
        self
    }

    /// Disable every ignore file when `no_ignore` is true.
    pub fn no_ignore(mut self, no_ignore: bool) -> Self {
        self.no_ignore = no_ignore;
        self
    }

    /// Keep `ignore`'s standard filters; `false` disables hidden and ignore
    /// handling for a walk that only needs sorted directory traversal.
    pub fn standard_filters(mut self, standard_filters: bool) -> Self {
        self.standard_filters = standard_filters;
        self
    }

    /// Limit the walk to `max_depth` levels below the root.
    pub fn max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = Some(max_depth);
        self
    }

    /// Sort each directory's entries by path.
    pub fn sort_by_file_path(mut self) -> Self {
        self.sort_by_file_path = true;
        self
    }

    /// Reject an entry the walker would otherwise yield.
    pub fn filter_entry(
        mut self,
        filter: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.filter = Some(Arc::new(filter));
        self
    }

    /// Build the walk.
    pub fn build(self) -> ignore::Walk {
        #[cfg(windows)]
        if crate::file_read::is_windows_device_path(&self.root)
            || crate::file_read::is_windows_device_path(&crate::canonicalize_nearest(&self.root))
        {
            return empty_walk();
        }
        let jail = self.policy.mode == SandboxMode::Jail;
        let read_ignore_files = self.standard_filters && !self.no_ignore;
        let ancestors_safe =
            read_ignore_files && !jail && ancestor_ignore_files_are_safe(&self.root);
        let git_rules = read_ignore_files && !jail && ancestors_safe;
        if read_ignore_files && root_has_unsafe_ignore_file(&self.root, git_rules) {
            return empty_walk();
        }

        let mut builder = ignore::WalkBuilder::new(&self.root);
        if !self.standard_filters {
            builder.standard_filters(false);
            if let Some(hidden) = self.hidden {
                builder.hidden(hidden);
            }
        } else {
            builder.hidden(self.hidden.unwrap_or(true));
            self.apply_ignore_options(&mut builder, read_ignore_files, ancestors_safe);
        }
        if let Some(max_depth) = self.max_depth {
            builder.max_depth(Some(max_depth));
        }
        if self.sort_by_file_path {
            builder.sort_by_file_path(Path::cmp);
        }

        let guard_ignore_files = read_ignore_files;
        let guard_git = git_rules;
        let extra_filter = self.filter;
        if guard_ignore_files || extra_filter.is_some() {
            builder.filter_entry(move |entry| {
                let extra_allows = extra_filter.as_ref().is_none_or(|extra| extra(entry));
                extra_allows
                    && !(guard_ignore_files
                        && entry.depth() > 0
                        && entry.file_type().is_some_and(|t| t.is_dir())
                        && dir_has_unsafe_ignore_file(entry.path(), guard_git))
            });
        }
        builder.build()
    }

    fn apply_ignore_options(
        &self,
        builder: &mut ignore::WalkBuilder,
        read_ignore_files: bool,
        ancestors_safe: bool,
    ) {
        let jail = self.policy.mode == SandboxMode::Jail;
        if jail {
            // Jail reads no ancestor, global or `.git/info/exclude` rules. The
            // built-in git-ignore path still probes parent directories whenever
            // `git_ignore` is on, so jail applies `.gitignore`/`.ignore` as
            // custom ignore names: they are read per directory, and no ancestor
            // is visited.
            builder.require_git(false);
            builder.git_exclude(false);
            builder.git_global(false);
            builder.parents(false);
            if read_ignore_files {
                builder.ignore(false).git_ignore(false);
                for name in IGNORE_FILE_NAMES {
                    builder.add_custom_ignore_filename(name);
                }
            } else {
                builder.ignore(false).git_ignore(false);
            }
            return;
        }

        if !read_ignore_files {
            builder
                .ignore(false)
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false)
                .parents(false);
            return;
        }

        if !ancestors_safe {
            // `ignore` probes parent directories whenever `git_ignore` or
            // `git_exclude` is on, even with `parents(false)`, so a walk whose
            // ancestor ignore files failed the guard must turn those off too
            // and apply the in-tree files as custom names instead.
            builder
                .ignore(false)
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false)
                .parents(false);
            for name in IGNORE_FILE_NAMES {
                builder.add_custom_ignore_filename(name);
            }
            return;
        }

        // Global gitignore discovery reads the user's and the system's git
        // config files unbounded and follows symlinks before naming the ignore
        // file, so it is disabled; in-tree `.gitignore`/`.ignore` and
        // `.git/info/exclude` rules stay on.
        builder
            .ignore(true)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .parents(true);
    }
}

/// A walk that yields nothing, with every filter disabled: `WalkBuilder::empty()`
/// would otherwise default `git_global: true` and read the global git config and
/// `core.excludesfile` even in jail.
fn empty_walk() -> ignore::Walk {
    ignore::WalkBuilder::empty().standard_filters(false).build()
}

/// Whether `path` names an ignore file the walker must not let `ignore` open:
/// a symlink, anything but a regular file, a device/share path, or a file over
/// [`IGNORE_FILE_MAX_BYTES`].
fn ignore_file_is_unsafe(path: &Path) -> bool {
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(path) {
        return true;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let file_type = meta.file_type();
            file_type.is_symlink() || !file_type.is_file() || meta.len() > IGNORE_FILE_MAX_BYTES
        }
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Open a small ignore-format file without following a link in its last
/// component (and non-blocking on Unix, so a swapped FIFO cannot hang).
fn open_ignore_file_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW);
        opts.open(path)
    }
    #[cfg(windows)]
    {
        crate::paths::open_read_options_no_follow().open(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        // Unguarded fallback: no current target builds `hrdr-tools` here, so
        // the no-follow, non-blocking open has no implementation on this arm.
        std::fs::File::open(path)
    }
}

/// The first line of a non-symlink regular file at most
/// [`IGNORE_FILE_MAX_BYTES`] long, without following a link and bounded to the
/// cap; `Err(())` means the file may not safely be read, `Ok(None)` that it is
/// empty.
fn read_first_line_bounded(path: &Path) -> Result<Option<String>, ()> {
    let mut file = open_ignore_file_no_follow(path).map_err(|_| ())?;
    let meta = file.metadata().map_err(|_| ())?;
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_file() || meta.len() > IGNORE_FILE_MAX_BYTES {
        return Err(());
    }
    let mut bytes = Vec::new();
    std::io::Read::take(&mut file, IGNORE_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > IGNORE_FILE_MAX_BYTES {
        return Err(());
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    let newline = bytes.iter().position(|&b| b == b'\n');
    let mut line = &bytes[..newline.unwrap_or(bytes.len())];
    if newline.is_some() && line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    let line = std::str::from_utf8(line).map_err(|_| ())?;
    Ok(Some(line.to_string()))
}

/// Whether `path` exists and is not a non-symlink directory; a missing path is
/// safe because `ignore` reads nothing through it.
fn path_is_unsafe_directory(path: &Path) -> bool {
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(path) {
        return true;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let file_type = meta.file_type();
            file_type.is_symlink() || !file_type.is_dir()
        }
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Resolve a path from a git pointer file the way the OS opens it: relative
/// paths resolve against the process working directory.
fn resolve_pointer_path(path: PathBuf) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

/// Whether a git directory's `info` or `info/exclude` is unsafe to read.
fn git_info_exclude_is_unsafe(git_dir: &Path) -> bool {
    let info = git_dir.join("info");
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(&info) {
        return true;
    }
    match std::fs::symlink_metadata(&info) {
        Ok(meta) => {
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                return true;
            }
            if !file_type.is_dir() {
                return false;
            }
        }
        Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
    }
    ignore_file_is_unsafe(&info.join("exclude"))
}

/// Whether the `gitdir:` target, `commondir` and `info/exclude` a `.git` file
/// points at are unsafe to read.
fn git_file_exclude_is_unsafe(dot_git: &Path) -> bool {
    let line = match read_first_line_bounded(dot_git) {
        Ok(Some(line)) => line,
        Ok(None) => return false,
        Err(()) => return true,
    };
    let Some(gitdir) = line.strip_prefix("gitdir: ") else {
        // A bounded `.git` file without the pointer prefix makes `ignore` read
        // nothing further.
        return false;
    };
    let Some(real_git_dir) = resolve_pointer_path(PathBuf::from(gitdir)) else {
        return true;
    };
    if path_is_unsafe_directory(&real_git_dir) {
        return true;
    }
    let commondir = real_git_dir.join("commondir");
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(&commondir) {
        return true;
    }
    let meta = match std::fs::symlink_metadata(&commondir) {
        Ok(meta) => meta,
        Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_file() || meta.len() > IGNORE_FILE_MAX_BYTES {
        return true;
    }
    let line = match read_first_line_bounded(&commondir) {
        Ok(Some(line)) => line,
        Ok(None) => return false,
        Err(()) => return true,
    };
    let common = if line.starts_with('.') {
        real_git_dir.join(line)
    } else {
        PathBuf::from(line)
    };
    let Some(common) = resolve_pointer_path(common) else {
        return true;
    };
    if path_is_unsafe_directory(&common) {
        return true;
    }
    git_info_exclude_is_unsafe(&common)
}

/// Whether `dir`'s `.git` or `.jj` marker, or the git exclude files `ignore`
/// would open through `.git` (`.git/info/exclude`, a `.git` file's
/// `gitdir:`/`commondir`), are unsafe.
fn git_metadata_is_unsafe(dir: &Path) -> bool {
    // `ignore` probes `.jj` as a repository marker when git rules are active
    // outside jail; check it before the `.git` NotFound early return.
    let dot_jj = dir.join(".jj");
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(&dot_jj) {
        return true;
    }
    match std::fs::symlink_metadata(&dot_jj) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return true,
        Err(_) => {}
    }
    let dot_git = dir.join(".git");
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(&dot_git) {
        return true;
    }
    let meta = match std::fs::symlink_metadata(&dot_git) {
        Ok(meta) => meta,
        Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return true;
    }
    if file_type.is_dir() {
        return git_info_exclude_is_unsafe(&dot_git);
    }
    if file_type.is_file() {
        if meta.len() > IGNORE_FILE_MAX_BYTES {
            return true;
        }
        return git_file_exclude_is_unsafe(&dot_git);
    }
    true
}

/// Whether `dir` holds an ignore file the walker must reject before entering
/// it; `check_git` also guards the `.git` marker and its exclude files.
fn dir_has_unsafe_ignore_file(dir: &Path, check_git: bool) -> bool {
    IGNORE_FILE_NAMES
        .iter()
        .any(|name| ignore_file_is_unsafe(&dir.join(name)))
        || (check_git && git_metadata_is_unsafe(dir))
}

fn root_has_unsafe_ignore_file(root: &Path, check_git: bool) -> bool {
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(root) {
        return true;
    }
    let is_dir = std::fs::metadata(root).is_ok_and(|meta| meta.is_dir());
    is_dir && dir_has_unsafe_ignore_file(root, check_git)
}

/// Whether every ancestor of `root` has only safe ignore files; `ignore` reads
/// ancestor ignore files and `.git` markers when parent rules are enabled.
fn ancestor_ignore_files_are_safe(root: &Path) -> bool {
    let base = crate::canonicalize_nearest(root);
    base.ancestors()
        .skip(1)
        .all(|dir| !dir_has_unsafe_ignore_file(dir, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxPolicy;

    fn policy(mode: SandboxMode) -> SandboxPolicy {
        SandboxPolicy {
            mode,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: Vec::new(),
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        }
    }

    fn walked(root: &Path, policy: &SandboxPolicy) -> Vec<PathBuf> {
        TreeWalkBuilder::new(root, policy)
            .hidden(false)
            .build()
            .flatten()
            .map(|entry| entry.into_path())
            .collect()
    }

    #[test]
    fn a_directory_with_a_symlinked_ignore_file_is_rejected() {
        for name in IGNORE_FILE_NAMES {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let sub = root.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(root.join("kept.txt"), "kept").unwrap();
            std::fs::write(sub.join("visible.txt"), "visible").unwrap();
            let target = dir.path().join("outside-ignore");
            std::fs::write(&target, "visible.txt\n").unwrap();
            if !hrdr_test_support::symlink_or_skip(&target, &sub.join(name)) {
                continue;
            }
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.iter().any(|p| p.ends_with("kept.txt")),
                "a safe sibling must still be yielded, got {entries:?}"
            );
            assert!(
                entries.iter().all(|p| !p.starts_with(&sub)),
                "{name} symlink must reject its directory, got {entries:?}"
            );
        }
    }

    #[test]
    fn a_directory_with_an_oversized_ignore_file_is_rejected() {
        for name in IGNORE_FILE_NAMES {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let sub = root.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(root.join("kept.txt"), "kept").unwrap();
            std::fs::write(sub.join("visible.txt"), "visible").unwrap();
            let mut big = b"visible.txt\n".to_vec();
            big.resize(IGNORE_FILE_MAX_BYTES as usize + 1, b'\n');
            std::fs::write(sub.join(name), big).unwrap();
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.iter().any(|p| p.ends_with("kept.txt")),
                "a safe sibling must still be yielded, got {entries:?}"
            );
            assert!(
                entries.iter().all(|p| !p.starts_with(&sub)),
                "{name} over the cap must reject its directory, got {entries:?}"
            );
        }
    }

    #[test]
    fn a_directory_with_a_non_regular_ignore_file_is_rejected() {
        for name in IGNORE_FILE_NAMES {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let sub = root.join("sub");
            std::fs::create_dir_all(sub.join(name)).unwrap();
            std::fs::write(root.join("kept.txt"), "kept").unwrap();
            std::fs::write(sub.join("visible.txt"), "visible").unwrap();
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.iter().any(|p| p.ends_with("kept.txt")),
                "a safe sibling must still be yielded, got {entries:?}"
            );
            assert!(
                entries.iter().all(|p| !p.starts_with(&sub)),
                "a directory named {name} must reject its directory, got {entries:?}"
            );
        }
    }

    #[test]
    fn a_root_with_an_oversized_ignore_file_walks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("visible.txt"), "visible").unwrap();
        let mut big = b"visible.txt\n".to_vec();
        big.resize(IGNORE_FILE_MAX_BYTES as usize + 1, b'\n');
        std::fs::write(dir.path().join(".gitignore"), big).unwrap();
        let entries = walked(dir.path(), &policy(SandboxMode::None));
        assert!(entries.is_empty(), "{entries:?}");
    }

    #[test]
    fn a_jail_walk_applies_gitignore_without_a_git_repository_and_an_unconfined_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "ignored").unwrap();
        std::fs::write(dir.path().join("kept.txt"), "kept").unwrap();

        let jailed = walked(dir.path(), &policy(SandboxMode::Jail));
        assert!(
            !jailed.iter().any(|p| p.ends_with("ignored.txt")),
            "jail applies .gitignore without .git: {jailed:?}"
        );
        assert!(jailed.iter().any(|p| p.ends_with("kept.txt")), "{jailed:?}");

        let unconfined = walked(dir.path(), &policy(SandboxMode::None));
        assert!(
            unconfined.iter().any(|p| p.ends_with("ignored.txt")),
            "outside a git repository .gitignore waits for .git: {unconfined:?}"
        );
    }

    #[test]
    fn a_jail_walk_ignores_git_info_exclude() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
        std::fs::write(dir.path().join(".git/info/exclude"), "excluded.txt\n").unwrap();
        std::fs::write(dir.path().join("excluded.txt"), "excluded").unwrap();
        std::fs::write(dir.path().join("kept.txt"), "kept").unwrap();

        let jailed = walked(dir.path(), &policy(SandboxMode::Jail));
        assert!(
            jailed.iter().any(|p| p.ends_with("excluded.txt")),
            "jail does not read .git/info/exclude: {jailed:?}"
        );

        let unconfined = walked(dir.path(), &policy(SandboxMode::None));
        assert!(
            !unconfined.iter().any(|p| p.ends_with("excluded.txt")),
            "outside jail .git/info/exclude applies: {unconfined:?}"
        );
    }

    #[test]
    fn jail_ignores_parent_ignore_rules_and_unconfined_applies_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("child");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "ignored").unwrap();
        std::fs::write(root.join("kept.txt"), "kept").unwrap();

        let jailed = walked(&root, &policy(SandboxMode::Jail));
        assert!(
            jailed.iter().any(|p| p.ends_with("ignored.txt")),
            "jail applies no parent ignore rules: {jailed:?}"
        );

        let unconfined = walked(&root, &policy(SandboxMode::None));
        assert!(
            !unconfined.iter().any(|p| p.ends_with("ignored.txt")),
            "outside jail a safe parent .gitignore applies: {unconfined:?}"
        );
    }

    #[test]
    fn an_unsafe_ancestor_ignore_file_fails_the_parent_check() {
        let dir = tempfile::tempdir().unwrap();
        let safe_root = dir.path().join("safe/child");
        std::fs::create_dir_all(&safe_root).unwrap();
        assert!(ancestor_ignore_files_are_safe(&safe_root));

        let unsafe_root = dir.path().join("unsafe/child");
        std::fs::create_dir_all(&unsafe_root).unwrap();
        let target = dir.path().join("outside-ignore");
        std::fs::write(&target, "ignored.txt\n").unwrap();
        if !hrdr_test_support::symlink_or_skip(&target, &dir.path().join("unsafe/.gitignore")) {
            return;
        }
        assert!(
            !ancestor_ignore_files_are_safe(&unsafe_root),
            "a symlinked ancestor ignore file must fail the check"
        );
    }

    #[test]
    fn an_unsafe_ancestor_ignore_file_is_not_read_outside_jail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("parent/child");
        std::fs::create_dir_all(&root).unwrap();
        // A `.git` marker makes `ignore` treat the ancestor as a repository, so
        // an unguarded walk would follow the symlinked ancestor `.gitignore`.
        std::fs::create_dir(dir.path().join("parent/.git")).unwrap();
        std::fs::write(root.join("ignored.txt"), "kept visible").unwrap();
        let target = dir.path().join("outside-ignore");
        std::fs::write(&target, "ignored.txt\n").unwrap();
        if !hrdr_test_support::symlink_or_skip(&target, &dir.path().join("parent/.gitignore")) {
            return;
        }
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.iter().any(|p| p.ends_with("ignored.txt")),
            "an unsafe ancestor ignore file must not apply: {entries:?}"
        );
    }

    #[test]
    fn an_unsafe_git_marker_is_rejected_outside_jail() {
        // A nested symlinked `.git` must reject its directory.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("kept.txt"), "kept").unwrap();
        std::fs::write(sub.join("visible.txt"), "visible").unwrap();
        let outside = dir.path().join("outside-git");
        std::fs::create_dir(&outside).unwrap();
        if hrdr_test_support::symlink_or_skip(&outside, &sub.join(".git")) {
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.iter().any(|p| p.ends_with("kept.txt")),
                "a safe sibling must still be yielded, got {entries:?}"
            );
            assert!(
                entries.iter().all(|p| !p.starts_with(&sub)),
                "a symlinked .git must reject its directory, got {entries:?}"
            );
        }

        // A root symlinked `.git` must reject the whole walk.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        let outside = dir.path().join("outside-git");
        std::fs::create_dir(&outside).unwrap();
        if hrdr_test_support::symlink_or_skip(&outside, &root.join(".git")) {
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.is_empty(),
                "a symlinked root .git must walk nothing, got {entries:?}"
            );
        }

        // A `.git` file over the cap must reject its directory.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("kept.txt"), "kept").unwrap();
        std::fs::write(sub.join("visible.txt"), "visible").unwrap();
        let mut big = b"gitdir: /nowhere\n".to_vec();
        big.resize(IGNORE_FILE_MAX_BYTES as usize + 1, b'\n');
        std::fs::write(sub.join(".git"), big).unwrap();
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.iter().any(|p| p.ends_with("kept.txt")),
            "a safe sibling must still be yielded, got {entries:?}"
        );
        assert!(
            entries.iter().all(|p| !p.starts_with(&sub)),
            "an oversized .git file must reject its directory, got {entries:?}"
        );
    }

    #[test]
    fn an_unsafe_jj_marker_is_rejected_outside_jail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let outside = dir.path().join("outside-jj");
        std::fs::create_dir(&outside).unwrap();
        if !hrdr_test_support::symlink_or_skip(&outside, &root.join(".jj")) {
            return;
        }
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.is_empty(),
            "a symlinked .jj must reject the root, got {entries:?}"
        );
    }

    #[test]
    fn an_unsafe_gitdir_chain_is_rejected_outside_jail() {
        // A `.git` file pointing at a `gitdir:` whose `commondir` leads to a
        // symlinked `info/exclude` must reject the root.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let gitdir = dir.path().join("real-gitdir");
        let common = dir.path().join("real-common");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(common.join("info")).unwrap();
        std::fs::write(gitdir.join("commondir"), "../real-common\n").unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let target = dir.path().join("outside-exclude");
        std::fs::write(&target, "visible.txt\n").unwrap();
        if hrdr_test_support::symlink_or_skip(&target, &common.join("info/exclude")) {
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.is_empty(),
                "a symlinked info/exclude behind gitdir:/commondir must reject the root, got {entries:?}"
            );
        }

        // The same chain leading to an oversized `info/exclude`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let gitdir = dir.path().join("real-gitdir");
        let common = dir.path().join("real-common");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(common.join("info")).unwrap();
        std::fs::write(gitdir.join("commondir"), "../real-common\n").unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let mut big = b"visible.txt\n".to_vec();
        big.resize(IGNORE_FILE_MAX_BYTES as usize + 1, b'\n');
        std::fs::write(common.join("info/exclude"), big).unwrap();
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.is_empty(),
            "an oversized info/exclude behind gitdir:/commondir must reject the root, got {entries:?}"
        );
    }

    #[test]
    fn an_unsafe_git_info_exclude_is_rejected_outside_jail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let target = dir.path().join("outside-exclude");
        std::fs::write(&target, "visible.txt\n").unwrap();
        if hrdr_test_support::symlink_or_skip(&target, &root.join(".git/info/exclude")) {
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.is_empty(),
                "a symlinked .git/info/exclude must reject the root, got {entries:?}"
            );
        }

        // An oversized `.git/info/exclude`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let mut big = b"visible.txt\n".to_vec();
        big.resize(IGNORE_FILE_MAX_BYTES as usize + 1, b'\n');
        std::fs::write(root.join(".git/info/exclude"), big).unwrap();
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.is_empty(),
            "an oversized .git/info/exclude must reject the root, got {entries:?}"
        );

        // A non-regular `.git/info/exclude`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git/info/exclude")).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let entries = walked(&root, &policy(SandboxMode::None));
        assert!(
            entries.is_empty(),
            "a non-regular .git/info/exclude must reject the root, got {entries:?}"
        );

        // A symlinked `.git/info`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        let outside_info = dir.path().join("outside-info");
        std::fs::create_dir(&outside_info).unwrap();
        if hrdr_test_support::symlink_or_skip(&outside_info, &root.join(".git/info")) {
            let entries = walked(&root, &policy(SandboxMode::None));
            assert!(
                entries.is_empty(),
                "a symlinked .git/info must reject the root, got {entries:?}"
            );
        }
    }
}
