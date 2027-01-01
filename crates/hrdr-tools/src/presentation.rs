use std::path::Path;

/// Render a path label without changing the filesystem path. On Windows,
/// `unix_style_paths` selects `/` rather than `\` and a verbatim prefix with a
/// plain spelling (`\\?\C:\…`, `\\?\UNC\server\share`) is dropped: a
/// volume-GUID or device path keeps it. Other platforms are unchanged.
pub fn display_path(path: &Path, unix_style_paths: bool) -> String {
    path_label(&path.display().to_string(), unix_style_paths, cfg!(windows))
}

/// Render `label` as a display path, taking Windows or not as an argument so
/// the Windows rules are testable on every host.
///
/// [`display_path`] is the platform's own reading of this; a caller that must
/// see the Windows rules on another host, as the tests do, passes them in.
pub fn path_label(label: &str, unix_style_paths: bool, windows: bool) -> String {
    if !windows {
        return label.to_string();
    }
    // Native separators first, so one check covers both spellings of a prefix.
    let native = label.replace('/', "\\");
    let plain = strip_verbatim(&native).unwrap_or(native);
    if unix_style_paths {
        plain.replace('\\', "/")
    } else {
        plain
    }
}

/// The plain spelling of a Windows verbatim path. A client reading `\\?\C:\x`
/// opens a literal `?` component, so the prefix comes off: `\\?\C:\x` is
/// `C:\x` and `\\?\UNC\server\share` is `\\server\share`.
fn strip_verbatim(native: &str) -> Option<String> {
    if let Some(rest) = native.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    // A volume-GUID or device path has no plain spelling, so it keeps its
    // prefix rather than becoming something that is not a path.
    let rest = native.strip_prefix(r"\\?\")?;
    let bytes = rest.as_bytes();
    let drive_root =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    drive_root.then(|| rest.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EditTool,
        ReplaceTool,
        Tool,
        ToolContext,
        WriteTool,
    };
    use serde_json::json;

    #[test]
    fn unix_style_paths_labels() {
        for (input, unix, native) in [
            (
                r"C:\work/src\file.rs",
                "C:/work/src/file.rs",
                r"C:\work\src\file.rs",
            ),
            (
                r"\\server\share/file",
                "//server/share/file",
                r"\\server\share\file",
            ),
            (
                r"src\nested/file.rs",
                "src/nested/file.rs",
                r"src\nested\file.rs",
            ),
            (
                "/tmp/literal\\name",
                "/tmp/literal/name",
                r"\tmp\literal\name",
            ),
        ] {
            for (style, windows_expected) in [(true, unix), (false, native)] {
                // The Windows rules do not depend on the host, so they are
                // checked here too; display_path adds the platform gate.
                assert_eq!(path_label(input, style, true), windows_expected, "{input}");
                let expected = if cfg!(windows) {
                    windows_expected
                } else {
                    input
                };
                assert_eq!(display_path(Path::new(input), style), expected);
            }
        }
    }

    /// Windows canonicalises to `\\?\` verbatim paths, which a client reading
    /// the label would take for a literal `?` component; the prefix is dropped.
    #[test]
    fn windows_verbatim_prefixes_are_dropped_from_labels() {
        for (input, unix, native) in [
            (
                r"\\?\C:\work\file.rs",
                "C:/work/file.rs",
                r"C:\work\file.rs",
            ),
            (
                r"\\?\UNC\srv\share\a.rs",
                "//srv/share/a.rs",
                r"\\srv\share\a.rs",
            ),
            (
                r"\\?\C:\work/file.rs",
                "C:/work/file.rs",
                r"C:\work\file.rs",
            ),
        ] {
            assert_eq!(path_label(input, true, true), unix, "{input}");
            assert_eq!(path_label(input, false, true), native, "{input}");
            // Off Windows the same spelling is a filename, not a prefix.
            assert_eq!(path_label(input, true, false), input);
            assert_eq!(path_label(input, false, false), input);
        }
    }

    /// A volume-GUID verbatim path has no plain spelling to fall back on, so
    /// the label keeps its prefix and only the separators change.
    #[test]
    fn volume_guid_verbatim_paths_keep_their_prefix() {
        let input = r"\\?\Volume{01234567-0000-0000-0000-000000000000}\work\file.rs";
        assert_eq!(path_label(input, false, true), input);
        assert_eq!(
            path_label(input, true, true),
            "//?/Volume{01234567-0000-0000-0000-000000000000}/work/file.rs"
        );
    }

    #[test]
    fn verbatim_looking_names_survive_display_on_unix() {
        let input = r"\\?\C:\work\file.rs";
        let expected = if cfg!(windows) {
            "C:/work/file.rs"
        } else {
            input
        };
        assert_eq!(display_path(Path::new(input), true), expected);
    }

    #[tokio::test]
    async fn unix_style_paths_mutation_results() {
        let dir = tempfile::tempdir().unwrap();
        let default = ToolContext::new(dir.path());
        assert!(default.unix_style_paths);
        let mut native = default.clone();
        native.unix_style_paths = false;
        assert!(!native.clone().unix_style_paths);
        assert!(default.unix_style_paths);
        for (index, ctx) in [&default, &native, &default].into_iter().enumerate() {
            // A literal backslash is part of the filename on Unix, not a separator.
            let relative = if cfg!(windows) {
                format!("nested/file-{index}.txt")
            } else {
                format!("nested/literal\\file-{index}.txt")
            };
            let target = dir.path().join(&relative);
            let before = "old /slash \\backslash\n";
            let after = "new /slash \\backslash\n";
            let created = WriteTool
                .execute(json!({"path": relative, "content": before}), ctx)
                .await
                .unwrap();
            let label = display_path(&target, ctx.unix_style_paths);
            assert_eq!(created, format!("Created {label} (1 lines)"));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
            let edited = EditTool
                .execute(
                    json!({"path": relative, "old_string": "old", "new_string": "new"}),
                    ctx,
                )
                .await
                .unwrap();
            assert!(
                edited.starts_with(&format!("Replaced 1 occurrence(s) in {label}")),
                "{edited}"
            );
            assert_diff(&edited, &label, before, after);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), after);
            let overwrite_err = WriteTool
                .execute(json!({"path": relative, "content": before}), ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                overwrite_err.contains(&label) && overwrite_err.contains("already exists"),
                "{overwrite_err}"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), after);
            let reverted = EditTool
                .execute(
                    json!({"path": relative, "old_string": "new", "new_string": "old"}),
                    ctx,
                )
                .await
                .unwrap();
            assert!(
                reverted.starts_with(&format!("Replaced 1 occurrence(s) in {label}")),
                "{reverted}"
            );
            assert_diff(&reverted, &label, after, before);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
            let rel = if cfg!(windows) && !ctx.unix_style_paths {
                relative.replace('/', "\\")
            } else {
                relative.to_string()
            };
            for dry_run in [true, false] {
                let replaced = ReplaceTool.execute(json!({"pattern": "old", "replace": "new", "literal": true, "glob": "**/*.txt", "dry_run": dry_run}), ctx).await.unwrap();
                let verb = if dry_run { "Would replace" } else { "Replaced" };
                assert!(
                    replaced.starts_with(&format!("{verb} 1 occurrence across 1 file:\n{rel}\n")),
                    "{replaced}"
                );
                assert_diff(&replaced, &rel, before, after);
                assert_eq!(
                    std::fs::read_to_string(&target).unwrap(),
                    if dry_run { before } else { after }
                );
            }
        }
    }

    fn assert_diff(output: &str, label: &str, before: &str, after: &str) {
        let label = label.trim_start_matches('/');
        assert!(
            output.contains(&format!("--- a/{label}\n+++ b/{label}\n")),
            "{output}"
        );
        assert!(output.contains(&format!("-{before}+{after}")), "{output}");
    }
}
