//! Contracted handoff-only revision prompt contract (`RemoteRefusal::DraftOnly`).

use super::*;

#[test]
fn a_draft_only_revision_asks_for_the_handoff_alone() {
    use crate::remote_main_sync::MainSync;
    let facts = |draft_only: bool| TaskFacts {
        id: 7,
        mission_id: 3,
        state: "revise".to_string(),
        revisions: 1,
        review_note: Some("its handoff was not sealed: `summary`".to_string()),
        draft_only,
        brief: "Fix the parser.".to_string(),
        agent_id: "agent_worker_w_7".to_string(),
        session_id: "session_worker_w_7".to_string(),
        source: None,
        remote_job: None,
        contracted: true,
        node_labels: Vec::new(),
    };
    let up_to_date = Some(&MainSync::UpToDate);
    let sealing = task_prompt_with(7, &facts(true), up_to_date, Footer::Handoff).expect("a prompt");
    assert!(
        sealing.starts_with("Task #7: your work is already committed"),
        "{sealing}"
    );
    assert!(
        sealing.contains("its handoff was not sealed: `summary`"),
        "{sealing}"
    );
    assert!(sealing.contains("Do NOT redo the work"), "{sealing}");
    assert!(
        sealing.contains("git add -f .spawn/handoff.json"),
        "{sealing}"
    );
    assert!(sealing.ends_with(HANDOFF_FOOTER), "{sealing}");
    assert!(!sealing.contains("Fix the parser."), "{sealing}");
    assert_eq!(
        task_prompt_full(7, &facts(true), up_to_date, Footer::Handoff),
        sealing
    );
    let merged = MainSync::MergedClean {
        main: "a".repeat(40),
        files: vec!["src/lib.rs".to_string()],
    };
    for (draft_only, sync) in [(true, Some(&merged)), (true, None), (false, up_to_date)] {
        let whole =
            task_prompt_with(7, &facts(draft_only), sync, Footer::Handoff).expect("a prompt");
        assert!(
            whole.starts_with("Fix the parser.\n\nTask #7 was sent back"),
            "{whole}"
        );
    }
}
