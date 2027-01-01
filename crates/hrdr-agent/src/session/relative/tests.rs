use super::*;

/// What is written is what is read back: `/`-separated components in the
/// stored spelling, and a session's sub-agent dir resolves under whatever
/// session directory is given.
#[test]
fn a_relative_path_round_trips_through_its_stored_spelling() {
    let path = SessionRelativePath::parse("subagents/my-session").expect("a valid relative path");
    assert_eq!(path.to_string(), "subagents/my-session");
    assert_eq!(SessionRelativePath::parse(&path.to_string()).unwrap(), path);
    let base = Path::new("/roots/b/my-project");
    assert_eq!(
        path.resolve(base),
        base.join("subagents").join("my-session")
    );

    // The sub-agent dir a session id names is the one a store lays out.
    let id = "S1234-abc";
    let sub = SessionRelativePath::subagent_dir(id);
    assert_eq!(sub.to_string(), format!("subagents/{}", sanitize_name(id)));
    assert_eq!(
        sub.resolve(base),
        base.join("subagents").join(sanitize_name(id))
    );
}

/// The empty path is the base itself, written `""` (or `.` on the way in), and
/// resolving it names the base.
#[test]
fn the_empty_path_names_the_base_itself() {
    let empty = SessionRelativePath::default();
    assert!(empty.is_empty());
    assert_eq!(empty.to_string(), "");
    assert_eq!(SessionRelativePath::parse("").unwrap(), empty);
    assert_eq!(SessionRelativePath::parse(".").unwrap(), empty);
    assert!(SessionRelativePath::parse("./").is_err());
    assert_eq!(empty.resolve(Path::new("/base")), Path::new("/base"));

    let json = serde_json::to_string(&empty).unwrap();
    assert_eq!(json, "\"\"");
    assert_eq!(
        serde_json::from_str::<SessionRelativePath>(&json).unwrap(),
        empty
    );
}

/// Anything that could name a place outside the base is refused on read as
/// well as on write: `..`, absolute paths, drive prefixes, a Windows separator
/// or an empty component.
#[test]
fn traversal_and_absolute_spellings_are_refused() {
    for bad in [
        "..",
        "../escape",
        "subagents/../../escape",
        "a/..",
        "/etc/passwd",
        "/",
        "subagents//x",
        "subagents/",
        "C:/Windows",
        "C:relative",
        "c:",
        "a/C:escape",
        "a/b:c",
        "subagents/c:x",
        "subagents/.. ",
        ".. /.. ",
        ".. .",
        "subagents/foo.",
        "a/b ",
        "subagents\\x",
        "..\\x",
        "a\0b",
    ] {
        assert!(
            SessionRelativePath::parse(bad).is_err(),
            "{bad:?} must be refused"
        );
        let json = serde_json::json!(bad).to_string();
        assert!(
            serde_json::from_str::<SessionRelativePath>(&json).is_err(),
            "{bad:?} in a file must be refused"
        );
    }
    // A `.` component in the middle is dropped, not a way out.
    assert_eq!(
        SessionRelativePath::parse("a/./b").unwrap().to_string(),
        "a/b"
    );
    // An ordinary colon later in a component is not a drive prefix.
    assert_eq!(
        SessionRelativePath::parse("a/bc:d").unwrap().to_string(),
        "a/bc:d"
    );
}

/// `relative_to` refuses a path outside the base, and an absolute path can
/// never be produced from one.
#[test]
fn relative_to_refuses_paths_outside_its_base() {
    let base = Path::new("/roots/a/proj");
    let inside = SessionRelativePath::relative_to(base, &base.join("subagents").join("s1"))
        .expect("a path under the base");
    assert_eq!(inside.to_string(), "subagents/s1");
    assert!(
        SessionRelativePath::relative_to(base, Path::new("/roots/b/proj/subagents/s1")).is_err(),
        "another root is not under this base"
    );
    assert!(
        SessionRelativePath::relative_to(base, base)
            .unwrap()
            .is_empty()
    );
    assert!(SessionRelativePath::relative_to(base, Path::new("/etc")).is_err());
    // Resolving the result never leaves the base it is given.
    assert!(inside.resolve(base).starts_with(base));
}

/// The verbatim prefix Windows canonicalization adds is dropped so the two
/// spellings of one directory compare alike: `\\?\C:\…` against `C:\…`, and
/// `\\?\UNC\server\share` against `\\server\share`. A prefix spelled with `/`
/// is not one — in a verbatim path `/` is an ordinary character — and a
/// verbatim path with no plain spelling keeps its own, so either is compared as
/// written.
#[test]
fn a_windows_verbatim_prefix_is_dropped_for_comparison() {
    let cases = [
        (r"\\?\C:\Users\runner\session", r"C:\Users\runner\session"),
        (
            r"\\?\C:\Users\runner\session\sub",
            r"C:\Users\runner\session\sub",
        ),
        (r"\\?\C:\", r"C:\"),
        (r"\\?\d:\x", r"d:\x"),
        (r"\\?\UNC\server\share", r"\\server\share"),
        (r"\\?\UNC\server\share\dir\sub", r"\\server\share\dir\sub"),
        // A trailing separator names the same share; `Path`'s components ignore it.
        (r"\\?\UNC\server\share\", r"\\server\share"),
        (r"\\?\unc\server\share\dir", r"\\server\share\dir"),
    ];
    for (raw, plain) in cases {
        assert_eq!(
            plain_verbatim_spelling(raw).as_deref(),
            Some(plain),
            "{raw} must reduce to {plain}"
        );
        // The plain spelling has nothing left to drop.
        assert_eq!(
            plain_verbatim_spelling(plain),
            None,
            "{plain} has no verbatim prefix"
        );
    }
    // No verbatim prefix to drop, or none to drop it for: the path is compared
    // as written.
    for raw in [
        "",
        r"C:\Users\runner",
        r"\\server\share\dir",
        r"/roots/a/proj",
        r"\\?\",
        r"\\?\C:",
        r"\\?\C:relative",
        r"\\?\Volume{1234}\dir",
        r"\\?\UNC",
        r"\\?\UNC\server",
        r"\\?\UNC\server\",
        r"\\.\C:\x",
        // `/` is a regular character in a verbatim path, so none of these is
        // one: `Path` reads `\\?/C:/x` as a `UNC` prefix `?`/`C:`.
        r"\\?/C:/x",
        r"//?/C:/x",
        r"\\?\C:/x",
        r"\\?\UNC/server/share",
    ] {
        assert_eq!(plain_verbatim_spelling(raw), None, "{raw:?} must be kept");
    }
}

/// On Windows a base in its verbatim spelling and a child in its plain one name
/// the same tree, so the child is still recorded relative to it — and a path on
/// another drive, out of the share, or spelled with `..` is still refused.
#[cfg(windows)]
#[test]
fn a_verbatim_base_contains_its_plain_child() {
    let base = Path::new(r"\\?\C:\Users\runner\session");
    let inside = SessionRelativePath::relative_to(base, Path::new(r"C:\Users\runner\session\sub"))
        .expect("the plain spelling of the verbatim base contains its child");
    assert_eq!(inside.to_string(), "sub");
    // The other way round: a verbatim path under a plain base.
    assert_eq!(
        SessionRelativePath::relative_to(
            Path::new(r"C:\Users\runner\session"),
            Path::new(r"\\?\C:\Users\runner\session\sub"),
        )
        .expect("the verbatim spelling of the child is under the plain base")
        .to_string(),
        "sub"
    );
    // Each is its own base, in either spelling.
    assert!(
        SessionRelativePath::relative_to(base, Path::new(r"\\?\C:\Users\runner\session"))
            .unwrap()
            .is_empty()
    );
    assert!(
        SessionRelativePath::relative_to(base, Path::new(r"C:\Users\runner\session"))
            .unwrap()
            .is_empty()
    );
    // Another drive is not under the base, verbatim or plain.
    for outside in [
        r"D:\Users\runner\session\sub",
        r"\\?\D:\Users\runner\session\sub",
        r"C:\Users\runner\other",
        r"\\?\C:\Users\runner\session2\sub",
    ] {
        assert!(
            SessionRelativePath::relative_to(base, Path::new(outside)).is_err(),
            "{outside} must be refused"
        );
    }
    // `..` after a prefix that does strip stays refused.
    assert!(
        SessionRelativePath::relative_to(
            base,
            Path::new(r"C:\Users\runner\session\sub\..\..\other")
        )
        .is_err(),
        "a `..` in the suffix is not a plain relative path"
    );
    // A UNC share, whose verbatim and plain spellings also name one tree.
    let share = Path::new(r"\\?\UNC\server\share\session");
    assert_eq!(
        SessionRelativePath::relative_to(share, Path::new(r"\\server\share\session\sub"))
            .expect("the plain spelling of the share contains its child")
            .to_string(),
        "sub"
    );
    for outside in [
        r"\\server\other\session\sub",
        r"\\?\UNC\server\other\session\sub",
    ] {
        assert!(
            SessionRelativePath::relative_to(share, Path::new(outside)).is_err(),
            "{outside} is on another share"
        );
    }
}

/// A validated relative path cannot be built from non-UTF-8 bytes, which have
/// no portable stored spelling.
#[test]
fn non_utf8_paths_cannot_be_stored() {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let base = Path::new("/base");
        let bad = base.join(OsStr::from_bytes(b"bad-\xff"));
        let err = SessionRelativePath::relative_to(base, &bad).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }
}

/// `ChildTranscriptDir` pairs the machine directory with the stored identity,
/// resolving either way.
#[test]
fn a_child_transcript_dir_carries_its_absolute_and_relative_forms() {
    let session_dir = Path::new("/roots/a/proj");
    let dir = session_dir.join("subagents").join("s1");
    let made = ChildTranscriptDir::new(session_dir, dir.clone()).expect("under the session dir");
    assert_eq!(made.dir(), dir);
    assert_eq!(made.relative().to_string(), "subagents/s1");
    assert_eq!(
        ChildTranscriptDir::resolve(session_dir, made.relative().clone()),
        made
    );
    // A directory outside the session directory is refused.
    assert!(ChildTranscriptDir::new(session_dir, PathBuf::from("/elsewhere")).is_err());
    // Both halves agree on a path spelled with `.` components: the machine dir
    // is the resolved stored form.
    let dotted = ChildTranscriptDir::new(
        session_dir,
        session_dir.join(".").join("subagents").join("s1"),
    )
    .expect("under the session dir");
    assert_eq!(dotted.relative().to_string(), "subagents/s1");
    assert_eq!(dotted.dir(), dir);
    assert_eq!(dotted, made);
}
