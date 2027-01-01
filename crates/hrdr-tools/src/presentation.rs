use std::path::Path;

/// Render a path label without changing the filesystem path. On Windows,
/// `unix_style_paths` selects `/` rather than `\` and a verbatim prefix with a
/// plain spelling (`\\?\C:\…`, `\\?\UNC\server\share`) is dropped: a
/// volume-GUID or device path keeps it. Other platforms are unchanged.
pub fn display_path(path: &Path, unix_style_paths: bool) -> String {
    path_label(&path.display().to_string(), unix_style_paths, cfg!(windows))
}

/// Render a path another process will open, as [`display_path`] does, except
/// that a verbatim path with no plain spelling (a volume-GUID or device path)
/// keeps its native separators: `//?/Volume{GUID}/work` is not a path that
/// process can open, while `\\?\Volume{GUID}\work` is.
pub fn wire_path(path: &Path, unix_style_paths: bool) -> String {
    wire_path_label(&path.display().to_string(), unix_style_paths, cfg!(windows))
}

/// Render `label` as a display path, taking Windows or not as an argument so
/// the Windows rules are testable on every host.
fn path_label(label: &str, unix_style_paths: bool, windows: bool) -> String {
    render_path(label, unix_style_paths, windows, Verbatim::Label)
}

/// Render `label` as [`wire_path`] does, taking Windows or not as an argument
/// so the Windows rules are testable on every host.
fn wire_path_label(label: &str, unix_style_paths: bool, windows: bool) -> String {
    render_path(label, unix_style_paths, windows, Verbatim::Wire)
}

/// What a verbatim path with no plain spelling (a volume-GUID or device path)
/// keeps when unix-style separators are asked for.
#[derive(Clone, Copy)]
enum Verbatim {
    /// A display label takes `/`: its prefix already says it is not a plain
    /// path, and a reader is not opening it.
    Label,
    /// A path another process opens keeps the native spelling it can open.
    Wire,
}

/// Render `label` for a label or a path another process opens, taking Windows
/// or not as an argument so the Windows rules are testable on every host.
fn render_path(label: &str, unix_style_paths: bool, windows: bool, verbatim: Verbatim) -> String {
    if !windows {
        return label.to_string();
    }
    // Native separators first, so one check covers both spellings of a prefix.
    let native = label.replace('/', "\\");
    let plain = strip_verbatim(&native);
    // A verbatim path with no plain spelling keeps the native separators a
    // client can open, where a label shows `/`.
    let keep_native = plain.is_none()
        && native.starts_with(VERBATIM_PREFIX)
        && matches!(verbatim, Verbatim::Wire);
    let spelling = plain.unwrap_or(native);
    if unix_style_paths && !keep_native {
        spelling.replace('\\', "/")
    } else {
        spelling
    }
}

/// The prefix Windows puts on a verbatim path.
const VERBATIM_PREFIX: &str = r"\\?\";

/// The plain spelling of a Windows verbatim path. A client reading `\\?\C:\x`
/// opens a literal `?` component, so the prefix comes off: `\\?\C:\x` is
/// `C:\x` and `\\?\UNC\server\share` is `\\server\share`.
fn strip_verbatim(native: &str) -> Option<String> {
    let rest = native.strip_prefix(VERBATIM_PREFIX)?;
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{unc}"));
    }
    // A volume-GUID or device path has no plain spelling, so it keeps its
    // prefix rather than becoming something that is not a path.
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

    /// A wire path takes unix separators on Windows, as a display label does,
    /// except for a verbatim path with no plain spelling: that one keeps the
    /// native spelling a client can open, since `//?/…` is not a path it can.
    /// Off Windows a backslash is part of the name and the path is unchanged.
    #[test]
    fn wire_path_labels_render_windows_separators_unix_style() {
        let volume_guid = r"\\?\Volume{01234567-0000-0000-0000-000000000000}\work";
        for (input, windows, expected) in [
            (r"C:\repo\project", true, "C:/repo/project"),
            (r"C:\repo\project", false, r"C:\repo\project"),
            (r"C:\repo/project", true, "C:/repo/project"),
            (r"\\?\C:\repo\project", true, "C:/repo/project"),
            (r"\\server\share\project", true, "//server/share/project"),
            (volume_guid, true, volume_guid),
            (volume_guid, false, volume_guid),
            ("/repo/project", true, "/repo/project"),
            ("/repo/project", false, "/repo/project"),
        ] {
            assert_eq!(
                wire_path_label(input, true, windows),
                expected,
                "{input} (windows = {windows})"
            );
        }
        // The display label still takes unix separators for the same path.
        assert_eq!(
            path_label(volume_guid, true, true),
            "//?/Volume{01234567-0000-0000-0000-000000000000}/work"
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
