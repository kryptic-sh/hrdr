//! Path helpers shared across hrdr's on-disk state (sessions, per-project
//! memory): all of them partition by working directory using the same slug, so
//! they must agree on how it's computed. Plus the one display helper —
//! [`display_dir`] — that both the agent (command sources) and the frontends
//! (chrome, pickers) render paths with, so they never disagree about where a
//! `~` goes. Also [`in_git_repo`], whether a working directory is inside a git
//! repo.

use std::borrow::Cow;
use std::path::Path;

/// The shared flattening core behind every slug: trim, keep only alphanumerics
/// (everything else becomes `-`), collapse runs of separators, and lowercase.
/// `cwd_slug` and the sub-agent transcript ids both need the same
/// "a label becomes a safe file-name component" step, and both must agree on it.
pub(crate) fn flatten_slug(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

/// Slug for a working directory — the per-cwd subdirectory name. The full path
/// is flattened (e.g. `/home/me/Projects/foo` → `home-me-projects-foo`), and
/// the first `CWD_SLUG_HASH_HEX_CHARS` hex digits of the SHA-256 of the
/// normalized path (`normalize_cwd`) are appended, so distinct paths that
/// flatten alike (`foo-bar` vs `foo_bar`) still get distinct folders. A slug
/// longer than `CWD_SLUG_MAX_BYTES` is cut to fit — see `readable_prefix` — so
/// a long cwd cannot overflow a filesystem's per-component name limit. SHA-256
/// rather than `std`'s `DefaultHasher`, whose algorithm is unspecified and may
/// change between Rust releases: the slug names folders on disk, so it has to
/// stay the same across toolchains.
pub fn cwd_slug(cwd: &str) -> String {
    cwd_slug_with(cwd, cfg!(windows))
}

/// [`cwd_slug`] for a cwd spelled in another platform's style: `windows`
/// selects whether the path is lowercased before hashing, rather than taking
/// this machine's style. A hub computing a slug for a cwd that belongs to
/// another node passes that node's style.
pub fn cwd_slug_with(cwd: &str, windows: bool) -> String {
    slug_of_normalized(&normalize_cwd(cwd, windows))
}

/// Hex digits of the cwd's SHA-256 kept in [`cwd_slug`]'s suffix: as wide as
/// the `u64` hash it replaced, so slugs keep their length, and plenty to keep
/// apart the few paths on one machine that flatten to the same readable prefix.
pub(crate) const CWD_SLUG_HASH_HEX_CHARS: usize = 16;

/// Longest per-cwd slug, in bytes — the folder name [`cwd_slug`] makes under
/// the sessions root and the project-memory directory. The filesystem allows
/// `NAME_MAX` (255) bytes per component, and a Windows path has its own total
/// length limit; this stays well under both and counts bytes, not characters,
/// since that is what the filesystem caps.
pub(crate) const CWD_SLUG_MAX_BYTES: usize = 120;

// `readable_prefix` subtracts the suffix and its dash from the cap, so the
// cap has to leave room for them.
const _: () = assert!(CWD_SLUG_MAX_BYTES > CWD_SLUG_HASH_HEX_CHARS + 1);

/// [`cwd_slug`] over a cwd [`normalize_cwd`] has already normalized.
fn slug_of_normalized(cwd: &str) -> String {
    let s = flatten_slug(cwd);
    let digest = hrdr_llm::sha256_hex(cwd.as_bytes());
    let suffix = &digest[..CWD_SLUG_HASH_HEX_CHARS];
    if s.is_empty() {
        return format!("root-{suffix}");
    }
    format!("{}-{suffix}", readable_prefix(&s))
}

/// The readable part of [`cwd_slug`]: `s` whole when the slug fits
/// [`CWD_SLUG_MAX_BYTES`] (so an ordinary cwd keeps its name byte for byte),
/// else as much of it as fits beside the `-<hash>` suffix, cut on a character
/// boundary and stripped of a trailing dash. The suffix hashes the full path,
/// so two long cwds sharing the prefix still get distinct slugs.
fn readable_prefix(s: &str) -> &str {
    let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
    if s.len() <= room {
        return s;
    }
    let end = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&end| end <= room)
        .last()
        .unwrap_or(0);
    s[..end].trim_end_matches('-')
}

/// The form of `cwd` that [`cwd_slug`] hashes. On Windows (`windows`) the whole
/// path is lowercased: NTFS and FAT compare names case-insensitively by
/// default, and the working directory keeps whatever case the shell was given
/// (the drive letter at least, and every component in shells that don't
/// correct it), so one directory would otherwise get a folder per spelling.
/// Elsewhere the path is used as is, since a case-sensitive filesystem can hold
/// two directories that differ only in case. A parameter rather than a
/// `cfg!(windows)` inside, so both sides are tested on every platform.
fn normalize_cwd(cwd: &str, windows: bool) -> Cow<'_, str> {
    if windows {
        Cow::Owned(cwd.to_lowercase())
    } else {
        Cow::Borrowed(cwd)
    }
}

/// Display form of `dir`, with the home directory collapsed to `~`.
pub fn display_dir(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    match crate::agents_dir::home_dir() {
        Some(home) => collapse_home(&s, &home.to_string_lossy()),
        None => s.into_owned(),
    }
}

/// Display form of `dir`, collapsing home before applying the chosen separators.
pub fn display_dir_with_style(dir: &Path, unix_style_paths: bool) -> String {
    hrdr_tools::display_path(Path::new(&display_dir(dir)), unix_style_paths)
}

/// Render a discovery source only when discovery supplied its raw path.
pub fn display_discovery_source(
    label: &str,
    path: Option<&Path>,
    unix_style_paths: bool,
) -> String {
    path.map_or_else(
        || label.to_string(),
        |path| display_dir_with_style(path, unix_style_paths),
    )
}

/// Collapse `home` at a path boundary in `path` to `~`. A prefix match alone
/// isn't enough: `home = /home/mx` would strip the `/home/mx` off
/// `/home/mxaddict/proj` too, collapsing it to the bogus `~addict/proj`. Only
/// collapse when the match lands on a path boundary — the prefix is the whole
/// string, or the next char is a separator. Pure, so it's testable without
/// touching the process-wide `HOME`.
fn collapse_home(path: &str, home: &str) -> String {
    if !home.is_empty()
        && let Some(rest) = path.strip_prefix(home)
        && (rest.is_empty() || rest.starts_with(std::path::is_separator))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Whether `cwd` (or an ancestor) is inside a git repo. `.git` may be a
/// directory (normal) or a regular file (worktrees/submodules); never followed
/// through a symlink, which could point at a share or a device.
pub fn in_git_repo(cwd: &std::path::Path) -> bool {
    cwd.ancestors().any(|d| {
        std::fs::symlink_metadata(d.join(".git")).is_ok_and(|meta| {
            let file_type = meta.file_type();
            !file_type.is_symlink() && (file_type.is_dir() || file_type.is_file())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The pinned suffixes are the first `CWD_SLUG_HASH_HEX_CHARS` hex digits of
    // `printf '%s' '<normalized cwd>' | sha256sum`, computed outside hrdr, so a
    // change to the hash or the normalization fails here instead of silently
    // moving every session folder and per-project memory.

    #[test]
    fn cwd_slug_is_the_flattened_path_plus_a_pinned_sha256_prefix() {
        assert_eq!(
            cwd_slug("/home/me/projects/foo"),
            "home-me-projects-foo-8fd8c9c49ce10370"
        );
    }

    #[test]
    fn a_windows_cwd_is_case_folded_before_it_is_hashed() {
        let normalized = normalize_cwd(r"C:\Users\Me\Proj", true);
        assert_eq!(normalized, r"c:\users\me\proj");
        assert_eq!(
            slug_of_normalized(&normalized),
            "c-users-me-proj-c798652c0c5c2beb"
        );
    }

    #[test]
    fn a_non_windows_cwd_is_hashed_as_is() {
        assert_eq!(normalize_cwd("/Home/Me", false), "/Home/Me");
    }

    #[test]
    fn cwd_slug_with_uses_the_platform_style_it_is_given() {
        // Windows: a drive-letter path with backslashes folds to lower case
        // before hashing, so either case spelling gives the pinned slug.
        assert_eq!(
            cwd_slug_with(r"C:\Users\Me\Proj", true),
            "c-users-me-proj-c798652c0c5c2beb"
        );
        assert_eq!(
            cwd_slug_with(r"c:\users\me\proj", true),
            "c-users-me-proj-c798652c0c5c2beb"
        );
        // Unix: the same spelling is hashed as written, so it keeps its case
        // in the hash and differs from the folded slug.
        assert_eq!(
            cwd_slug_with(r"C:\Users\Me\Proj", false),
            "c-users-me-proj-2eaf83d438752acd"
        );
        assert_ne!(
            cwd_slug_with(r"C:\Users\Me\Proj", false),
            cwd_slug_with(r"C:\Users\Me\Proj", true)
        );
        // A Unix path keeps the pinned Unix slug under the Unix style, and
        // folds under the Windows style like any other Windows spelling.
        assert_eq!(
            cwd_slug_with("/home/me/projects/foo", false),
            "home-me-projects-foo-8fd8c9c49ce10370"
        );
        assert_eq!(
            cwd_slug_with("/Home/Me/Proj", false),
            "home-me-proj-da09823e2e9ded66"
        );
        assert_eq!(
            cwd_slug_with("/Home/Me/Proj", true),
            "home-me-proj-4c3b4937ddaa21c3"
        );
    }

    #[test]
    fn one_windows_project_spelled_in_two_cases_gets_one_slug() {
        let slug = |cwd| slug_of_normalized(&normalize_cwd(cwd, true));
        assert_eq!(slug(r"C:\Users\Me\Proj"), slug(r"c:\users\me\proj"));
        assert_eq!(slug(r"C:\Proj"), slug(r"c:\Proj"));
        // Case-sensitive filesystems keep directories that differ only in case
        // apart.
        let unix = |cwd| slug_of_normalized(&normalize_cwd(cwd, false));
        assert_ne!(unix("/work/Proj"), unix("/work/proj"));
    }

    // Home-boundary cases exercise the pure core without process-wide env mutation.

    #[test]
    fn explicit_style_collapses_home_before_rendering_and_preserves_identity() {
        let home = crate::agents_dir::home_dir().expect("sandbox home");
        let child = home.join("nested").join("child");
        let sibling = home.with_file_name(format!(
            "{}-other",
            home.file_name().unwrap().to_string_lossy()
        ));
        let raw = child.to_string_lossy().into_owned();
        let slug = cwd_slug(&raw);
        for style in [false, true] {
            assert_eq!(display_dir_with_style(&home, style), "~");
            let expected = if cfg!(windows) && !style {
                r"~\nested\child"
            } else {
                "~/nested/child"
            };
            assert_eq!(display_dir_with_style(&child, style), expected);
            let sibling_expected = if cfg!(windows) && style {
                sibling.to_string_lossy().replace('\\', "/")
            } else {
                sibling.to_string_lossy().into_owned()
            };
            assert_eq!(display_dir_with_style(&sibling, style), sibling_expected);
            assert_eq!(child.to_string_lossy(), raw);
            assert_eq!(cwd_slug(&raw), slug);
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_style_preserves_unix_literal_backslashes() {
        let home = crate::agents_dir::home_dir().expect("sandbox home");
        let sibling = format!("{}\\literal", home.display());
        for style in [false, true] {
            assert_eq!(display_dir_with_style(Path::new(&sibling), style), sibling);
            assert_eq!(
                display_dir_with_style(&home.join(r"literal\name"), style),
                r"~/literal\name"
            );
        }
    }

    #[test]
    fn empty_home_does_not_collapse() {
        assert_eq!(collapse_home("/proj", ""), "/proj");
        assert_eq!(collapse_home("", ""), "");
    }

    #[cfg(windows)]
    #[test]
    fn windows_home_collapses_without_changing_suffix_separators() {
        let home = r"C:\Users\mx";
        assert_eq!(collapse_home(home, home), "~");
        assert_eq!(collapse_home(r"C:\Users\mx\proj", home), r"~\proj");
        assert_eq!(collapse_home(r"C:\Users\mx/proj\src", home), r"~/proj\src");
        assert_eq!(
            collapse_home(r"C:\Users\mxaddict\proj", home),
            r"C:\Users\mxaddict\proj"
        );
    }

    #[cfg(windows)]
    #[test]
    fn display_dir_uses_sandboxed_userprofile_without_home() {
        let home = std::env::var_os("HOME");
        let profile = std::env::var_os("USERPROFILE");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "paths::tests::display_dir_userprofile_child",
                "--ignored",
                "--nocapture",
            ])
            .env(hrdr_test_support::WINDOWS_USERPROFILE_CHILD_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "child failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("USERPROFILE fallback assertions completed"));
        assert_eq!(std::env::var_os("HOME"), home);
        assert_eq!(std::env::var_os("USERPROFILE"), profile);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run by display_dir_uses_sandboxed_userprofile_without_home in a private process"]
    fn display_dir_userprofile_child() {
        let root = hrdr_test_support::sandbox_root();
        assert_eq!(
            root,
            std::env::temp_dir().join(format!("hrdr-test-sandbox-{}", std::process::id()))
        );
        let home = root.join("home");
        assert!(std::env::var_os("HOME").is_none());
        assert!(std::env::var_os(hrdr_test_support::WINDOWS_USERPROFILE_CHILD_ENV).is_none());
        assert_eq!(
            std::env::var_os("USERPROFILE").as_deref(),
            Some(home.as_os_str())
        );
        for (var, dir) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "runtime"),
        ] {
            let expected = root.join(dir);
            assert_eq!(std::env::var_os(var).as_deref(), Some(expected.as_os_str()));
            assert!(expected.is_dir());
            hrdr_test_support::assert_sandboxed(&expected);
        }
        assert!(home.is_dir());
        assert_eq!(display_dir(&home.join("child")), r"~\child");
        let sibling = root.join("home-other").join("child");
        assert_eq!(display_dir(&sibling), sibling.to_string_lossy());
        println!("USERPROFILE fallback assertions completed");
    }

    #[cfg(unix)]
    #[test]
    fn unix_literal_backslash_is_not_a_home_boundary() {
        assert_eq!(
            collapse_home(r"/home/mx\proj", "/home/mx"),
            r"/home/mx\proj"
        );
    }

    #[test]
    fn display_dir_collapses_home_at_a_path_boundary() {
        assert_eq!(collapse_home("/home/mx", "/home/mx"), "~");
        assert_eq!(collapse_home("/home/mx/proj", "/home/mx"), "~/proj");
    }

    /// Regression: a bare prefix match turned `/home/mxaddict/proj` (a sibling
    /// directory that merely starts with the same characters as HOME) into
    /// the bogus `~addict/proj` — `mx` is not a path component of
    /// `mxaddict`, so it must not collapse at all.
    #[test]
    fn display_dir_does_not_collapse_a_sibling_directory_sharing_a_prefix() {
        assert_eq!(
            collapse_home("/home/mxaddict/proj", "/home/mx"),
            "/home/mxaddict/proj"
        );
    }

    // ---- cwd_slug ----

    #[test]
    fn cwd_slug_sanitizes_path() {
        assert!(cwd_slug("/home/me/projects/foo").starts_with("home-me-projects-foo-"));
        assert!(cwd_slug("/").starts_with("root-"));
        assert!(cwd_slug("  ").starts_with("root-"));
        // Consecutive separators collapse to a single dash.
        assert!(cwd_slug("a//b").starts_with("a-b-"));
    }

    #[test]
    fn cwd_slug_distinguishes_colliding_paths() {
        // Paths that would map to the same slug without the hash suffix
        // must produce different slugs.
        let a = cwd_slug("/work/foo-bar");
        let b = cwd_slug("/work/foo_bar");
        assert_ne!(a, b, "colliding paths must produce distinct slugs");
        assert!(a.starts_with("work-foo-bar-"));
        assert!(b.starts_with("work-foo-bar-"));
    }

    /// A long cwd's slug keeps a readable prefix and the full hash suffix
    /// within the component byte cap instead of overflowing the filesystem's
    /// name limit.
    #[test]
    fn a_long_cwd_slug_stays_within_the_component_byte_cap() {
        // A 437-char cwd of seven 56-char components, the shape reproduced on
        // Linux as ENAMETOOLONG during autosave.
        let components = vec!["project-".repeat(7); 7].join("/");
        let cwd = format!("/{}/{}", "w".repeat(37), components);
        assert_eq!(cwd.len(), 437);
        let slug = cwd_slug(&cwd);
        assert!(
            slug.len() <= CWD_SLUG_MAX_BYTES,
            "slug is {} bytes: {slug}",
            slug.len()
        );
        let digest = hrdr_llm::sha256_hex(cwd.as_bytes());
        assert!(slug.ends_with(&format!("-{}", &digest[..CWD_SLUG_HASH_HEX_CHARS])));
        assert!(slug.starts_with("w"));
        // The cap holds in the Windows style too, and two case spellings of
        // one long path still agree there.
        let windows = format!(r"C:\{}", components.replace('/', r"\"));
        assert!(cwd_slug_with(&windows, true).len() <= CWD_SLUG_MAX_BYTES);
        assert_eq!(
            cwd_slug_with(&windows, true),
            cwd_slug_with(&windows.to_uppercase(), true)
        );
    }

    /// Two long cwds that flatten to the same readable prefix still get
    /// distinct slugs: the suffix hashes the full path, not the truncated
    /// prefix.
    #[test]
    fn two_long_cwds_get_distinct_slugs() {
        let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
        let shared = "a".repeat(room);
        let a = format!("/{shared}/one");
        let b = format!("/{shared}/two");
        let a_slug = cwd_slug(&a);
        let b_slug = cwd_slug(&b);
        let prefix = |cwd: &str, slug: &str| {
            slug.strip_suffix(&format!(
                "-{}",
                &hrdr_llm::sha256_hex(cwd.as_bytes())[..CWD_SLUG_HASH_HEX_CHARS]
            ))
            .unwrap()
            .to_string()
        };
        let a_prefix = prefix(&a, &a_slug);
        let b_prefix = prefix(&b, &b_slug);
        // Both prefixes are the same cut of their flattened paths, so only
        // the hash suffix can keep the slugs apart.
        assert_eq!(a_prefix, shared);
        assert_eq!(a_prefix, b_prefix);
        assert!(a_slug.len() <= CWD_SLUG_MAX_BYTES);
        assert!(b_slug.len() <= CWD_SLUG_MAX_BYTES);
        assert_ne!(a_slug, b_slug);
    }

    /// A cut that lands just after a dash drops the dash instead of leaving
    /// `--` before the hash suffix.
    #[test]
    fn a_cut_landing_on_a_dash_drops_the_trailing_dash() {
        let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
        // Flattens to `a*(room-1) + "-b"`: the byte at the cut is the dash.
        let cwd = format!("/{}/b", "a".repeat(room - 1));
        let slug = cwd_slug(&cwd);
        let prefix = slug
            .strip_suffix(&format!("-{}", &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]))
            .unwrap();
        assert_eq!(prefix, "a".repeat(room - 1));
        assert!(!slug.contains("--"), "dash left beside the suffix: {slug}");
    }

    /// A slug at the cap keeps its full readable prefix; the cap bites only
    /// past it, and never leaves a trailing dash before the hash suffix.
    #[test]
    fn an_ordinary_cwd_keeps_its_uncapped_slug() {
        let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
        let fits = format!("/work/{}", "a".repeat(room - 5));
        let slug = cwd_slug(&fits);
        assert_eq!(slug.len(), CWD_SLUG_MAX_BYTES);
        assert!(slug.starts_with(&format!("work-{}-", "a".repeat(room - 5))));
        let over = format!("/work/{}", "a".repeat(room - 4));
        let slug = cwd_slug(&over);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);
        let prefix = slug
            .strip_suffix(&format!(
                "-{}",
                &hrdr_llm::sha256_hex(over.as_bytes())[..16]
            ))
            .unwrap();
        assert!(!prefix.ends_with('-'));
    }

    /// Truncating a multi-byte cwd's slug never splits a character and never
    /// exceeds the cap.
    #[test]
    fn a_long_multibyte_cwd_slug_truncates_on_a_character_boundary() {
        let cwd = format!("/{}", "é".repeat(200));
        let slug = cwd_slug(&cwd);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);
        let prefix = slug
            .strip_suffix(&format!("-{}", &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]))
            .unwrap();
        assert!(prefix.chars().all(|c| c == 'é'));
        assert!(prefix.len() < CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS);
    }

    // ---- in_git_repo ----

    #[test]
    fn in_git_repo_detects_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        // Without .git: not a git repo.
        assert!(!in_git_repo(dir.path()));
        // With .git directory: detected.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(in_git_repo(dir.path()));
    }

    #[test]
    fn in_git_repo_detects_git_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "gitdir: ../common\n").unwrap();
        assert!(in_git_repo(dir.path()));
    }

    #[test]
    fn in_git_repo_does_not_follow_a_symlinked_git_marker() {
        let dir = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        std::fs::create_dir(real.path().join(".git")).unwrap();
        let link = dir.path().join(".git");
        if !hrdr_test_support::symlink_or_skip(&real.path().join(".git"), &link) {
            return;
        }
        assert!(
            !in_git_repo(dir.path()),
            "a .git symlink must not make its parent a git repo"
        );
    }

    #[test]
    fn in_git_repo_detected_via_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("a").join("b");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        // A nested subdirectory should also be considered inside the repo.
        assert!(in_git_repo(&subdir));
    }
}
