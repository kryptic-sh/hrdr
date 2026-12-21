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
    use std::sync::{Arc, Mutex};
    assert_eq!(resolve_child_dir(&None), None);
    let empty: ChildDirCell = Some(Arc::new(Mutex::new(None)));
    assert_eq!(resolve_child_dir(&empty), None);
    let full: ChildDirCell = Some(Arc::new(Mutex::new(Some(PathBuf::from("/x/y")))));
    assert_eq!(resolve_child_dir(&full), Some(PathBuf::from("/x/y")));
}
