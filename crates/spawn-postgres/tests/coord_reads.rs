//! Coordination records read back on a real PostgreSQL
//! (`SPAWN_TEST_DATABASE_URL`): a task's latest contract with the bundle its
//! session held before it; any contract, decision or sealed handoff by its
//! digest (the fallback of `spawn context show`); what a context bundle
//! folds, in pages in a bundle's order; and the delivery rows and mission news that carry a contract and
//! a handoff to the dispatcher; and where a task's checkpoint stands
//! against main, which its touched paths are measured from: the latest
//! merge since the revision that named its contract's base, so a revision
//! naming a new base is measured from it and one keeping the base keeps the
//! merge.

use serde_json::json;
use spawn_core::coord::LeaseMode::Exclusive;
use spawn_core::coord::{
    Canonical, DecisionRecord, HandoffPacket, Sha256, Sibling, Subject, Supersedes, TaskContract,
    Text,
};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{
    BundleTotals, ContextRecord, HeldContract, PostgresStore, ReviewAttribution,
    TaskAcceptanceEvidence, TaskMerge, evidence_record_digest,
};

mod common;
use common::coord::{PACKET, contract, lease};
use common::{admin, store};

const SOURCE: &str = "/tmp/spawn-coord-repo";

fn mission(store: &PostgresStore) -> i64 {
    store
        .mission_add("reads", &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

/// A task of `mission` on a worker of its own (`worker`).
fn task(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", worker, worker, "default")
        .expect("a task")
}

fn decision(about: Subject, said: &str) -> DecisionRecord {
    DecisionRecord {
        about,
        text: Text::new(said).expect("a decision's text"),
        supersedes: Supersedes::Nothing {},
    }
}

/// The golden packet, sealed for `task` under `held`, its latest contract.
fn packet(task: i64, held: &TaskContract) -> HandoffPacket {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    packet.contract = held.digest().expect("a digest");
    packet
}

#[test]
fn a_tasks_latest_contract_reads_back_with_the_bundle_held_before_it() {
    let (store, _schema) = store("coord_reads_held");
    let m = mission(&store);
    let t = task(&store, m, "held");
    assert_eq!(store.task_contract_held(t).expect("read"), None);
    let first = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&first).expect("revision 1");
    assert_eq!(
        store.task_contract_held(t).expect("read"),
        Some(HeldContract {
            revision: 1,
            digest: first.digest().expect("a digest"),
            contract: first.clone(),
            prior_bundle: None,
        })
    );
    let mut second = contract(t, m, SOURCE, 2, &[lease("src/b/", Exclusive)]);
    second.context.bundle = Sha256::of(b"the bundle of revision 2");
    store.task_contract(&second).expect("revision 2");
    let held = store
        .task_contract_held(t)
        .expect("read")
        .expect("a contract");
    assert_eq!((held.revision, &held.contract), (2, &second));
    assert_eq!(held.prior_bundle, Some(first.context.bundle));
    held.check(t).expect("its recorded digest");
    assert!(held.check(t + 1).is_err());
}

#[test]
fn a_contract_a_decision_and_a_sealed_handoff_are_found_by_their_digest() {
    let (store, _schema) = store("coord_reads_digest");
    let m = mission(&store);
    let t = task(&store, m, "digest");
    let contracted = contract(t, m, SOURCE, 1, &[]);
    store.task_contract(&contracted).expect("contracted");
    let decided = decision(Subject::Mission { id: m }, "Keep the quote.");
    store.decision_record(&decided).expect("decided");
    store.task_delivered(t, 1).expect("delivered");
    let sealed = packet(t, &contracted);
    assert!(store.task_reported_handoff(&sealed).expect("sealed"));
    for (digest, record) in [
        (
            contracted.digest().expect("a digest"),
            ContextRecord::Contract(contracted),
        ),
        (
            decided.digest().expect("a digest"),
            ContextRecord::Decision(decided),
        ),
        (
            sealed.digest().expect("a digest"),
            ContextRecord::Handoff(sealed),
        ),
    ] {
        let found = store.context_record(&digest).expect("read");
        assert_eq!(found.as_ref(), Some(&record), "{digest}");
        let bytes = record.encode().expect("canonical bytes");
        assert_eq!(Sha256::of(&bytes), digest, "rebuilt byte for byte");
    }
    assert_eq!(
        store.context_record(&Sha256::of(b"nothing")).expect("read"),
        None
    );
}

#[test]
fn a_bundle_folds_the_decisions_in_force_and_the_other_tasks_leases_in_pages() {
    let (store, _schema) = store("coord_reads_bundle");
    let m = mission(&store);
    let [holder, asker, other] = ["holder", "asker", "other"].map(|w| task(&store, m, w));
    store
        .task_contract(&contract(
            holder,
            m,
            SOURCE,
            1,
            &[lease("src/a/", Exclusive), lease("docs/b.md", Exclusive)],
        ))
        .expect("holder");
    let fleet = decision(Subject::Fleet {}, "One host.");
    let mission_wide = decision(Subject::Mission { id: m }, "No schema change.");
    let for_asker = decision(Subject::Task { id: asker }, "Ask first.");
    let for_other = decision(Subject::Task { id: other }, "Not yours.");
    for decided in [&fleet, &mission_wide, &for_asker, &for_other] {
        store.decision_record(decided).expect("decided");
    }
    assert_eq!(
        store.mission_source(m).expect("read").as_deref(),
        Some(SOURCE)
    );
    let mut expected: Vec<Sha256> = [&fleet, &mission_wide, &for_asker]
        .map(|decided| decided.digest().expect("a digest"))
        .to_vec();
    expected.sort();
    // A file sorts before a directory, as a bundle sorts its siblings.
    let siblings = [
        Sibling {
            task: holder,
            lease: lease("docs/b.md", Exclusive),
        },
        Sibling {
            task: holder,
            lease: lease("src/a/", Exclusive),
        },
    ];
    let read = |task: i64| {
        store.fold_bundle(m, task, |source| {
            let said = |error: spawn_core::port::StoreError| error.to_string();
            // Page by page: one at a time, then past the end.
            let pages = (
                source.decisions(0, 2).map_err(said)?,
                source.decisions(2, 2).map_err(said)?,
                source.siblings(0, 1).map_err(said)?,
                source.siblings(1, 5).map_err(said)?,
                source.handoffs(0, 5).map_err(said)?,
            );
            Ok((
                source.mission_text.clone(),
                source.through_event,
                source.totals,
                pages,
            ))
        })
    };
    let (text, through_event, totals, pages) = read(asker).expect("read");
    assert_eq!(text, "reads");
    assert!(through_event > 0);
    assert_eq!(
        totals,
        BundleTotals {
            decisions: 3,
            siblings: 2,
            facts: 0,
        }
    );
    assert_eq!(pages.0, expected[..2]);
    assert_eq!(pages.1, expected[2..]);
    assert_eq!(pages.2, siblings[..1]);
    assert_eq!(pages.3, siblings[1..]);
    assert!(pages.4.is_empty(), "no handoff sealed yet");
    let (_, _, own, pages) = read(holder).expect("read");
    assert_eq!(own.siblings, 0, "a task is no sibling of itself");
    assert!(pages.2.is_empty() && pages.3.is_empty());
    assert!(read_none(&store, m + 1000));
    assert!(store.mission_source(m + 1000).is_err());
}

/// Whether a fold of mission `mission`'s bundle is refused for want of the
/// mission.
fn read_none(store: &PostgresStore, mission: i64) -> bool {
    store
        .fold_bundle(mission, 0, |_| Ok(()))
        .is_err_and(|error| error == format!("no mission {mission}"))
}

#[test]
fn delivery_rows_carry_the_contract_and_news_the_sealed_handoff() {
    let (store, _schema) = store("coord_reads_rows");
    let m = mission(&store);
    let [contracted, plain] = ["rows", "plain"].map(|w| task(&store, m, w));
    let recorded = contract(contracted, m, SOURCE, 1, &[]);
    store.task_contract(&recorded).expect("contracted");
    let rows = store.delivery_rows().expect("rows");
    let row = |task: i64| {
        rows.as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"].as_i64() == Some(task))
            .expect("the row")
            .clone()
    };
    let held: HeldContract =
        serde_json::from_value(row(contracted)["contract"].clone()).expect("a held contract");
    assert_eq!(held.contract, recorded);
    held.check(contracted).expect("its digest");
    assert!(row(plain)["contract"].is_null());
    store.task_delivered(contracted, 1).expect("delivered");
    store.task_delivered(plain, 2).expect("delivered");
    let sealed = packet(contracted, &recorded);
    assert!(store.task_reported_handoff(&sealed).expect("sealed"));
    assert!(store.task_reported(plain, "prose").expect("prose"));
    let news = store.mission_news().expect("news");
    let report = |task: i64| {
        news["reports"]
            .as_array()
            .expect("reports")
            .iter()
            .find(|report| report["id"].as_i64() == Some(task))
            .expect("the report")
            .clone()
    };
    let cited = report(contracted);
    assert_eq!(
        cited["handoff"]["digest"],
        json!(sealed.digest().expect("a digest").to_string())
    );
    assert_eq!(
        cited["handoff"]["outcome"],
        serde_json::to_value(&sealed.outcome).expect("an outcome")
    );
    assert!(report(plain)["handoff"].is_null());
}

/// A checkpoint `commit` of `task`'s session, taken for `reason`.
fn checkpoint(store: &PostgresStore, ids: &(String, String), commit: char, why: CheckpointReason) {
    store
        .append(NewEvent {
            agent_id: AgentId::new(ids.0.clone()).expect("an agent"),
            session_id: SessionId::new(ids.1.clone()).expect("a session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("commit:{}", commit.to_string().repeat(40))),
            kind: EventKind::ArtifactCommitted {
                reason: why,
                artifact: ArtifactRef {
                    project: "missions".to_string(),
                    branch: BranchName::new(ids.0.clone()).expect("a branch"),
                    commit: CommitId::new(commit.to_string().repeat(40)).expect("a commit"),
                },
                files: Vec::new(),
            },
        })
        .expect("a checkpoint");
}

#[test]
fn a_checkpoint_is_measured_from_the_main_its_latest_merge_since_the_contract_took_in() {
    let (store, schema) = store("coord_reads_merge");
    let m = mission(&store);
    let t = task(&store, m, "merge");
    let row = admin(&schema)
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&t],
        )
        .expect("the task");
    let ids: (String, String) = (row.get(0), row.get(1));
    let at = |commit: char| commit.to_string().repeat(40);
    // A merge and a checkpoint before the task's contract are not its own.
    checkpoint(&store, &ids, 'a', CheckpointReason::BaseMerged);
    checkpoint(&store, &ids, 'b', CheckpointReason::TurnStopped);
    store
        .task_contract(&contract(t, m, SOURCE, 1, &[]))
        .expect("contracted");
    assert_eq!(
        store.task_merge(t, &at('b')).expect("read"),
        TaskMerge::Unmerged,
        "an ordinary checkpoint never stands in for the contract's base"
    );
    checkpoint(&store, &ids, 'c', CheckpointReason::TurnStopped);
    assert_eq!(
        store.task_merge(t, &at('c')).expect("read"),
        TaskMerge::Unmerged
    );
    checkpoint(&store, &ids, 'd', CheckpointReason::BaseMerged);
    checkpoint(&store, &ids, 'e', CheckpointReason::TurnStopped);
    assert_eq!(
        store.task_merge(t, &at('e')).expect("read"),
        TaskMerge::Merged(at('d')),
        "the second turn is measured from the main the merge took in"
    );
    assert_eq!(
        store.task_merge(t, &at('c')).expect("read"),
        TaskMerge::Unmerged,
        "a merge after the checkpoint does not count for it"
    );
    assert_eq!(
        store.task_merge(t, &at('f')).expect("read"),
        TaskMerge::UnknownCheckpoint,
        "a checkpoint the session never took is refused, never guessed"
    );
}

#[test]
fn a_revision_naming_a_new_base_is_measured_from_it_and_one_keeping_it_from_the_merge() {
    let (store, schema) = store("coord_reads_rebase");
    let m = mission(&store);
    let t = task(&store, m, "rebase");
    let row = admin(&schema)
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&t],
        )
        .expect("the task");
    let ids: (String, String) = (row.get(0), row.get(1));
    let at = |commit: char| commit.to_string().repeat(40);
    let revision = |n: u32, goal: &str, base: Option<char>| {
        let mut next = contract(t, m, SOURCE, n, &[]);
        next.goal = Text::new(goal).expect("a goal");
        if let Some(commit) = base {
            next.base.commit = CommitId::new(at(commit)).expect("a commit");
        }
        store.task_contract(&next).expect("a revision");
    };
    revision(1, "first", None);
    checkpoint(&store, &ids, 'a', CheckpointReason::BaseMerged);
    checkpoint(&store, &ids, 'b', CheckpointReason::TurnStopped);
    assert_eq!(
        store.task_merge(t, &at('b')).expect("read"),
        TaskMerge::Merged(at('a'))
    );
    revision(2, "the text only", None);
    assert_eq!(
        store.task_merge(t, &at('b')).expect("read"),
        TaskMerge::Merged(at('a')),
        "a revision keeping the base keeps the main the merge took in"
    );
    revision(3, "a new base", Some('f'));
    checkpoint(&store, &ids, 'c', CheckpointReason::TurnStopped);
    assert_eq!(
        store.task_merge(t, &at('c')).expect("read"),
        TaskMerge::Unmerged,
        "a merge before the new base was named does not stand in for it"
    );
    checkpoint(&store, &ids, 'd', CheckpointReason::BaseMerged);
    checkpoint(&store, &ids, 'e', CheckpointReason::TurnStopped);
    revision(4, "the text again", Some('f'));
    assert_eq!(
        store.task_merge(t, &at('e')).expect("read"),
        TaskMerge::Merged(at('d')),
        "a merge after the new base counts, through a revision keeping it"
    );
}

fn record_gate_chain_snapshots(
    store: &PostgresStore,
    base: &spawn_core::coord::BaseRef,
    handoff_commit: &CommitId,
    merge_commit: &str,
) -> (Sha256, String, String) {
    let base_snap_str = base.snapshot.to_string();
    let h1_snap_str = Sha256::of(b"handoff-snap").to_string();
    let merge_snap = Sha256::of(b"merged-snap");
    let base_tree = Sha256::of(b"base-tree").to_string();
    let h1_tree = Sha256::of(b"handoff-tree").to_string();
    let merge_tree = Sha256::of(b"merged-tree").to_string();
    store
        .record_snapshot(
            &base_snap_str,
            base.commit.as_str(),
            &base_tree,
            &[],
            "spawn",
            1,
        )
        .expect("base snapshot");
    store
        .record_snapshot(
            &h1_snap_str,
            handoff_commit.as_str(),
            &h1_tree,
            std::slice::from_ref(&base_snap_str),
            "spawn",
            2,
        )
        .expect("handoff snapshot");
    store
        .record_snapshot(
            &merge_snap.to_string(),
            merge_commit,
            &merge_tree,
            &[base_snap_str, h1_snap_str],
            "spawn",
            3,
        )
        .expect("merged snapshot");
    (merge_snap, base_tree, merge_tree)
}

#[test]
fn chain_evidences_read_in_repeatable_read_and_resolve_d6_merge_candidate() {
    let (store, _schema) = store("coord_reads_chain_gate");
    let m = store
        .mission_add("gated chain", &json!([SOURCE]), "human")
        .expect("mission");
    store
        .mission_configure(m, Some("/bin/true"), "gate", None, None, &[])
        .expect("gate mode");
    let t = task(&store, m, "gate-worker");
    let mut c1 = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    c1.base.commit = CommitId::new("a".repeat(40)).expect("base commit");
    c1.base.snapshot = Sha256::of(b"base-snap");
    store.task_contract(&c1).expect("contracted");
    store.task_delivered(t, 1).expect("delivered");
    let mut h1 = packet(t, &c1);
    h1.commit = CommitId::new("b".repeat(40)).expect("handoff commit");
    let h1_digest = h1.digest().expect("handoff digest");
    assert!(store.task_reported_handoff(&h1).expect("reported"));

    let merge_commit = "c".repeat(40);
    let (merge_snap, base_tree, merge_tree) =
        record_gate_chain_snapshots(&store, &c1.base, &h1.commit, &merge_commit);

    let ctx = store
        .task_signing_context(t)
        .expect("signing ctx query")
        .expect("signing ctx");
    assert_eq!(ctx.handoff_digest, h1_digest);
    assert_eq!(ctx.producer, format!("agent_worker_gate_worker_{t}"));
    assert_eq!(ctx.handoff_base, c1.base);
    assert_eq!(ctx.handoff_base_tree, base_tree);

    let verifier_digest = Sha256::of(b"gate-harness");
    let dummy_sig = "A".repeat(86);
    let mut gate_rec = json!({
        "type": "task.gated",
        "id": t,
        "verdict": "accepted",
        "revision": ctx.revisions,
        "base": c1.base.commit.as_str(),
        "candidate": merge_commit,
        "handoff_commit": h1.commit.as_str(),
        "handoff_digest": h1_digest.to_string(),
        "verifier": "gate-node-1",
        "verifier_digest": verifier_digest.to_string(),
        "log": "bearer secret-token-abc ok",
    });
    let expected_evidence_digest =
        evidence_record_digest("task.gated", &gate_rec).expect("pre-sig digest");
    gate_rec["attestation_signature"] = json!(dummy_sig);
    store.integrator_record(&gate_rec).expect("gate recorded");

    let ev = store
        .task_chain_evidences(&[t, t + 999])
        .expect("evidences");
    assert_eq!(ev.len(), 2);
    assert!(ev[1].is_none());
    let got = ev[0].as_ref().expect("task evidence");
    assert_eq!(got.base_tree, base_tree);
    assert_eq!(got.judged_base, c1.base);
    assert_eq!(got.judged_base_tree, base_tree);
    assert_eq!(got.result_commit.as_str(), "c".repeat(40));
    assert_eq!(got.result_snapshot, merge_snap);
    assert_eq!(got.result_tree, merge_tree);
    assert_eq!(got.result_parents.len(), 2);
    assert_eq!(
        got.acceptance,
        TaskAcceptanceEvidence::Gate {
            verifier: "gate-node-1".to_string(),
            verifier_digest,
            evidence_digest: expected_evidence_digest,
            signature: "A".repeat(86),
        }
    );
}

fn setup_reported_review_task(
    store: &PostgresStore,
    mission_id: i64,
    worker: &str,
    seed: u32,
) -> i64 {
    let t = task(store, mission_id, worker);
    let mut c = contract(
        t,
        mission_id,
        SOURCE,
        1,
        &[lease(&format!("src/task_{seed}.rs"), Exclusive)],
    );
    c.acceptance = spawn_core::coord::NonEmpty::new(vec![spawn_core::coord::Acceptance::Review {}])
        .expect("review acceptance");
    let suffix = char::from_digit(seed, 10).expect("digit");
    let h_char = char::from_digit(seed + 2, 10).expect("digit");
    c.base.commit = CommitId::new(suffix.to_string().repeat(40)).expect("base");
    c.base.snapshot = Sha256::of(format!("b-{t}").as_bytes());
    store.task_contract(&c).expect("contract");
    store.task_delivered(t, 1).expect("delivered");
    let mut h = packet(t, &c);
    h.commit = CommitId::new(h_char.to_string().repeat(40)).expect("handoff commit");
    assert!(store.task_reported_handoff(&h).expect("reported"));
    let base_snap = c.base.snapshot.to_string();
    let handoff_snap = Sha256::of(format!("h-{t}").as_bytes()).to_string();
    store
        .record_snapshot(
            &base_snap,
            c.base.commit.as_str(),
            &Sha256::of(b"bt").to_string(),
            &[],
            "spawn",
            1,
        )
        .expect("base snap");
    store
        .record_snapshot(
            &handoff_snap,
            h.commit.as_str(),
            &Sha256::of(b"ht").to_string(),
            &[base_snap],
            "spawn",
            2,
        )
        .expect("handoff snap");
    t
}

#[test]
fn spawn_task_review_binds_handoff_digest_and_legacy_review_is_unverified() {
    let (store, _schema) = store("coord_reads_chain_review");
    let m = mission(&store);
    let t_signed = setup_reported_review_task(&store, m, "rev-signed", 1);
    let t_legacy = setup_reported_review_task(&store, m, "rev-legacy", 2);

    let ctx = store
        .task_signing_context(t_signed)
        .expect("ctx query")
        .expect("ctx");
    let h_str = ctx.handoff_digest.to_string();
    let stale_digest = Sha256::of(b"stale-handoff").to_string();
    assert!(
        store
            .task_review_attributed(
                t_signed,
                true,
                "",
                Some(ctx.revisions),
                ReviewAttribution {
                    by: "alice",
                    handoff_digest: Some(&stale_digest),
                    attestation_signature: Some(&"B".repeat(86)),
                },
            )
            .is_err(),
        "mismatched handoff_digest must be refused by SQL"
    );

    let sig = "B".repeat(86);
    let pre_sig = json!({
        "type": "task.reviewed",
        "id": t_signed,
        "accepted": true,
        "note": "",
        "revision": ctx.revisions,
        "by": "alice",
        "handoff_digest": h_str,
    });
    let expected_digest = evidence_record_digest("task.reviewed", &pre_sig).expect("review digest");
    store
        .task_review_attributed(
            t_signed,
            true,
            "",
            Some(ctx.revisions),
            ReviewAttribution {
                by: "alice",
                handoff_digest: Some(&h_str),
                attestation_signature: Some(&sig),
            },
        )
        .expect("attributed signed review");
    assert!(
        store.task_review(t_legacy, true, "", None).is_err(),
        "unsigned legacy review on contracted task must be refused by SQL"
    );

    let evs = store
        .task_chain_evidences(&[t_signed, t_legacy])
        .expect("evidences");
    assert_eq!(
        evs[0].as_ref().expect("signed").acceptance,
        TaskAcceptanceEvidence::Review {
            reviewer: "alice".to_string(),
            evidence_digest: expected_digest,
            signature: sig,
        }
    );
    assert_eq!(
        evs[1].as_ref().expect("unreviewed").acceptance,
        TaskAcceptanceEvidence::Unverified
    );
}

fn setup_wave_task(
    store: &PostgresStore,
    mission_id: i64,
    worker: &str,
    lease_path: &str,
    base: &spawn_core::coord::BaseRef,
    handoff_commit: &CommitId,
) -> (i64, Sha256) {
    let tid = task(store, mission_id, worker);
    let mut c = contract(tid, mission_id, SOURCE, 1, &[lease(lease_path, Exclusive)]);
    c.base = base.clone();
    store.task_contract(&c).expect("contract");
    store.task_delivered(tid, 1).expect("delivered");
    let mut pkt = packet(tid, &c);
    pkt.commit = handoff_commit.clone();
    let digest = pkt.digest().expect("packet digest");
    assert!(store.task_reported_handoff(&pkt).expect("reported"));
    (tid, digest)
}

struct MultiWaveFixture {
    m0: CommitId,
    m1: CommitId,
    h2: CommitId,
    m2: CommitId,
    m0_snap: Sha256,
    m1_snap: Sha256,
    m1_tree: String,
}

fn record_multi_wave_snapshots(store: &PostgresStore) -> MultiWaveFixture {
    let m0 = CommitId::new("1".repeat(40)).expect("m0");
    let m1 = CommitId::new("2".repeat(40)).expect("m1");
    let h2 = CommitId::new("3".repeat(40)).expect("h2");
    let m2 = CommitId::new("4".repeat(40)).expect("m2");
    let (m0_snap, m1_snap, h2_snap, m2_snap) = (
        Sha256::of(b"mw-m0-snap"),
        Sha256::of(b"mw-m1-snap"),
        Sha256::of(b"mw-h2-snap"),
        Sha256::of(b"mw-m2-snap"),
    );
    let m0_tree = Sha256::of(b"mw-m0-tree").to_string();
    let m1_tree = Sha256::of(b"mw-m1-tree").to_string();
    let h2_tree = Sha256::of(b"mw-h2-tree").to_string();
    let m2_tree = Sha256::of(b"mw-m2-tree").to_string();
    for (snap, oid, tree, parents, rev) in [
        (
            m0_snap.to_string(),
            m0.as_str(),
            m0_tree.as_str(),
            vec![],
            1,
        ),
        (
            m1_snap.to_string(),
            m1.as_str(),
            m1_tree.as_str(),
            vec![m0_snap.to_string()],
            2,
        ),
        (
            h2_snap.to_string(),
            h2.as_str(),
            h2_tree.as_str(),
            vec![m0_snap.to_string()],
            3,
        ),
        (
            m2_snap.to_string(),
            m2.as_str(),
            m2_tree.as_str(),
            vec![m1_snap.to_string(), h2_snap.to_string()],
            4,
        ),
    ] {
        store
            .record_snapshot(&snap, oid, tree, &parents, "spawn", rev)
            .expect("record snap");
    }
    MultiWaveFixture {
        m0,
        m1,
        h2,
        m2,
        m0_snap,
        m1_snap,
        m1_tree,
    }
}

#[test]
fn task_chain_evidences_links_multi_wave_advanced_gate_base() {
    let (store, _schema) = store("coord_reads_multi_wave");
    let m = mission(&store);
    store
        .mission_configure(m, Some("/bin/true"), "gate", None, None, &[])
        .expect("gate mode");
    let fx = record_multi_wave_snapshots(&store);
    let m0_ref = spawn_core::coord::BaseRef {
        commit: fx.m0.clone(),
        snapshot: fx.m0_snap,
    };
    let (t1, pkt1_digest) = setup_wave_task(&store, m, "wave-w1", "src/w1.rs", &m0_ref, &fx.m1);
    let (t2, pkt2_digest) = setup_wave_task(&store, m, "wave-w2", "src/w2.rs", &m0_ref, &fx.h2);

    let vd = Sha256::of(b"mw-verifier").to_string();
    let sig = "C".repeat(86);
    for (tid, base, cand, hc, hd) in [
        (
            t1,
            fx.m0.as_str(),
            fx.m1.as_str(),
            fx.m1.as_str(),
            pkt1_digest.to_string(),
        ),
        (
            t2,
            fx.m1.as_str(),
            fx.m2.as_str(),
            fx.h2.as_str(),
            pkt2_digest.to_string(),
        ),
    ] {
        let ctx = store
            .task_signing_context(tid)
            .expect("signing ctx query")
            .expect("signing ctx");
        store
            .integrator_record(&json!({
                "type": "task.gated",
                "id": tid,
                "verdict": "accepted",
                "revision": ctx.revisions,
                "base": base,
                "candidate": cand,
                "handoff_commit": hc,
                "handoff_digest": hd,
                "verifier": "gate-node-mw",
                "verifier_digest": vd,
                "attestation_signature": sig,
            }))
            .expect("gate rec");
    }
    let evs = store.task_chain_evidences(&[t1, t2]).expect("evidences");
    let ev2 = evs[1].as_ref().expect("ev2");
    assert_eq!(ev2.held.contract.base.commit, fx.m0);
    assert_eq!(
        ev2.judged_base,
        spawn_core::coord::BaseRef {
            commit: fx.m1,
            snapshot: fx.m1_snap
        }
    );
    assert_eq!(ev2.judged_base_tree, fx.m1_tree);
    assert_eq!(ev2.result_commit, fx.m2);
    assert!(matches!(
        ev2.acceptance,
        TaskAcceptanceEvidence::Gate { .. }
    ));
}

#[test]
fn chain_evidences_combines_gate_and_review_and_checks_signed_handoff_review() {
    let (store, _schema) = store("coord_reads_gate_and_review");
    let m = store
        .mission_add("gated review chain", &json!([SOURCE]), "human")
        .expect("mission");
    store
        .mission_configure(m, Some("/bin/true"), "review", None, None, &[])
        .expect("review mode with gate");
    let t = task(&store, m, "mixed-worker");
    let mut c = contract(t, m, SOURCE, 1, &[lease("src/mix.rs", Exclusive)]);
    c.base.commit = CommitId::new("a".repeat(40)).expect("base");
    c.base.snapshot = Sha256::of(b"mix-base");
    store.task_contract(&c).expect("contracted");
    store.task_delivered(t, 1).expect("delivered");
    let mut h = packet(t, &c);
    h.commit = CommitId::new("b".repeat(40)).expect("handoff commit");
    let h_digest = h.digest().expect("handoff digest");
    assert!(store.task_reported_handoff(&h).expect("reported"));

    let merge_commit = "c".repeat(40);
    record_gate_chain_snapshots(&store, &c.base, &h.commit, &merge_commit);

    assert!(
        !store
            .has_signed_review_for_handoff(t, &h_digest, "agent_worker_mixed_worker")
            .expect("no review yet")
    );
    let rev_sig = "R".repeat(86);
    store
        .task_review_attributed(
            t,
            true,
            "",
            None,
            ReviewAttribution {
                by: "human-reviewer",
                handoff_digest: Some(&h_digest.to_string()),
                attestation_signature: Some(&rev_sig),
            },
        )
        .expect("signed review recorded");
    assert!(
        store
            .has_signed_review_for_handoff(t, &h_digest, "other-producer")
            .expect("signed review present")
    );
    assert!(
        !store
            .has_signed_review_for_handoff(t, &h_digest, " HUMAN-REVIEWER ")
            .expect("self-review excluded")
    );

    let ctx = store
        .task_signing_context(t)
        .expect("ctx query")
        .expect("ctx");
    let gate_sig = "G".repeat(86);
    let verifier_digest = Sha256::of(b"mix-harness");
    let mut gate_rec = json!({
        "type": "task.gated",
        "id": t,
        "verdict": "accepted",
        "revision": ctx.revisions,
        "base": c.base.commit.as_str(),
        "candidate": merge_commit,
        "handoff_commit": h.commit.as_str(),
        "handoff_digest": h_digest.to_string(),
        "verifier": "gate-mix",
        "verifier_digest": verifier_digest.to_string(),
    });
    let expected_gate_digest =
        evidence_record_digest("task.gated", &gate_rec).expect("gate digest");
    gate_rec["attestation_signature"] = json!(gate_sig);
    store.integrator_record(&gate_rec).expect("gate recorded");

    let ev = store
        .task_chain_evidence(t)
        .expect("query")
        .expect("evidence");
    assert!(matches!(
        ev.acceptance,
        TaskAcceptanceEvidence::GateAndReview {
            ref verifier,
            verifier_digest: vd,
            gate_evidence_digest: ged,
            ref gate_signature,
            ref reviewer,
            ref review_signature,
            ..
        } if verifier == "gate-mix"
            && vd == verifier_digest
            && ged == expected_gate_digest
            && gate_signature == &gate_sig
            && reviewer == "human-reviewer"
            && review_signature == &rev_sig
    ));
}

#[test]
fn contracted_task_refuses_unsigned_gate_record_and_landing_bound() {
    let (store, schema) = store("coord_reads_unsigned_gate");
    let mut client = admin(&schema);
    let m = store
        .mission_add("strict gate", &json!([SOURCE]), "human")
        .expect("mission");
    store
        .mission_configure(m, Some("/bin/true"), "gate", None, None, &[])
        .expect("gate mode");
    let t = setup_reported_review_task(&store, m, "unsigned-gate", 1);

    let unsigned = store.integrator_record(&json!({
        "type": "task.gated",
        "id": t,
        "verdict": "accepted",
        "revision": 0,
        "base": "1".repeat(40),
        "candidate": "3".repeat(40),
        "metric": "1.0",
    }));
    assert!(
        unsigned.is_err(),
        "contracted task cannot accept unsigned task.gated: {unsigned:?}"
    );
    let bound: bool = client
        .query_one("select spawn_task_landing_bound($1, $2)", &[&"spawn", &t])
        .expect("landing bound check")
        .get(0);
    assert!(
        !bound,
        "unsigned contracted task must never be landing-bound"
    );
}
