//! Consolidated coordination contract matrix (`coord_*` — golden canonical encoding, task
//! contracts & lease conflicts/handover/gate release, contracted assignment, decisions, sealed
//! handoffs, split edges & chain bundles, drift & workspace router, and context reads/folds).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use spawn_core::control::{ControlRecord, ReportBody, TaskDriftedRecord};
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{
    Blocker, Canonical, ContractSplitRef, DecisionRecord, DriftAction, DriftCause, Failure,
    HandoffPacket, IntentSpec, Invariant, NonEmpty, Outcome, RepoPath, Sha256, Subject, Supersedes,
    Text, Witness, WitnessOracle,
};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::{EventLog, StoreError};
use spawn_postgres::{
    Assignment, ContextRecord, ReviewAttribution, TaskMerge, evidence_record_digest,
};

mod common;
use common::coord::{PACKET, contract, lease, sealed};
use common::{admin, store};

const SRC: &str = "/tmp/spawn-coord-repo";
const PROSE: &str = "Say \"hi\" \\ then\n\ttab: é, 中文, 🚀";

fn path(p: &str) -> RepoPath {
    RepoPath::new(p).unwrap()
}
fn text<const N: usize>(s: &str) -> Text<N> {
    Text::new(s).unwrap()
}

#[test]
fn coord_golden_canonical_boundary_decisions_and_strict_stream_roundtrip() {
    let (store, _schema) = store("coord_golden_canon");
    let m = store.mission_add("Golden", &json!([SRC]), "human").unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w", "golden", "default")
        .unwrap();

    // Contract with escaping, non-ASCII, sorted leases & invariants round-trips with identical digest.
    let leases = [
        lease("src/é/", Exclusive),
        lease("src/a.rs", Shared),
        lease("src/a.rs", Exclusive),
        lease("Z/", Shared),
    ];
    let mut c = contract(t, m, SRC, 1, &leases);
    c.goal = text(PROSE);
    c.invariants.insert(Invariant::ProtectedPathsUntouched {
        list: Sha256::of(b"extra"),
    });
    store.task_contract(&c).unwrap();
    let held = store.task_contract_held(t).unwrap().unwrap();
    assert_eq!(
        (held.revision, held.digest, &held.contract),
        (1, c.digest().unwrap(), &c)
    );

    // Decisions across Mission, Task (superseding), and Fleet subjects.
    let d_m = DecisionRecord {
        about: Subject::Mission { id: m },
        text: text(PROSE),
        supersedes: Supersedes::Nothing {},
    };
    let d_t = DecisionRecord {
        about: Subject::Task { id: t },
        text: text("Drop: 中文"),
        supersedes: Supersedes::Decision {
            digest: d_m.digest().unwrap(),
        },
    };
    let d_f = DecisionRecord {
        about: Subject::Fleet {},
        text: text("One host."),
        supersedes: Supersedes::Nothing {},
    };
    for d in [&d_m, &d_t, &d_f] {
        store.decision_record(d).unwrap();
    }
    assert!(matches!(
        store.context_record(&d_m.digest().unwrap()).unwrap(),
        Some(ContextRecord::Decision(_))
    ));

    // Sealed handoff with blockers & failure outcome round-trips through strict control_record_stream(true).
    store.task_delivered(t, 1).unwrap();
    let mut pkt = HandoffPacket::decode(PACKET).unwrap();
    pkt.task = t;
    pkt.contract = c.digest().unwrap();
    pkt.outcome = Outcome::Failed {
        failure: Failure::Infeasible { why: text(PROSE) },
    };
    let bpaths: BTreeSet<RepoPath> = ["src/é.rs", "Z/a"].map(path).into();
    pkt.open = vec![
        Blocker::Decision {
            question: text(PROSE),
        },
        Blocker::Lease {
            paths: NonEmpty::new(bpaths).unwrap(),
        },
        Blocker::Dependency { task: 611 },
        Blocker::Environment {
            what: text("no GPU"),
        },
    ];
    assert!(store.task_reported_handoff(&pkt).unwrap());
    let stream = store.control_record_stream(true).unwrap();
    assert!(stream.0.iter().any(|(_, _, r)| matches!(r, ControlRecord::TaskReported(rep) if matches!(rep.body(), Ok(ReportBody::Packet { .. })))));
}

#[test]
fn coord_contracted_assign_lease_conflicts_handover_gate_and_split_bundles() {
    let (store, _schema) = store("coord_leases_handover");
    let m = store.mission_add("Leases", &json!([SRC]), "human").unwrap();
    store
        .mission_configure(m, Some("/s"), "review", None, None, &[])
        .unwrap();

    // Atomic contracted assign creates task + contract together; overlapping exclusive lease refused.
    let c1_res = store
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "w1", "work 1", "default"),
            |id| Ok(contract(id, m, SRC, 1, &[lease("src/a/", Exclusive)])),
        )
        .unwrap();
    let t1 = c1_res.task;
    assert!(
        store
            .task_assign_contracted(
                &Assignment::new(m, "ephemeral", "w2", "work 2", "default"),
                |id| { Ok(contract(id, m, SRC, 1, &[lease("src/a/sub.rs", Exclusive)])) }
            )
            .is_err()
    );

    // Accepting releases leases so the next task can acquire them.
    store.task_delivered(t1, 1).unwrap();
    assert_eq!(
        store
            .contracted_tasks_held(&format!("session_worker_w1_{t1}"))
            .unwrap(),
        vec![t1]
    );
    let held1 = store.task_contract_held(t1).unwrap().unwrap();
    let pkt1 = sealed(t1, &held1.contract);
    assert!(store.task_reported_handoff(&pkt1).unwrap());
    assert!(store.task_review(t1, true, "unattributed", None).is_err());
    let pkt1_dig = pkt1.digest().unwrap();
    let hd = pkt1_dig.to_string();
    let sig = "A".repeat(86);
    let base_s = held1.contract.base.snapshot.to_string();
    store
        .record_snapshot(
            &base_s,
            held1.contract.base.commit.as_str(),
            &format!("sha256:{}", "e".repeat(64)),
            &[],
            "spawn-coord-repo",
            1,
        )
        .unwrap();
    store
        .record_snapshot(
            &format!("sha256:{}", "f".repeat(64)),
            pkt1.commit.as_str(),
            &format!("sha256:{}", "e".repeat(64)),
            &[base_s],
            "spawn-coord-repo",
            2,
        )
        .unwrap();
    store
        .task_review_attributed(
            t1,
            true,
            "lgtm",
            None,
            ReviewAttribution {
                by: "rev-a",
                handoff_digest: Some(&hd),
                attestation_signature: Some(&sig),
            },
        )
        .unwrap();
    assert!(
        store
            .has_signed_review_for_handoff(t1, &pkt1_dig, &format!("agent_worker_w1_{t1}"))
            .unwrap()
    );
    // Cancel or land releases exclusive leases for the next task.
    store.task_cancel(t1).unwrap();
    assert_followup_lease_and_bundle(&store, m, t1);
}

fn assert_followup_lease_and_bundle(store: &spawn_postgres::PostgresStore, m: i64, t1: i64) {
    let t2 = store
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "w3", "work 3", "default"),
            |id| Ok(contract(id, m, SRC, 1, &[lease("src/a/sub.rs", Exclusive)])),
        )
        .unwrap()
        .task;
    let c2 = store.task_contract_held(t2).unwrap().unwrap();
    assert!(matches!(
        store.context_record(&c2.digest).unwrap(),
        Some(ContextRecord::Contract(_))
    ));

    // Chain bundle + evidence digest + fold_bundle + task_merge checkpoint baseline.
    let bundle = json!({"task": t2, "chain": [t1, t2]});
    let ev_dig = evidence_record_digest("bundle", &bundle)
        .unwrap()
        .to_string();
    store.save_chain_bundle(t2, &ev_dig, &bundle).unwrap();
    assert_eq!(
        store
            .get_chain_bundles(&[t2])
            .unwrap()
            .get(&t2)
            .map(|(_, b)| b),
        Some(&bundle)
    );
    let (fp_dig, fp_sha) = store
        .get_chain_bundle_fingerprints(&[t2])
        .unwrap()
        .get(&t2)
        .cloned()
        .unwrap();
    assert_eq!(fp_dig, ev_dig);
    assert_eq!(fp_sha.len(), 64);
    assert_eq!(
        store.get_chain_bundle_fingerprints(&[t2]).unwrap().get(&t2),
        Some(&(fp_dig.clone(), fp_sha.clone()))
    );
    let mutated = json!({"task": t2, "chain": [t1, t2], "tampered": true});
    store.save_chain_bundle(t2, &ev_dig, &mutated).unwrap();
    let (_, fp_sha2) = store
        .get_chain_bundle_fingerprints(&[t2])
        .unwrap()
        .get(&t2)
        .cloned()
        .unwrap();
    assert_ne!(fp_sha, fp_sha2);
    store.save_chain_bundle(t2, &ev_dig, &bundle).unwrap();
    store.fold_bundle(m, t2, |_src| Ok(())).unwrap();

    let cp_commit = "a".repeat(40);
    let agent2 = format!("agent_worker_w3_{t2}");
    store
        .append(NewEvent {
            agent_id: AgentId::new(&agent2).unwrap(),
            session_id: SessionId::new(format!("session_worker_w3_{t2}")).unwrap(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("cp-coord".into()),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: ArtifactRef {
                    project: "missions".into(),
                    branch: BranchName::new(&agent2).unwrap(),
                    commit: CommitId::new(cp_commit.clone()).unwrap(),
                },
                files: vec![],
            },
        })
        .unwrap();
    store.task_delivered(t2, 2).unwrap();
    assert!(!matches!(
        store.task_merge(t2, &cp_commit).unwrap(),
        TaskMerge::UnknownCheckpoint
    ));
    assert_eq!(store.mission_source(m).unwrap().as_deref(), Some(SRC));
    assert!(store.delivery_rows().unwrap().is_array());
}

#[test]
fn coord_drift_valid_digests_idempotency_and_coordinator_view_inputs() {
    let (store, schema) = store("coord_drift_matrix");
    let mut db = admin(&schema);
    let m = store.mission_add("Drift", &json!([SRC]), "human").unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w1", "drift work", "default")
        .unwrap();
    let c1 = contract(t, m, SRC, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&c1).unwrap();
    let d1 = c1.digest().unwrap();

    // Shared-lease-only revision extends valid_digests without retiring prior revision.
    let c2 = contract(
        t,
        m,
        SRC,
        2,
        &[lease("src/a/", Exclusive), lease("docs/x.md", Shared)],
    );
    store.task_contract(&c2).unwrap();
    let (from, to) = ("a".repeat(40), "b".repeat(40));
    let mk_drift = |event: i64| TaskDriftedRecord {
        id: t,
        contract: d1,
        cause: DriftCause::MainMoved {
            from: CommitId::new(from.clone()).unwrap(),
            to: CommitId::new(to.clone()).unwrap(),
            event,
        },
        action: DriftAction::Rebase {
            paths: NonEmpty::new(BTreeSet::from([path("src/a/lib.rs")])).unwrap(),
        },
        extra: BTreeMap::new(),
    };
    // Unrecorded landing refused; after source_moved, drift records idempotently.
    assert!(store.task_drifted(&mk_drift(999_999)).is_err());
    store.source_moved(SRC, &from, &to).unwrap();
    let move_ev: i64 = db.query_one("select max(id) from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='source.moved'", &[]).unwrap().get(0);
    let ev1 = store.task_drifted(&mk_drift(move_ev)).unwrap();
    let ev2 = store.task_drifted(&mk_drift(move_ev)).unwrap();
    assert_eq!(ev1, ev2);
    assert_eq!(store.pending_drifts().unwrap().len(), 1);
    assert!(!store.lease_holders(SRC, t + 999).unwrap().is_empty());
    assert!(store.coordinator_view_inputs().unwrap().is_object());
    assert!(store.replay_episodes(Some(m), true).unwrap().1.is_object());

    // Refold preserves valid_digests and pending drifts; cancelling clears them.
    db.batch_execute("select spawn_control_refold()").unwrap();
    assert_eq!(store.pending_drifts().unwrap().len(), 1);
    store.task_cancel(t).unwrap();
    assert!(store.pending_drifts().unwrap().is_empty());
}

#[test]
fn reissue_preserves_sealed_contract_as_revision_one() {
    let (store, schema) = store("reissue_preserves_contract");
    let mut db = admin(&schema);
    let m = store
        .mission_add("Reissue contract", &json!([SRC]), "human")
        .unwrap();
    let intent = IntentSpec {
        id: text("reissue-intent"),
        must_hold: NonEmpty::new(vec![text("keeps its contract")]).unwrap(),
        must_not: NonEmpty::new(vec![text("drops the contract")]).unwrap(),
        witnesses: NonEmpty::new(vec![
            Witness::Positive {
                id: text("p1"),
                claim: text("delivered"),
                oracle: Some(WitnessOracle::Check {
                    name: text("check-clippy"),
                }),
            },
            Witness::Counterexample {
                id: text("c1"),
                claim: text("empty delivery"),
                oracle: Some(WitnessOracle::Check {
                    name: text("check-clippy"),
                }),
            },
        ])
        .unwrap(),
        tightness_checks: Vec::new(),
    };
    let old = store
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "contracted", "contracted work", "default"),
            |id| {
                let mut c = contract(id, m, SRC, 1, &[lease("src/a/", Exclusive)]);
                c.goal = text("preserve contract across reissue");
                c.invariants.insert(Invariant::NoBuildTimeCode {});
                c.split_from = Some(ContractSplitRef {
                    parent_contract: Sha256::of(b"parent-contract"),
                    parent_depth: 0,
                    parent_budget: 2,
                    allocated_budget: 1,
                });
                c.intent = Some(intent.clone());
                Ok(c)
            },
        )
        .unwrap()
        .task;
    let old_held = store.task_contract_held(old).unwrap().unwrap();
    let new = store.task_reissue(old, &json!(["empty turn"])).unwrap();
    let new_held = store
        .task_contract_held(new)
        .unwrap()
        .expect("re-issued task carries the copied contract");
    assert_eq!(new_held.revision, 1);
    assert_eq!(new_held.contract.task, new);
    assert_eq!(new_held.contract.leases, old_held.contract.leases);
    assert_eq!(new_held.contract.invariants, old_held.contract.invariants);
    assert_eq!(new_held.contract.intent, old_held.contract.intent);
    assert_eq!(new_held.contract.acceptance, old_held.contract.acceptance);
    assert_eq!(new_held.contract.goal, old_held.contract.goal);
    assert!(new_held.contract.split_from.is_none());
    assert_eq!(new_held.contract.digest().unwrap(), new_held.digest);
    let new_leases: i64 = db
        .query_one("select count(*) from coord_leases where task = $1", &[&new])
        .unwrap()
        .get(0);
    let old_leases: i64 = db
        .query_one("select count(*) from coord_leases where task = $1", &[&old])
        .unwrap()
        .get(0);
    assert_eq!(
        new_leases,
        i64::try_from(old_held.contract.leases.len()).unwrap()
    );
    assert_eq!(old_leases, 0);
    assert!(store.lease_holders(SRC, new).unwrap().is_empty());
}

#[test]
fn reissue_preserves_continues() {
    let (store, schema) = store("reissue_preserves_continues");
    let mut db = admin(&schema);
    let m = store
        .mission_add("Reissue continues", &json!([SRC]), "human")
        .unwrap();
    let predecessor = store
        .task_assign_as(&Assignment::new(
            m,
            "ephemeral",
            "predecessor",
            "predecessor work",
            "default",
        ))
        .unwrap();
    let continuing = store
        .task_assign_as(&Assignment::new(
            m,
            "ephemeral",
            "continuing",
            "continuing work",
            "default",
        ))
        .unwrap();
    db.execute(
        "update mission_tasks set continues = $1 where id = $2",
        &[&predecessor, &continuing],
    )
    .unwrap();
    let continued = store.task_reissue(continuing, &json!(["timeout"])).unwrap();
    let successor_continues: Option<i64> = db
        .query_one(
            "select continues from mission_tasks where id = $1",
            &[&continued],
        )
        .unwrap()
        .get(0);
    assert_eq!(successor_continues, Some(predecessor));
}

#[test]
fn reissue_and_reassign_preserve_direct_engine_metadata() {
    let (store, schema) = store("reissue_direct_engine_meta");
    let mut db = admin(&schema);
    let m = store
        .mission_add("Direct engine metadata", &json!([SRC]), "human")
        .unwrap();
    let direct = store
        .task_assign_as(&Assignment {
            pin: true,
            engine: Some("codex"),
            model_label: Some("gpt-5.4"),
            ..Assignment::new(m, "ephemeral", "direct", "direct engine work", "default")
        })
        .unwrap();
    let direct_new = store.task_reissue(direct, &json!(["timeout"])).unwrap();
    let row = db
        .query_one(
            "select engine, model_label, pinned from mission_tasks where id = $1",
            &[&direct_new],
        )
        .unwrap();
    assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some("codex"));
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("gpt-5.4"));
    assert!(row.get::<_, bool>(2));

    let prior = store
        .task_assign_as(&Assignment::new(
            m,
            "ephemeral",
            "prior",
            "prior work",
            "default",
        ))
        .unwrap();
    let reassigned_old = store
        .task_assign_as(&Assignment {
            engine: Some("codex"),
            model_label: Some("gpt-5.5"),
            ..Assignment::new(m, "ephemeral", "reassign", "reassign work", "default")
        })
        .unwrap();
    db.execute(
        "update mission_tasks set continues = $1 where id = $2",
        &[&prior, &reassigned_old],
    )
    .unwrap();
    store.task_delivered(reassigned_old, 1).unwrap();
    let reassigned = store
        .task_reassign(reassigned_old, Some("fresh worker"))
        .unwrap();
    let new_id = reassigned["task"].as_i64().unwrap();
    let row = db
        .query_one(
            "select engine, model_label, continues from mission_tasks where id = $1",
            &[&new_id],
        )
        .unwrap();
    assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some("codex"));
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("gpt-5.5"));
    assert_eq!(row.get::<_, Option<i64>>(2), Some(prior));
}

#[test]
fn task_signing_context_and_chain_evidence_carry_producer_model() {
    let (store, _schema) = store("producer_model_context");
    let m = store
        .mission_add("Producer model", &json!([SRC]), "human")
        .unwrap();
    let t = store
        .task_assign_contracted(
            &Assignment {
                engine: Some("codex"),
                model_label: Some("claude-sonnet-4-5"),
                ..Assignment::new(m, "ephemeral", "w", "model work", "default")
            },
            |id| Ok(contract(id, m, SRC, 1, &[lease("src/a/", Exclusive)])),
        )
        .unwrap()
        .task;
    let held = store.task_contract_held(t).unwrap().unwrap();
    let pkt = sealed(t, &held.contract);
    let base_s = held.contract.base.snapshot.to_string();
    store
        .record_snapshot(
            &base_s,
            held.contract.base.commit.as_str(),
            &format!("sha256:{}", "e".repeat(64)),
            &[],
            SRC,
            1,
        )
        .unwrap();
    store
        .record_snapshot(
            &format!("sha256:{}", "f".repeat(64)),
            pkt.commit.as_str(),
            &format!("sha256:{}", "e".repeat(64)),
            &[base_s],
            SRC,
            2,
        )
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported_handoff(&pkt).unwrap());
    let ctx = store.task_signing_context(t).unwrap().expect("context");
    assert_eq!(ctx.producer_model.as_deref(), Some("claude-sonnet-4-5"));
    let caveats = store.task_chain_evidences(&[t]).unwrap();
    let evidence = caveats.into_iter().next().unwrap().expect("evidence");
    assert_eq!(
        evidence.producer_model.as_deref(),
        Some("claude-sonnet-4-5")
    );
}

#[test]
fn contracted_assign_prelocks_source_and_works_for_supervisor() {
    let (store, schema) = store("coord_assign_lock");
    let m = store.mission_add("Sup", &json!([SRC]), "human").unwrap();
    let mut db = common::admin(schema.name());
    let (sql_m, inline_m): (i32, i32) = db
        .query_one(
            "select spawn_mission_lock_key($1), \
                    case when $1::bigint is null or $1 <= 0 then 0 \
                         when $1 <= 2147483647 then $1::integer \
                         else ((hashtext($1::text) & 2147483647) | 1) end",
            &[&m],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    let (sql_s, inline_s): (i32, i32) = db
        .query_one(
            "select spawn_coord_source_lock_key($1), (-1 - (hashtext($1::text) & 2147483647))",
            &[&SRC],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    assert_eq!((sql_m, sql_s), (inline_m, inline_s));

    // Mismatched contract source is rejected before spawn_task_contract and rolls back the assign.
    assert!(
        store
            .task_assign_contracted(
                &Assignment::new(m, "ephemeral", "bad-src", "wrong source", "default"),
                |id| {
                    Ok(contract(
                        id,
                        m,
                        "other-repo",
                        1,
                        &[lease("src/x/", Exclusive)],
                    ))
                },
            )
            .is_err()
    );
    let tasks: i64 = db
        .query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&m],
        )
        .unwrap()
        .get(0);
    assert_eq!(tasks, 0);

    // Supervisor role can also execute contracted assignment cleanly.
    let sup = common::login_store(schema.name(), "spawn_supervisor");
    let res = sup
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "sup-w", "supervisor task", "default"),
            |id| Ok(contract(id, m, SRC, 1, &[lease("src/sup/", Exclusive)])),
        )
        .unwrap();
    assert!(res.task > 0 && res.event > 0);
}

#[test]
fn fold_bundle_retries_structured_store_concurrency_error_and_keeps_single_prefix() {
    let (store, _schema) = store("coord_fold_retry");
    let m = store
        .mission_add("Fold retry", &json!([SRC]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w", "fold retry", "default")
        .unwrap();
    let attempts = std::cell::Cell::new(0u32);
    let result = store
        .fold_bundle(m, t, |_source| {
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            if attempt == 1 {
                Err(StoreError::BackendRetry {
                    message: "deadlock detected (40P01)".into(),
                    sqlstate: "40P01".into(),
                })
            } else {
                Ok(attempt)
            }
        })
        .expect("a structured BackendRetry must be retried inside fold_bundle");
    assert_eq!(result, 2);
    let message = store
        .fold_bundle(m, t, |_source| {
            Err::<(), StoreError>(StoreError::Backend("damaged bundle".into()))
        })
        .unwrap_err();
    assert_eq!(message, "storage backend failure: damaged bundle");
}
