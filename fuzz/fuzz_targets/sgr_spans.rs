//! SGR → spans: `hrdr_tui::parse_line`, the status-line ANSI parser, fed
//! arbitrary bytes as if they were a `statusline_command`'s untrusted output.
//!
//! The bytes go through `String::from_utf8_lossy`, the same conversion
//! `app/statusline.rs` applies to the command's stdout, so the parser sees what
//! it is really handed. A panic is the finding; the asserts below are the two
//! invariants the crate's deterministic property test also asserts — no escape
//! survives as text, and the row never grows past its input.
//!
//! `hrdr-tui` is a dependency here only to reach that one function, which pulls
//! ratatui's tree into the fuzz build; accepted for the coverage.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let input = String::from_utf8_lossy(data);
    let spans = hrdr_tui::parse_line(&input);
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        !text.contains('\x1b'),
        "an escape survived as text: {text:?}"
    );
    assert!(
        text.len() <= input.len(),
        "parse grew the text ({} > {})",
        text.len(),
        input.len()
    );
});
