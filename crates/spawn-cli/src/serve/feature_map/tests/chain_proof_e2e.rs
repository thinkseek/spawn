#![cfg(test)]

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode,
    LeasePath, NonEmpty, Outcome, RepoPath, Sha256, TaskContract, Text,
};
use spawn_core::id::CommitId;
use spawn_postgres::PostgresStore;

use super::read_map;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn-chain-proof-e2e-{tag}-{}-{nanos:x}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn feature_row<'a>(map: &'a Value, id: &str) -> &'a Value {
    map["missions"][0]["features"]
        .as_array()
        .expect("features array")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing feature {id} in {map}"))
}

fn record_signed_gate_for_file(
    store: &PostgresStore,
    mission_id: i64,
    worker: &str,
    rel_file: &str,
    base_hex: &str,
    cand_hex: &str,
) {
    let task_id = store
        .task_assign(
            mission_id,
            "ephemeral",
            worker,
            &format!("Implement {rel_file}"),
            "default",
        )
        .expect("assign task");
    let target = RepoPath::new(rel_file).expect("repo path");
    let base_commit = CommitId::new(base_hex).expect("base commit");
    let cand_commit = CommitId::new(cand_hex).expect("cand commit");
    let contract = TaskContract {
        task: task_id,
        revision: 1,
        mission: mission_id,
        source: Text::new("/tmp/spawn-chain-e2e-repo").expect("source"),
        base: BaseRef {
            commit: base_commit.clone(),
            snapshot: Sha256::of(format!("base-snap-{task_id}").as_bytes()),
        },
        goal: Text::new(format!("Deliver {rel_file}")).expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([FileLockLease {
            path: LeasePath::File(target.clone()),
            mode: LeaseMode::Exclusive,
        }]),
        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
        acceptance: NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance"),
        context: ContextRef {
            bundle: Sha256::of(format!("bundle-{task_id}").as_bytes()),
            through_event: 1,
        },
        split_from: None,
    };
    store.task_contract(&contract).expect("record contract");
    store.task_delivered(task_id, 1).expect("deliver task");

    let contract_digest = contract.digest().expect("contract digest");
    let handoff = HandoffPacket {
        task: task_id,
        contract: contract_digest,
        commit: cand_commit.clone(),
        outcome: Outcome::Done {},
        summary: Text::new("completed production change").expect("summary"),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched: BTreeSet::from([target]),
        open: Vec::new(),
    };
    let handoff_digest = handoff.digest().expect("handoff digest");
    assert!(
        store
            .task_reported_handoff(&handoff)
            .expect("report handoff"),
        "task should accept sealed handoff"
    );

    let gate_rec = json!({
        "type": "task.gated",
        "id": task_id,
        "verdict": "accepted",
        "revision": 0,
        "base": base_commit.as_str(),
        "candidate": cand_commit.as_str(),
        "handoff_commit": cand_commit.as_str(),
        "handoff_digest": handoff_digest.to_string(),
        "verifier": "gate-node-e2e",
        "verifier_digest": Sha256::of(b"gate-script").to_string(),
        "log": "all checks green",
        "attestation_signature": "S".repeat(86),
    });
    store
        .integrator_record(&gate_rec)
        .expect("record signed gate");
}

fn write_chain_features_fixture(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let backlog = dir.join("backlog");
    fs::create_dir_all(&backlog).expect("create backlog dir");
    let features_path = dir.join("features.json");
    fs::write(
        &features_path,
        json!({
            "features": [
                {
                    "id": "domain-root",
                    "title": "Root Domain",
                    "kind": "domain",
                    "files": []
                },
                {
                    "id": "leaf-a",
                    "title": "Leaf A",
                    "kind": "capability",
                    "parent": "domain-root",
                    "files": ["crates/core/src/a.rs"],
                    "relations": []
                },
                {
                    "id": "leaf-b",
                    "title": "Leaf B",
                    "kind": "capability",
                    "parent": "domain-root",
                    "files": ["crates/core/src/b.rs"],
                    "relations": [
                        {"kind": "depends_on", "target": "leaf-a"}
                    ]
                }
            ]
        })
        .to_string(),
    )
    .expect("write features.json");
    (backlog, features_path)
}

fn assert_stage1_pending(stage1: &Value) {
    assert_eq!(stage1["missions"][0]["graph"]["production_edges"], 1);
    assert_eq!(stage1["missions"][0]["graph"]["chain_verified_count"], 0);
    assert_eq!(stage1["missions"][0]["graph"]["chain_pending_count"], 3);
    assert_eq!(
        stage1["missions"][0]["graph"]["root_proof_hash"],
        Value::Null
    );
    assert_eq!(feature_row(stage1, "leaf-a")["chain_verified"], false);
    assert_eq!(feature_row(stage1, "leaf-b")["chain_verified"], false);
    assert_eq!(feature_row(stage1, "domain-root")["chain_verified"], false);
    assert_eq!(
        feature_row(stage1, "domain-root")["chain_proof"]["missing_children"],
        json!(["leaf-a", "leaf-b"])
    );
}

fn assert_stage2_partial(stage2: &Value) {
    assert_eq!(stage2["missions"][0]["graph"]["chain_verified_count"], 1);
    assert_eq!(stage2["missions"][0]["graph"]["chain_pending_count"], 2);
    assert_eq!(
        stage2["missions"][0]["graph"]["root_proof_hash"],
        Value::Null
    );
    assert_eq!(feature_row(stage2, "leaf-a")["chain_verified"], true);
    assert_eq!(
        feature_row(stage2, "leaf-a")["chain_proof"]["kind"],
        "verified"
    );
    assert!(
        feature_row(stage2, "leaf-a")["chain_proof"]["proof_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    assert_eq!(feature_row(stage2, "leaf-b")["chain_verified"], false);
    assert_eq!(
        feature_row(stage2, "domain-root")["chain_proof"]["missing_children"],
        json!(["leaf-b"])
    );
}

fn assert_stage3_complete(stage3: &Value) {
    assert_eq!(stage3["missions"][0]["graph"]["chain_verified_count"], 3);
    assert_eq!(stage3["missions"][0]["graph"]["chain_pending_count"], 0);
    assert!(
        stage3["missions"][0]["graph"]["root_proof_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    assert_eq!(feature_row(stage3, "leaf-b")["chain_verified"], true);
    assert_eq!(feature_row(stage3, "domain-root")["chain_verified"], true);
    assert_eq!(
        feature_row(stage3, "domain-root")["chain_proof"]["verified_children"],
        json!(["leaf-a", "leaf-b"])
    );
    assert_ne!(
        feature_row(stage3, "domain-root")["chain_proof"]["proof_hash"],
        feature_row(stage3, "leaf-a")["chain_proof"]["proof_hash"]
    );
    // Undefined legacy features without `verification` stay `undefined` in `single_truth`,
    // even when dummy `"S".repeat(86)` passes the legacy `gate_signed` SQL bool.
    assert_eq!(
        feature_row(stage3, "leaf-a")["single_truth"]["kind"],
        "undefined"
    );
    assert_eq!(
        feature_row(stage3, "leaf-b")["single_truth"]["kind"],
        "undefined"
    );
    assert!(
        stage3["missions"][0]["graph"]["single_truth_root_proof_hash"].is_null(),
        "undefined tree must not produce single_truth_root_proof_hash"
    );
}

#[test]
fn live_pg_chain_proofs_roll_up_bottom_up_in_three_stages() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_chain_e2e");
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("schema migrated");

    let dir = TempDir::new("pg-rollup");
    let (backlog, features_path) = write_chain_features_fixture(&dir.0);

    let mission_id = store
        .mission_add(
            "Chain Proof E2E",
            &json!(["/tmp/spawn-chain-e2e-repo"]),
            "human",
        )
        .expect("add mission");
    store
        .mission_configure(
            mission_id,
            Some("/bin/true"),
            "gate",
            None,
            Some(&json!({
                "backlog": backlog.display().to_string(),
                "resident": "rsi",
                "features": features_path.display().to_string(),
            })),
        )
        .expect("configure mission");

    let stage1 = read_map(&store, Some(mission_id), 50).expect("stage 1 read_map");
    assert_stage1_pending(&stage1);

    record_signed_gate_for_file(
        &store,
        mission_id,
        "worker-a",
        "crates/core/src/a.rs",
        &"a".repeat(40),
        &"b".repeat(40),
    );
    let stage2 = read_map(&store, Some(mission_id), 50).expect("stage 2 read_map");
    assert_stage2_partial(&stage2);

    record_signed_gate_for_file(
        &store,
        mission_id,
        "worker-b",
        "crates/core/src/b.rs",
        &"c".repeat(40),
        &"d".repeat(40),
    );
    let stage3 = read_map(&store, Some(mission_id), 50).expect("stage 3 read_map");
    assert_stage3_complete(&stage3);
}

fn test_spec(
    id: &str,
    kind: &str,
    parent: Option<&str>,
    file: Option<&str>,
    deps: &[&str],
    defined: bool,
) -> super::super::model::Spec {
    use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};

    super::super::model::Spec {
        id: id.to_string(),
        title: id.to_string(),
        summary: None,
        parent: parent.map(str::to_string),
        kind: kind.to_string(),
        tags: Vec::new(),
        files: file.into_iter().map(str::to_string).collect(),
        relations: deps
            .iter()
            .map(|target| super::super::model::Relation {
                kind: "depends_on".to_string(),
                target: (*target).to_string(),
                label: None,
            })
            .collect(),
        objectives: Vec::new(),
        sources: Vec::new(),
        verification: defined.then(|| FeatureVerificationSpec {
            check: FeatureCheck::Check {
                name: "tests".to_string(),
            },
            invariants: vec!["leases_respected".to_string()],
        }),
    }
}

fn sample_single_truth_specs() -> (Vec<super::super::model::Spec>, Vec<Value>) {
    let specs = vec![
        test_spec("domain-root", "domain", None, None, &[], false),
        test_spec(
            "leaf-a",
            "capability",
            Some("domain-root"),
            Some("crates/a/lib.rs"),
            &[],
            true,
        ),
        test_spec(
            "leaf-b",
            "capability",
            Some("domain-root"),
            Some("crates/b/lib.rs"),
            &["leaf-a"],
            true,
        ),
        test_spec(
            "leaf-undef",
            "capability",
            None,
            Some("crates/c/lib.rs"),
            &[],
            false,
        ),
        test_spec(
            "leaf-drift",
            "capability",
            None,
            Some("crates/d/lib.rs"),
            &[],
            false,
        ),
    ];
    let rows = vec![
        json!({"id": "domain-root", "live": false}),
        json!({"id": "leaf-a", "live": false}),
        json!({"id": "leaf-b", "live": false}),
        json!({"id": "leaf-undef", "live": false}),
        json!({"id": "leaf-drift", "live": true}),
    ];
    (specs, rows)
}

#[test]
fn single_truth_refuses_dummy_sigs_and_detects_live_drift() {
    use super::super::chain_proof::{RejectedTaskProof, SingleTruthContext, attach_single_truth};

    let (specs, mut rows) = sample_single_truth_specs();
    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let ctx = SingleTruthContext {
        verified_tasks: Vec::new(),
        rejected_tasks: vec![RejectedTaskProof {
            task_id: 10,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            reason: "verify_chain refused task #10: invalid_attestation_signature".to_string(),
        }],
        verification_error: None,
    };
    let summary = attach_single_truth(&specs, Some(&anchor), &ctx, &mut rows);
    assert_eq!(rows[3]["single_truth"], json!({"kind": "undefined"}));
    assert_eq!(rows[4]["single_truth"]["kind"], "unverified_live_drift");
    assert_eq!(rows[4]["single_truth"]["deploy_event"], 99);
    assert_eq!(rows[1]["single_truth"]["kind"], "unproven");
    assert!(
        rows[1]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("invalid_attestation_signature"))
    );
    assert_eq!(summary.undefined, 1);
    assert_eq!(summary.unproven, 3);
    assert_eq!(summary.unverified_live_drift, 1);
    assert!(summary.root_proof_hash.is_none());
}

#[test]
fn single_truth_rolls_up_dependencies_live_anchor_and_root_hash() {
    use spawn_core::coord::Sha256;

    use super::super::chain_proof::{
        SingleTruthContext, VerifiedTaskProof, attach_single_truth, merge_single_truth_into_graph,
    };

    let (specs, mut rows_partial) = sample_single_truth_specs();
    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let proof_b = VerifiedTaskProof {
        task_id: 11,
        objective: None,
        changed_files_set: BTreeSet::from(["crates/b/lib.rs".to_string()]),
        commit: "bbbb2222".to_string(),
        proof_hash: Sha256::of(b"proof-b").to_string(),
    };
    let ctx_partial = SingleTruthContext {
        verified_tasks: vec![proof_b.clone()],
        rejected_tasks: Vec::new(),
        verification_error: None,
    };
    let s_partial = attach_single_truth(&specs, Some(&anchor), &ctx_partial, &mut rows_partial);
    assert_eq!(rows_partial[2]["single_truth"]["kind"], "unproven");
    assert_eq!(
        rows_partial[2]["single_truth"]["unverified_dependencies"],
        json!(["leaf-a"])
    );
    assert!(s_partial.root_proof_hash.is_none());

    let (_, mut rows_mixed) = sample_single_truth_specs();
    let proof_a = VerifiedTaskProof {
        task_id: 12,
        objective: None,
        changed_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
        commit: "aaaa1111".to_string(),
        proof_hash: Sha256::of(b"proof-a").to_string(),
    };
    let ctx_all = SingleTruthContext {
        verified_tasks: vec![proof_b, proof_a],
        rejected_tasks: Vec::new(),
        verification_error: None,
    };
    let s_mixed = attach_single_truth(&specs, Some(&anchor), &ctx_all, &mut rows_mixed);
    assert_eq!(rows_mixed[1]["single_truth"]["kind"], "live");
    assert_eq!(rows_mixed[1]["single_truth"]["deploy_event"], 99);
    assert_eq!(rows_mixed[2]["single_truth"]["kind"], "verified");
    assert_eq!(rows_mixed[0]["single_truth"]["kind"], "verified");
    assert_eq!(s_mixed.live, 1);
    assert_eq!(s_mixed.verified, 2);
    assert!(s_mixed.root_proof_hash.is_none());

    let clean_specs = vec![specs[0].clone(), specs[1].clone(), specs[2].clone()];
    let mut clean_rows = vec![
        json!({"id": "domain-root", "live": false}),
        json!({"id": "leaf-a", "live": false}),
        json!({"id": "leaf-b", "live": false}),
    ];
    let s_clean = attach_single_truth(&clean_specs, Some(&anchor), &ctx_all, &mut clean_rows);
    assert!(
        s_clean
            .root_proof_hash
            .as_deref()
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    let merged = merge_single_truth_into_graph(json!({}), &s_clean);
    assert_eq!(
        merged["single_truth_root_proof_hash"],
        json!(s_clean.root_proof_hash)
    );
    assert_eq!(merged["single_truth_counts"]["live"], 1);
    assert_eq!(merged["single_truth_counts"]["verified"], 2);
}

#[test]
fn single_truth_refuses_cycles_and_unknown_adt_fields() {
    use spawn_core::coord::Sha256;

    use super::super::chain_proof::{
        FeatureTruth, SingleTruthContext, VerifiedTaskProof, attach_single_truth,
    };

    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let cycle_specs = vec![
        test_spec(
            "cyc-a",
            "capability",
            None,
            Some("crates/ca/lib.rs"),
            &["cyc-b"],
            true,
        ),
        test_spec(
            "cyc-b",
            "capability",
            None,
            Some("crates/cb/lib.rs"),
            &["cyc-a"],
            true,
        ),
        test_spec(
            "cyc-self",
            "capability",
            None,
            Some("crates/cs/lib.rs"),
            &["cyc-self"],
            true,
        ),
    ];
    let mut cycle_rows = vec![
        json!({"id": "cyc-a", "live": false}),
        json!({"id": "cyc-b", "live": false}),
        json!({"id": "cyc-self", "live": false}),
    ];
    let cyc_ctx = SingleTruthContext {
        verified_tasks: vec![
            VerifiedTaskProof {
                task_id: 21,
                objective: None,
                changed_files_set: BTreeSet::from(["crates/ca/lib.rs".to_string()]),
                commit: "cccc1111".to_string(),
                proof_hash: Sha256::of(b"ca").to_string(),
            },
            VerifiedTaskProof {
                task_id: 22,
                objective: None,
                changed_files_set: BTreeSet::from(["crates/cb/lib.rs".to_string()]),
                commit: "cccc2222".to_string(),
                proof_hash: Sha256::of(b"cb").to_string(),
            },
            VerifiedTaskProof {
                task_id: 23,
                objective: None,
                changed_files_set: BTreeSet::from(["crates/cs/lib.rs".to_string()]),
                commit: "cccc3333".to_string(),
                proof_hash: Sha256::of(b"cs").to_string(),
            },
        ],
        rejected_tasks: Vec::new(),
        verification_error: None,
    };
    let s_cyc = attach_single_truth(&cycle_specs, Some(&anchor), &cyc_ctx, &mut cycle_rows);
    assert_eq!(cycle_rows[0]["single_truth"]["kind"], "unproven");
    assert_eq!(cycle_rows[1]["single_truth"]["kind"], "unproven");
    assert_eq!(cycle_rows[2]["single_truth"]["kind"], "unproven");
    assert_eq!(s_cyc.unproven, 3);
    assert!(s_cyc.root_proof_hash.is_none());

    assert!(serde_json::from_str::<FeatureTruth>(r#"{"kind":"undefined","extra":1}"#).is_err());
    assert!(
        serde_json::from_str::<FeatureTruth>(r#"{"kind":"unproven","reason":"x","extra":1}"#)
            .is_err()
    );
}
