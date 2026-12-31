use super::super::*;

#[test]
fn child_transcript_id_slugifies_and_pads() {
    assert_eq!(
        child_transcript_id(0, "Explore the repo"),
        "000-explore-the-repo"
    );
    assert_eq!(child_transcript_id(12, "  "), "012-task");
    assert_eq!(child_transcript_id(7, "!!!"), "007-task");
    let long = child_transcript_id(3, &"a".repeat(80));
    assert_eq!(long, format!("003-{}", "a".repeat(32)));
}

#[test]
fn resolve_subagent_dir_reads_the_cell() {
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        Mutex,
    };
    assert_eq!(resolve_child_dir(&None), None);
    let empty: ChildDirCell = Some(Arc::new(Mutex::new(None)));
    assert_eq!(resolve_child_dir(&empty), None);
    let dir = crate::ChildTranscriptDir::new(std::path::Path::new("/x"), PathBuf::from("/x/y"))
        .expect("under the parent");
    let full: ChildDirCell = Some(Arc::new(Mutex::new(Some(dir.clone()))));
    assert_eq!(resolve_child_dir(&full), Some(dir));
}

#[test]
fn mint_without_a_transcript_dir_still_mints_a_unique_subagent_id() {
    let ids = hrdr_tools::SessionIds::new();
    let (seq, stem, log) = mint_subagent_run(&ids, None, "Explore the repo");
    assert!(log.is_none(), "no dir means no transcript file");
    assert_eq!(seq, 1);
    assert_eq!(stem.as_str(), "001-explore-the-repo");
    let (next_seq, next_stem, next_log) = mint_subagent_run(&ids, None, "Explore the repo");
    assert!(next_log.is_none());
    assert_eq!(next_seq, 2);
    assert_eq!(next_stem.as_str(), "002-explore-the-repo");
    assert_ne!(stem, next_stem);
}
