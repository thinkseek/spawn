//! A contracted return refused for good is judged as work before its
//! draft (`deliver::remote_report`): a refusal of the draft alone
//! (`RemoteRefusal::DraftOnly`) stands only on work that kept its contract,
//! and its revision asks for the handoff alone.

use super::*;

/// A task sent back for its handoff draft alone, onto its returned work as
/// judged (main up to date), is told to rewrite and commit only its
/// handoff, never its brief again; main merged in since, or a send-back
/// that judged the work, gets the whole revision prompt.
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
    let full = task_prompt_full(7, &facts(true), up_to_date, Footer::Handoff);
    assert_eq!(full, sealing, "the externalized brief says the same");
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

/// The work is judged before its draft: a return that breaks its contract
/// (a lease) is refused as work however its handoff is (missing,
/// malformed), and so is a draft under a contract revised since; only work
/// that kept its contract is refused for its draft alone. Collected, a
/// refusal of the work counts a quality rejection and asks for the whole
/// task again.
#[test]
fn a_return_breaking_its_contract_is_refused_as_work_whatever_its_draft() {
    let world = World::new("contracted_work_invalid", "Fix the parser.");
    let contract = world.contract(&[dir_lease("src")], true);
    world.dispatch().expect("delivered with its context");
    let mirror = world.mirror();
    let mirror_path = mirror.to_string_lossy().to_string();
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let report = |files: &[(&str, &str)]| {
        let (_, head, _) = world.work_with(files);
        let work = world
            .dir
            .0
            .join(format!("node-work-{}", world.clones.get()));
        let into = format!("+refs/heads/work:refs/heads/work-{}", world.clones.get());
        git(&[
            "--git-dir",
            &mirror_path,
            "fetch",
            "-q",
            &work.to_string_lossy(),
            &into,
        ]);
        crate::deliver::remote_report(
            &world.store,
            &world.root(),
            &mirror,
            world.task,
            Some(main.as_str()),
            &head,
            Instant::now() + Duration::from_mins(1),
        )
    };
    let fix = ("src/fix.rs", "pub fn fixed() {}\n");
    let outside = ("work.txt", "outside its lease\n");
    let malformed = handoff_draft(&contract, &"s".repeat(2049));
    let stale = handoff_draft(&contract, "Fixed the parser.").replace(
        &contract.digest.to_string(),
        &spawn_core::coord::Sha256::of(b"an older revision").to_string(),
    );
    for (files, says) in [
        (vec![fix, outside], "lease"),
        (
            vec![fix, outside, (".spawn/handoff.json", malformed.as_str())],
            "lease",
        ),
        (
            vec![fix, (".spawn/handoff.json", stale.as_str())],
            "names contract",
        ),
    ] {
        let refused = report(&files);
        assert!(
            matches!(&refused, Ok(RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail }))
                if detail.contains(says)),
            "{files:?}: {refused:?}"
        );
    }
    let draft = report(&[fix, (".spawn/handoff.json", malformed.as_str())]);
    assert!(
        matches!(&draft, Ok(RemoteReport::Refused(RemoteRefusal::DraftOnly { detail }))
            if detail.contains("2048")),
        "{draft:?}"
    );
    // Collected, work outside its lease is a quality rejection.
    let (job, epoch, _) = world.lease();
    let (base, head, bundle) = world.work_with(&[fix, outside]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    assert!(
        matches!(collected.as_slice(), [(_, Collected::Unclaimed(why))] if why.contains("lease")),
        "{collected:?}"
    );
    let facts = world.facts();
    assert_eq!((facts.state.as_str(), facts.draft_only), ("revise", false));
    let routed = world.store.routed_task(world.task).expect("ledger");
    let routed = routed.expect("the task");
    assert_eq!((routed.revisions, routed.quality_rejections), (1, 1));
    assert!(world.records("task.reviewed")[0].get("quality").is_none());
}
