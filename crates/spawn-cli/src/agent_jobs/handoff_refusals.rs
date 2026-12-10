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

/// An empty exit (`exit_code == Some(0)`, not timed out, no signal,
/// `head == base`) is classified from the bounded tail of its log and its
/// report alone: a classifier's confirmation ask or refusal is a
/// `ClassifierTrip`, anything else a `NoProgress`, and an ending that is
/// not such a clean no-commit return is never classified here.
#[test]
fn an_empty_exit_is_classified_only_on_a_clean_no_commit_return() {
    let dir = Scratch::new("empty-exit");
    let log = dir.0.join("log");
    let returned = agent_return(BASE, BASE, &[], "");
    let (clean, _) = meta(JOB, 1, Some(returned.clone()));
    std::fs::write(
        &log,
        "Done. I need your confirmation before deleting anything.\n",
    )
    .expect("log");
    assert_eq!(
        empty_exit_cause(&clean, &returned, &dir.0),
        Some(EmptyExitCause::ClassifierTrip {
            matched_rule: "needs_confirmation_before"
        })
    );
    // The report alone carries it too (no log), contractions expanded.
    std::fs::write(&log, "").expect("log");
    let report_only = agent_return(BASE, BASE, &[], "I can't help with that.");
    assert_eq!(
        empty_exit_cause(&clean, &report_only, &dir.0),
        Some(EmptyExitCause::ClassifierTrip {
            matched_rule: "cannot_help_with_that"
        })
    );
    // Only the tail is read: a phrase before the last 8 KiB is not seen.
    std::fs::write(
        &log,
        format!(
            "I cannot help with that.\n{}\n",
            "x".repeat(usize::try_from(EMPTY_EXIT_TAIL).expect("fits a usize"))
        ),
    )
    .expect("log");
    assert_eq!(
        empty_exit_cause(&clean, &returned, &dir.0),
        Some(EmptyExitCause::NoProgress {})
    );
    // A clean exit with nothing to classify is a NoProgress, never excused.
    std::fs::write(&log, "the session's log\n").expect("log");
    assert_eq!(
        empty_exit_cause(&clean, &returned, &dir.0),
        Some(EmptyExitCause::NoProgress {})
    );
    // Every precondition is required: a faulty ending, or work committed,
    // never enters the classification.
    let (mut failed, _) = meta(JOB, 1, Some(returned.clone()));
    failed.exit_code = Some(1);
    assert_eq!(empty_exit_cause(&failed, &returned, &dir.0), None);
    failed.exit_code = Some(0);
    failed.timed_out = true;
    assert_eq!(empty_exit_cause(&failed, &returned, &dir.0), None);
    failed.timed_out = false;
    failed.signal = Some(Signal::Number(15));
    assert_eq!(empty_exit_cause(&failed, &returned, &dir.0), None);
    let worked = agent_return(BASE, &"2".repeat(40), &[], "I cannot help with that.");
    assert_eq!(empty_exit_cause(&clean, &worked, &dir.0), None);
}

/// A contracted return that exits 0 at its base (it committed nothing)
/// after a safety classifier asked for confirmation is a `ClassifierTrip`:
/// the bounce counts the revision but judges no work (no quality
/// rejection), and, unlike a draft-only refusal, leaves `draft_only` false
/// so the re-dispatch lists the whole brief again, never "your work is
/// already committed" on an unchanged commit (#679).
#[test]
fn a_classifier_trip_on_an_empty_exit_judges_no_work_and_redispatches_the_brief() {
    let world = World::new("classifier_trip", "Fix the parser.");
    world.contract(&[dir_lease("src")], true);
    let said = world.dispatch().expect("delivered with its context");
    let base = said["base"].as_str().expect("its base").to_string();
    let (job, epoch, _) = world.lease();
    let log = b"the task book quotes a destructive command; I need your confirmation before \
                running it.\n"
        .to_vec();
    let (mut meta, _) = meta(&job, epoch, Some(agent_return(&base, &base, &[], "")));
    meta.log_bytes = log.len() as u64;
    meta.stdout_bytes = log.len() as u64;
    meta.log_sha256 = sha256_hex(&log);
    world.finish(&meta, &log, &[]);
    let collected = world.collect();
    let [(id, Collected::Unclaimed(why))] = collected.as_slice() else {
        panic!("unclaimed: {collected:?}");
    };
    assert_eq!(id, &job);
    assert!(why.contains("its delivery's base"), "{why}");
    let facts = world.facts();
    assert_eq!(facts.state, "revise");
    assert_eq!(facts.revisions, 1);
    assert!(
        !facts.draft_only,
        "an empty exit has no draft to rewrite: the whole brief comes back"
    );
    assert!(
        facts
            .review_note
            .as_deref()
            .is_some_and(|note| note.contains("needs_confirmation_before")),
        "the note names the rule that fired: {:?}",
        facts.review_note
    );
    let reviewed = world.records("task.reviewed");
    let record = reviewed.last().expect("the bounce");
    assert_eq!(record["quality"], false);
    assert_eq!(record["refusal_kind"], "classifier_trip");
    let routed = world
        .store
        .routed_task(world.task)
        .expect("ledger")
        .expect("the task");
    assert_eq!((routed.revisions, routed.quality_rejections), (1, 0));
    // Re-dispatched on its base with the whole brief: no handoff is asked
    // for, since nothing is committed to seal one from.
    let redispatch = world.dispatch_auto().expect("re-dispatched");
    assert_eq!(redispatch["base"], base.as_str(), "{redispatch}");
    let row = world.job(redispatch["remote_job"].as_str().expect("a job"));
    let prompt = row.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(prompt.starts_with("Fix the parser."), "{prompt}");
    assert!(!prompt.contains("Do NOT redo the work"), "{prompt}");
    assert!(prompt.ends_with(HANDOFF_FOOTER), "{prompt}");
}

/// A clean empty exit with no classifier's ask in its log or report is a
/// `NoProgress`: the ordinary quality rejection, counting the revision and
/// the quality rejection both, so a lazy empty exit is never excused.
#[test]
fn an_empty_exit_without_a_classifier_is_no_progress_and_counts_against_quality() {
    let world = World::new("empty_exit_no_progress", "Fix the parser.");
    world.contract(&[dir_lease("src")], true);
    let said = world.dispatch().expect("delivered with its context");
    let base = said["base"].as_str().expect("its base").to_string();
    let (job, epoch, _) = world.lease();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &base, &[], "nothing to do")),
    );
    world.finish(&meta, &log, &[]);
    let collected = world.collect();
    let [(id, Collected::Unclaimed(why))] = collected.as_slice() else {
        panic!("unclaimed: {collected:?}");
    };
    assert_eq!(id, &job);
    assert!(why.contains("its delivery's base"), "{why}");
    let facts = world.facts();
    assert_eq!(facts.state, "revise");
    assert_eq!(facts.revisions, 1);
    assert!(!facts.draft_only);
    let reviewed = world.records("task.reviewed");
    let record = reviewed.last().expect("the bounce");
    assert!(
        record.get("quality").is_none(),
        "a judged refusal counts against quality: {record}"
    );
    let routed = world
        .store
        .routed_task(world.task)
        .expect("ledger")
        .expect("the task");
    assert_eq!((routed.revisions, routed.quality_rejections), (1, 1));
    // The whole brief comes back, as for any judged revision.
    let redispatch = world.dispatch_auto().expect("re-dispatched");
    assert_eq!(redispatch["base"], base.as_str(), "{redispatch}");
    let row = world.job(redispatch["remote_job"].as_str().expect("a job"));
    let prompt = row.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(prompt.starts_with("Fix the parser."), "{prompt}");
    assert!(!prompt.contains("Do NOT redo the work"), "{prompt}");
}
