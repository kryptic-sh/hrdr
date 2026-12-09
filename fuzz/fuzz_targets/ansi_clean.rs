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
});
