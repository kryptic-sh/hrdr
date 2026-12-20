#![no_main]

use std::borrow::Cow;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    let cleaned = hrdr_tools::fuzz::ansi_clean(s);
    assert!(cleaned.len() <= s.len());
    assert!(!cleaned.contains('\x1b'));
    assert!(!cleaned.contains('\r'));
    assert!(!hrdr_tools::fuzz::ansi_needs_clean(&cleaned));

    let second = hrdr_tools::fuzz::ansi_clean(&cleaned);
    assert!(matches!(second, Cow::Borrowed(_)));
    assert_eq!(second.as_ref(), cleaned.as_ref());

    if !hrdr_tools::fuzz::ansi_needs_clean(s) {
        assert!(matches!(cleaned, Cow::Borrowed(_)));
        assert_eq!(cleaned.as_ref(), s);
    }

    // The same input read line by line, as the `shell` tool reads it: no line
    // the cleaner keeps, and no note it closes with, still needs cleaning.
    let mut lines = hrdr_tools::fuzz::AnsiLineCleaner::default();
    for line in s.split('\n') {
        if let Some(kept) = lines.clean_line(line) {
            assert!(!hrdr_tools::fuzz::ansi_needs_clean(&kept));
        }
    }
    if let Some(note) = lines.close() {
        assert!(!hrdr_tools::fuzz::ansi_needs_clean(&note));
    }
});
