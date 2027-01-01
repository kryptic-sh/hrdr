//! `hrdr-transcript` — hrdr's transcript model, shared by every frontend.
//!
//! The [`Entry`] model, the reducer that folds stamped [`Event`]s into it
//! ([`apply_event`]), and the queries over a transcript. Pure data and rules:
//! no file, network, terminal or DOM access, so the same code builds natively
//! and for `wasm32-unknown-unknown`.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod activity;
mod attachment;
mod display;
mod event;
mod harness;
#[cfg(feature = "highlight")]
pub mod highlight;
mod label;
#[cfg(test)]
mod parity_tests;
mod peer;
mod record;
mod transcript;
pub mod wrapper;

pub use activity::{
    ActivityMark,
    ActivityRole,
    ActivitySection,
    ActivitySectionDelta,
    ActivitySectionState,
    ActivitySummary,
    ActivityToolCount,
    ToolAction,
    activity_role,
    activity_section_at,
    activity_section_head,
    activity_sections,
    activity_sections_delta,
    human_duration,
    is_activity_member,
    is_always_full_tool,
    tool_action,
};
pub use attachment::AttachmentRef;
pub use display::DisplayEntry;
pub use event::{
    AgentRef,
    EntryKey,
    Event,
    EventBody,
    SubagentId,
};
pub use harness::{
    DeliveryShape,
    Harness,
};
pub use label::{
    DISPLAY_LABEL_MAX_CHARS,
    capitalize_first,
    first_content_line,
    sanitize_display_label,
};
pub use peer::PeerIdentity;
pub use record::{
    EndStatus,
    Line,
    Record,
    RejoinContinuations,
    TranscriptCost,
    delta_len,
    error_notice,
    fold_lines,
    max_line_seq,
    merge,
    rejoin_continuations,
    split_tool_payload,
};
pub use transcript::*;
