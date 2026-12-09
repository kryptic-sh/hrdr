#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    hrdr_tools::fuzz::parse_frontmatter(s);
    hrdr_tools::fuzz::parse_and_reemit_memory(s, "stem");

    if let Ok(slug) = hrdr_tools::fuzz::safe_stem(s) {
        assert!(!slug.is_empty());
        assert!(slug.len() <= hrdr_tools::fuzz::MAX_MEMORY_SLUG_LEN);
        assert!(
            slug.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
        assert!(!slug.starts_with('-') && !slug.ends_with('-'));
        assert!(!hrdr_tools::fuzz::is_windows_device_name(&slug));
        assert!(!matches!(slug.as_str(), "index" | "memory"));
    }
});
