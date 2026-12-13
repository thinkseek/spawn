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
    assert!(
        stage1["missions"][0]["graph"]
            .get("production_edges")
            .is_none(),
        "legacy unverified graph fields must be absent"
    );
    assert!(
        stage1["missions"][0]["graph"]
            .get("chain_verified_count")
            .is_none()
    );
    assert!(
        stage1["missions"][0]["graph"]
            .get("root_proof_hash")
            .is_none()
    );
    for id in ["leaf-a", "leaf-b", "domain-root"] {
        let row = feature_row(stage1, id);
        assert!(row.get("chain_verified").is_none(), "{row}");
        assert!(row.get("chain_proof").is_none(), "{row}");
        assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
    }
}

fn assert_stage2_partial(stage2: &Value) {
    assert!(
        stage2["missions"][0]["graph"]
            .get("chain_verified_count")
            .is_none()
    );
    for id in ["leaf-a", "leaf-b", "domain-root"] {
        let row = feature_row(stage2, id);
        assert!(
            row.get("chain_verified").is_none(),
            "dummy sig must never emit unverified chain_verified: {row}"
        );
        assert!(row.get("chain_proof").is_none(), "{row}");
        assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
    }
}

fn assert_stage3_complete(stage3: &Value) {
    assert!(
        stage3["missions"][0]["graph"]
            .get("chain_verified_count")
            .is_none()
    );
    assert!(
        stage3["missions"][0]["graph"]
            .get("root_proof_hash")
            .is_none()
    );
    // Undefined legacy features without `verification` stay `undefined` in `single_truth`,
    // even when dummy `"S".repeat(86)` passes the legacy `gate_signed` SQL bool,
    // and never emit unverified legacy `chain_verified` / `chain_proof`.
    for id in ["leaf-a", "leaf-b", "domain-root"] {
        let row = feature_row(stage3, id);
        assert!(row.get("chain_verified").is_none(), "{row}");
        assert!(row.get("chain_proof").is_none(), "{row}");
        assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
    }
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
            &[],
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

pub(super) fn test_spec(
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
        derives_from: Vec::new(),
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
        json!({"id": "domain-root"}),
        json!({"id": "leaf-a"}),
        json!({"id": "leaf-b"}),
        json!({"id": "leaf-undef"}),
        json!({"id": "leaf-drift"}),
    ];
    (specs, rows)
}

#[test]
fn single_truth_refuses_dummy_sigs_and_detects_live_drift() {
    use super::super::chain_proof::{
        RejectedTaskProof, SingleTruthContext, UnverifiedLandedTask, attach_single_truth,
    };

    let (specs, mut rows) = sample_single_truth_specs();
    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let ctx = SingleTruthContext {
        verified_tasks: Vec::new(),
        rejected_tasks: vec![RejectedTaskProof {
            task_id: 10,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            commit: Some("bbbb2222".to_string()),
            reason: "verify_chain refused task #10: invalid_attestation_signature".to_string(),
        }],
        unverified_landed_tasks: vec![UnverifiedLandedTask {
            task_id: 20,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/d/lib.rs".to_string()]),
            commit: Some("aaaa1111".to_string()),
        }],
        mission_baseline: None,
        verification_error: None,
        ..SingleTruthContext::default()
    };
    let summary = attach_single_truth(&specs, Some(&anchor), &ctx, &mut rows);
    assert_eq!(rows[3]["single_truth"], json!({"kind": "undefined"}));
    assert_eq!(rows[4]["single_truth"]["kind"], "unverified_live_drift");
    assert_eq!(rows[4]["single_truth"]["deploy_event"], 99);
    assert!(
        rows[4]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("task #20")),
        "{}",
        rows[4]["single_truth"]
    );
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

/// A deploy record alone proves nothing: it is the deploy version in the
/// separated release evidence, never a verification. Missing evidence names
/// its cause and next step, and runtime stays unknown rather than failing.
#[test]
fn a_deploy_event_alone_is_not_proof_and_evidence_kinds_stay_apart() {
    use super::super::chain_proof::{
        SingleTruthContext, attach_single_truth, mission_release_evidence,
    };

    let (specs, mut rows) = sample_single_truth_specs();
    let anchor = json!({"event": 7, "ok": true, "head": "aaaa1111", "at_ms": 500});
    let ctx = SingleTruthContext::default();
    let summary = attach_single_truth(&specs, Some(&anchor), &ctx, &mut rows);

    assert_eq!(summary.live, 0, "a deploy event never promotes to live");
    assert!(rows.iter().all(|row| row["single_truth"]["kind"] != "live"));
    let leaf_a = &rows[1];
    assert_eq!(leaf_a["single_truth"]["kind"], "unproven");
    assert_eq!(leaf_a["single_truth"]["cause"], "missing_signature");
    assert!(
        leaf_a["single_truth"]["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("trusted gate verifier")),
        "{leaf_a}"
    );
    let evidence = &leaf_a["release_evidence"];
    assert_eq!(evidence["deploy"]["event"], 7);
    assert_eq!(evidence["deploy"]["head"], "aaaa1111");
    assert!(evidence["baseline"].is_null());
    assert_eq!(evidence["verification"]["state"], "unproven");
    assert_eq!(evidence["verification"]["source"], "none");
    assert_eq!(evidence["runtime"]["state"], "unknown");

    let mission = mission_release_evidence(
        &json!({"baseline": null}),
        Some(&anchor),
        &ctx,
        &summary,
        None,
    );
    assert_eq!(mission["deploy"]["event"], 7);
    assert!(mission["baseline"].is_null());
    assert_eq!(mission["verification"]["counts"]["unproven"], 3);
    assert_eq!(mission["runtime"]["state"], "unknown");
}

/// A rollback anchor is older than newer verified work, so it cannot promote
/// that work to live; only evidence for the rolled-back head itself can.
#[test]
fn a_rollback_anchor_never_promotes_newer_evidence() {
    use spawn_core::coord::Sha256;

    use super::super::chain_proof::{SingleTruthContext, VerifiedTaskProof, attach_single_truth};

    let (specs, mut rows) = sample_single_truth_specs();
    let newer = "cccc3333".to_string();
    let rolled_back = json!({"event": 12, "ok": true, "head": "bbbb2222", "at_ms": 900});
    let ctx = SingleTruthContext {
        verified_tasks: vec![VerifiedTaskProof {
            task_id: 31,
            objective: None,
            changed_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            commit: newer.clone(),
            proof_hash: Sha256::of(b"newer").to_string(),
        }],
        verified_chain_head: Some(newer.clone()),
        verified_chain_commits: BTreeSet::from([newer.clone()]),
        ..Default::default()
    };
    let summary = attach_single_truth(&specs, Some(&rolled_back), &ctx, &mut rows);
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["kind"], "verified");
    assert_eq!(rows[1]["single_truth"]["commit"], newer);
    assert_eq!(rows[1]["release_evidence"]["deploy"]["head"], "bbbb2222");

    let mut live_rows = vec![
        json!({"id": "domain-root"}),
        json!({"id": "leaf-a"}),
        json!({"id": "leaf-b"}),
        json!({"id": "leaf-undef"}),
        json!({"id": "leaf-drift"}),
    ];
    let at_newer = json!({"event": 13, "ok": true, "head": newer, "at_ms": 1_000});
    attach_single_truth(&specs, Some(&at_newer), &ctx, &mut live_rows);
    assert_eq!(live_rows[1]["single_truth"]["kind"], "live");
    assert_eq!(live_rows[1]["single_truth"]["deploy_event"], 13);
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
        ..Default::default()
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
        ..Default::default()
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
        json!({"id": "domain-root"}),
        json!({"id": "leaf-a"}),
        json!({"id": "leaf-b"}),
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
        json!({"id": "cyc-a"}),
        json!({"id": "cyc-b"}),
        json!({"id": "cyc-self"}),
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
        ..Default::default()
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

#[test]
fn proof_cache_hits_and_invalidates_on_digest_or_policy_change() {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::Mutex;

    use spawn_core::coord::TrustPolicy;

    use super::super::chain_proof::{
        CachedTaskOutcome, ProofCacheKey, build_proof_cache_key, trust_policy_digest,
        verify_task_with_cache,
    };

    let cache: Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>> = Mutex::new(HashMap::new());
    let cas_dir = PathBuf::from("/tmp/w3b-cache-test-cas");
    let mut trust = TrustPolicy::default();
    trust.gate_keys.insert("gate-1".to_string(), [1u8; 32]);
    let policy_digest = trust_policy_digest(&trust);

    let handoff_a = Sha256::of(b"handoff-a").to_string();
    let contract_a = Sha256::of(b"contract-a").to_string();
    let task = json!({
        "id": 101,
        "chain": {
            "contract_digest": contract_a,
            "handoff_digest": handoff_a,
            "verifier_digest": Sha256::of(b"verifier-1").to_string(),
            "gate_verdict": "accepted"
        }
    });
    let key1 =
        build_proof_cache_key(&task, &policy_digest, Some(&cas_dir), None).expect("cache key");
    let thin_key =
        build_proof_cache_key(&task, &policy_digest, None, None).expect("thin cache key");
    assert_eq!(thin_key.cas_dir, PathBuf::from("<pg-bundle>"));
    assert_ne!(key1, thin_key);

    let calls = Cell::new(0usize);
    let verified = CachedTaskOutcome::Verified {
        changed_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
        commit: "a".repeat(40),
        proof_hash: Sha256::of(b"proof-101").to_string(),
    };

    let first = verify_task_with_cache(&cache, Some(key1.clone()), || {
        calls.set(calls.get() + 1);
        Ok(verified.clone())
    })
    .expect("first verification");
    let second = verify_task_with_cache(&cache, Some(key1), || {
        calls.set(calls.get() + 1);
        Ok(verified.clone())
    })
    .expect("cached hit");
    assert_eq!(calls.get(), 1, "identical key must hit cache");
    assert_eq!(first, second);

    // Changing handoff_digest invalidates cache.
    let mut updated_task = task.clone();
    updated_task["chain"]["handoff_digest"] = json!(Sha256::of(b"handoff-b").to_string());
    let key_handoff_changed =
        build_proof_cache_key(&updated_task, &policy_digest, Some(&cas_dir), None)
            .expect("new key");
    verify_task_with_cache(&cache, Some(key_handoff_changed), || {
        calls.set(calls.get() + 1);
        Ok(verified.clone())
    })
    .expect("re-verified after handoff change");
    assert_eq!(calls.get(), 2, "handoff_digest change must miss cache");

    // Changing TrustPolicy invalidates trust_policy_digest and misses cache.
    trust.gate_keys.insert("gate-1".to_string(), [2u8; 32]);
    let rotated_policy_digest = trust_policy_digest(&trust);
    assert_ne!(policy_digest, rotated_policy_digest);
    let key_policy_changed =
        build_proof_cache_key(&updated_task, &rotated_policy_digest, Some(&cas_dir), None)
            .expect("rotated key");
    verify_task_with_cache(&cache, Some(key_policy_changed), || {
        calls.set(calls.get() + 1);
        Ok(verified.clone())
    })
    .expect("re-verified after trust policy rotation");
    assert_eq!(calls.get(), 3, "trust_policy_digest change must miss cache");
}

#[test]
fn proof_cache_caches_cryptographic_rejections_and_skips_transient_or_empty() {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::Mutex;

    use crate::coord_cli::TaskChainVerifyError;

    use super::super::chain_proof::{
        CachedTaskOutcome, ProofCacheKey, build_proof_cache_key, verify_task_with_cache,
    };

    let cache: Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>> = Mutex::new(HashMap::new());
    let cas_dir = PathBuf::from("/tmp/w3b-cache-test-cas-2");

    // Empty contract_digest or empty handoff_digest produces None -> cache bypassed.
    let missing_handoff = json!({
        "id": 201,
        "chain": {
            "contract_digest": Sha256::of(b"c").to_string(),
            "handoff_digest": ""
        }
    });
    assert!(build_proof_cache_key(&missing_handoff, "tp", Some(&cas_dir), None).is_none());
    let empty_contract = json!({
        "id": 202,
        "chain": {
            "contract_digest": "   ",
            "handoff_digest": Sha256::of(b"h").to_string()
        }
    });
    assert!(build_proof_cache_key(&empty_contract, "tp", Some(&cas_dir), None).is_none());
    let calls = Cell::new(0usize);
    for _ in 0..2 {
        let out = verify_task_with_cache(&cache, None, || {
            calls.set(calls.get() + 1);
            Ok(CachedTaskOutcome::Verified {
                changed_files_set: BTreeSet::new(),
                commit: "b".repeat(40),
                proof_hash: Sha256::of(b"p").to_string(),
            })
        })
        .expect("uncached ok");
        assert!(matches!(out, CachedTaskOutcome::Verified { .. }));
    }
    assert_eq!(calls.get(), 2, "None key must never cache");

    // Cryptographic rejection is cached deterministically.
    let crypto_task = json!({
        "id": 203,
        "chain": {
            "contract_digest": Sha256::of(b"c-203").to_string(),
            "handoff_digest": Sha256::of(b"h-203").to_string()
        }
    });
    let crypto_key = build_proof_cache_key(&crypto_task, "tp", Some(&cas_dir), None).expect("key");
    let crypto_calls = Cell::new(0usize);
    for _ in 0..2 {
        let out = verify_task_with_cache(&cache, Some(crypto_key.clone()), || {
            crypto_calls.set(crypto_calls.get() + 1);
            Err(TaskChainVerifyError::Cryptographic(
                "invalid_signature".to_string(),
            ))
        })
        .expect("cryptographic rejection returned as CachedTaskOutcome::Rejected");
        assert_eq!(
            out,
            CachedTaskOutcome::Rejected {
                reason: "invalid_signature".to_string()
            }
        );
    }
    assert_eq!(
        crypto_calls.get(),
        1,
        "cryptographic rejection must be cached"
    );

    // Transient IO/PG errors are never cached.
    let transient_task = json!({
        "id": 204,
        "chain": {
            "contract_digest": Sha256::of(b"c-204").to_string(),
            "handoff_digest": Sha256::of(b"h-204").to_string()
        }
    });
    let transient_key =
        build_proof_cache_key(&transient_task, "tp", Some(&cas_dir), None).expect("key");
    let transient_calls = Cell::new(0usize);
    for _ in 0..2 {
        let err = verify_task_with_cache(&cache, Some(transient_key.clone()), || {
            transient_calls.set(transient_calls.get() + 1);
            Err(TaskChainVerifyError::Transient("pg timeout".to_string()))
        })
        .expect_err("transient error propagates as Err");
        assert_eq!(err, "pg timeout");
    }
    assert_eq!(
        transient_calls.get(),
        2,
        "transient error must never be cached"
    );
}

#[test]
fn proof_cache_bounds_capacity_at_proof_cache_cap() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::super::chain_proof::{
        CachedTaskOutcome, PROOF_CACHE_CAP, ProofCacheKey, verify_task_with_cache,
    };

    let cache: Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>> = Mutex::new(HashMap::new());
    let cas_dir = PathBuf::from("/tmp/w3b-cache-test-cas-cap");
    for idx in 0..=(PROOF_CACHE_CAP + 5) {
        let k = ProofCacheKey {
            task_id: 1000 + i64::try_from(idx).expect("idx"),
            contract_digest: format!("c-{idx}"),
            handoff_digest: format!("h-{idx}"),
            verifier_digest: None,
            gate_verdict: None,
            trust_policy_digest: "tp".to_string(),
            cas_dir: cas_dir.clone(),
            persisted_chain_digest: None,
        };
        verify_task_with_cache(&cache, Some(k), || {
            Ok(CachedTaskOutcome::Rejected {
                reason: "cap".to_string(),
            })
        })
        .expect("insert bounded");
    }
    let len = cache.lock().expect("lock cache").len();
    assert!(
        len <= PROOF_CACHE_CAP,
        "cache len {len} > {PROOF_CACHE_CAP}"
    );
}

fn put_src_tree(cas: &spawn_host::CasMerkleStore, files: &[(&[u8], &[u8])]) -> spawn_cas::Digest {
    use spawn_cas::{Tree, TreeEntry, TreeEntryKind};

    let entries = files
        .iter()
        .map(|(name, body)| {
            let (blob, size) = cas.put_bytes_blob(body).expect("put blob");
            TreeEntry {
                kind: TreeEntryKind::File,
                name: (*name).to_vec(),
                id: blob.as_bytes(),
                size,
            }
        })
        .collect();
    let src_tree = cas
        .put_tree_cached(&Tree::from_entries(entries).expect("src tree"))
        .expect("put src tree");
    let root = TreeEntry {
        kind: TreeEntryKind::Dir,
        name: b"src".to_vec(),
        id: src_tree.as_bytes(),
        size: 0,
    };
    cas.put_tree_cached(&Tree::from_entries(vec![root]).expect("root tree"))
        .expect("put root tree")
}

fn record_warm_snap(
    store: &PostgresStore,
    source: &str,
    label: &str,
    hex: &str,
    tree: &spawn_cas::Digest,
    parents: &[&spawn_cas::Digest],
) -> Sha256 {
    let snap_id = Sha256::of(label.as_bytes());
    let parent_strs: Vec<String> = parents.iter().copied().map(ToString::to_string).collect();
    let oid = spawn_cas::GitOid::parse_hex(hex).expect("git oid");
    store
        .record_snapshot(
            &snap_id.to_string(),
            &oid.to_hex(),
            &tree.to_string(),
            &parent_strs,
            source,
            1_000,
        )
        .expect("record snapshot");
    snap_id
}

struct WarmSplitFixture {
    _dir: TempDir,
    _schema: spawn_postgres::testing::TestSchema,
    db_url: String,
    store: PostgresStore,
    cas_dir: PathBuf,
    mission_id: i64,
    parent_task: i64,
    parent_digest: Sha256,
    c1: i64,
    c2: i64,
    specs: Vec<super::super::model::Spec>,
    trust: spawn_core::coord::TrustPolicy,
}

struct GateChildInput<'a> {
    commits: (&'a str, &'a str, &'a str),
    result_snap: Sha256,
    touched_path: &'a str,
    merkle: &'a [spawn_core::coord::MerkleFileChange],
    result_merge: spawn_core::coord::ResultMerge,
}

fn seal_and_gate_split_child(
    store: &PostgresStore,
    child: &spawn_postgres::SplitChildRecorded,
    input: GateChildInput<'_>,
    gate_seed: &[u8; 32],
    vd: Sha256,
) {
    use spawn_core::coord::{
        AttestationKind, AttestationStatement, attestation_statement_bytes, merkle_changes_digest,
    };
    use spawn_postgres::evidence_record_digest;

    let (hc, jb, rc) = input.commits;
    store.task_delivered(child.task, 1).expect("deliver");
    let handoff = HandoffPacket {
        task: child.task,
        contract: child.digest,
        commit: CommitId::new(hc).expect("hc"),
        outcome: Outcome::Done {},
        summary: Text::new("done").expect("summary"),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched: BTreeSet::from([RepoPath::new(input.touched_path).expect("path")]),
        open: Vec::new(),
    };
    let hd = handoff.digest().expect("hd");
    assert!(store.task_reported_handoff(&handoff).expect("report"));
    let tc = store
        .task_signing_context(child.task)
        .expect("ctx")
        .expect("ctx");
    let mut gated = json!({
        "type": "task.gated", "id": child.task, "verdict": "accepted", "revision": tc.revisions,
        "handoff_digest": hd.to_string(), "handoff_commit": hc,
        "base": jb, "candidate": rc,
        "verifier": "gate-runner-wc", "verifier_digest": vd.to_string(), "log": "ok",
    });
    let ev_digest = evidence_record_digest("task.gated", &gated).expect("ev digest");
    let stmt = AttestationStatement {
        contract: child.digest,
        handoff: hd,
        producer: Text::new(&tc.producer).expect("p"),
        result: BaseRef {
            commit: CommitId::new(rc).expect("rc"),
            snapshot: input.result_snap,
        },
        result_merge: input.result_merge,
        acceptance: tc.held.contract.acceptance,
        merkle_changes_digest: merkle_changes_digest(input.merkle),
        signer: Text::new("gate-runner-wc").expect("signer"),
        kind: AttestationKind::Gate {
            verifier_digest: vd,
            evidence_digest: ev_digest,
        },
    };
    let sig = crate::coord_cli::test_ed25519_sign_b64u(
        gate_seed,
        &attestation_statement_bytes(&stmt).expect("stmt"),
    );
    gated["attestation_signature"] = json!(sig);
    store.integrator_record(&gated).expect("record task.gated");
}

struct WarmSnaps {
    m0: String,
    m1: String,
    h1: String,
    m2: String,
    s0: Sha256,
    s1: Sha256,
    handoff1: Sha256,
    s2: Sha256,
}

fn seed_warm_snaps(
    store: &PostgresStore,
    cas: &spawn_host::CasMerkleStore,
    source: &str,
) -> WarmSnaps {
    let (a_bytes, b_bytes, keep) = (
        b"pub fn a() -> u32 { 1 }\n",
        b"pub fn b() -> u32 { 2 }\n",
        b"pub fn keep() {}\n",
    );
    let (m0, m1, h1, m2) = (
        "1".repeat(40),
        "2".repeat(40),
        "3".repeat(40),
        "4".repeat(40),
    );
    let t0 = put_src_tree(cas, &[(b"keep.rs", keep)]);
    let t1 = put_src_tree(cas, &[(b"b.rs", b_bytes), (b"keep.rs", keep)]);
    let th1 = put_src_tree(cas, &[(b"a.rs", a_bytes), (b"keep.rs", keep)]);
    let t2 = put_src_tree(
        cas,
        &[(b"a.rs", a_bytes), (b"b.rs", b_bytes), (b"keep.rs", keep)],
    );
    let dig = |s: &str| spawn_cas::Digest::parse(&Sha256::of(s.as_bytes()).to_string()).expect("d");
    let (s0_d, s1_d, handoff1_d) = (dig("wc-s0"), dig("wc-s1"), dig("wc-sh1"));
    WarmSnaps {
        s0: record_warm_snap(store, source, "wc-s0", &m0, &t0, &[]),
        s1: record_warm_snap(store, source, "wc-s1", &m1, &t1, &[&s0_d]),
        handoff1: record_warm_snap(store, source, "wc-sh1", &h1, &th1, &[&s0_d]),
        s2: record_warm_snap(store, source, "wc-s2", &m2, &t2, &[&s1_d, &handoff1_d]),
        m0,
        m1,
        h1,
        m2,
    }
}

struct WarmTrust<'a> {
    policy: &'a spawn_core::coord::TrustPolicy,
    gate_seed: &'a [u8; 32],
    vd: Sha256,
}

fn create_warm_split(
    store: &PostgresStore,
    source: &str,
    mission_id: i64,
    snaps: &WarmSnaps,
) -> (i64, Sha256, spawn_postgres::TaskSplitRecorded) {
    use spawn_postgres::SplitChildSpec;

    let acc = NonEmpty::new(vec![Acceptance::Check {
        name: Text::new("tests").expect("ok"),
    }])
    .expect("acc");
    let parent_task = store
        .task_assign(mission_id, "ephemeral", "parent", "parent", "default")
        .expect("assign parent");
    let parent_contract = TaskContract {
        task: parent_task,
        revision: 1,
        mission: mission_id,
        source: Text::new(source).expect("src"),
        base: BaseRef {
            commit: CommitId::new(&snaps.m0).expect("m0"),
            snapshot: snaps.s0,
        },
        goal: Text::new("split parent").expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([FileLockLease {
            path: LeasePath::Dir(RepoPath::new("src").expect("dir")),
            mode: LeaseMode::Exclusive,
        }]),
        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
        acceptance: acc.clone(),
        context: ContextRef {
            bundle: Sha256::of(b"wc-bundle"),
            through_event: 1,
        },
        split_from: None,
    };
    store
        .task_contract(&parent_contract)
        .expect("record parent");
    let parent_digest = parent_contract.digest().expect("parent digest");

    let mk_child = |name: &str, file: &str| SplitChildSpec {
        worker: name.to_string(),
        brief: format!("deliver {file}"),
        model: "default".to_string(),
        goal: Text::new(format!("deliver {file}")).expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([FileLockLease {
            path: LeasePath::File(RepoPath::new(file).expect("file")),
            mode: LeaseMode::Exclusive,
        }]),
        invariants: parent_contract.invariants.clone(),
        acceptance: acc.clone(),
        context: parent_contract.context.clone(),
        budget: 50,
    };
    let split = store
        .task_split_contracted(
            parent_task,
            100,
            &[mk_child("wc-1", "src/a.rs"), mk_child("wc-2", "src/b.rs")],
        )
        .expect("split parent");
    (parent_task, parent_digest, split)
}

fn gate_land_and_persist_warm_children(
    store: &PostgresStore,
    cas_dir: &std::path::Path,
    snaps: &WarmSnaps,
    split: &spawn_postgres::TaskSplitRecorded,
    trust: &WarmTrust<'_>,
) -> (i64, i64) {
    use spawn_core::coord::{MerkleFileChange, ResultMerge};

    let (c1, c2) = (&split.children[0], &split.children[1]);
    let chg = |p: &str, bytes: &[u8]| {
        vec![MerkleFileChange::Added {
            path: RepoPath::new(p).expect("p"),
            result_blob: Sha256::of(bytes),
        }]
    };
    let merged = ResultMerge::Merged(spawn_core::coord::MergeCandidateBinding {
        base_snapshot: snaps.s0,
        judged_base: BaseRef {
            commit: CommitId::new(&snaps.m1).expect("m1"),
            snapshot: snaps.s1,
        },
        handoff_commit: CommitId::new(&snaps.h1).expect("h1"),
        handoff_snapshot: snaps.handoff1,
        result_parents: NonEmpty::new(vec![snaps.s1, snaps.handoff1]).expect("parents"),
    });
    seal_and_gate_split_child(
        store,
        c2,
        GateChildInput {
            commits: (&snaps.m1, &snaps.m0, &snaps.m1),
            result_snap: snaps.s1,
            touched_path: "src/b.rs",
            merkle: &chg("src/b.rs", b"pub fn b() -> u32 { 2 }\n"),
            result_merge: ResultMerge::Direct {},
        },
        trust.gate_seed,
        trust.vd,
    );
    seal_and_gate_split_child(
        store,
        c1,
        GateChildInput {
            commits: (&snaps.h1, &snaps.m1, &snaps.m2),
            result_snap: snaps.s2,
            touched_path: "src/a.rs",
            merkle: &chg("src/a.rs", b"pub fn a() -> u32 { 1 }\n"),
            result_merge: merged,
        },
        trust.gate_seed,
        trust.vd,
    );
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": c2.task, "from": snaps.m0, "to": snaps.m1}),
        )
        .expect("land c2");
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": c1.task, "from": snaps.m1, "to": snaps.m2}),
        )
        .expect("land c1");

    let (b_c2, r_c2) = crate::coord_cli::verify_task_chain_classified(
        store,
        Some(cas_dir),
        c2.task,
        Some(&snaps.m1),
        trust.policy,
    )
    .expect("verify c2");
    crate::coord_cli::persist_verified_chain_bundle(store, c2.task, &b_c2, &r_c2)
        .expect("persist c2");
    let (b_c1, r_c1) = crate::coord_cli::verify_task_chain_classified(
        store,
        Some(cas_dir),
        c1.task,
        Some(&snaps.m2),
        trust.policy,
    )
    .expect("verify c1");
    crate::coord_cli::persist_verified_chain_bundle(store, c1.task, &b_c1, &r_c1)
        .expect("persist c1");
    (c1.task, c2.task)
}

/// Each caller passes its own `tag` and `seed_byte`, so tests sharing the
/// process-global proof caches never share a source, gate key or cache key.
fn setup_warm_split_fixture(tag: &str, seed_byte: u8) -> WarmSplitFixture {
    use spawn_core::coord::TrustPolicy;
    use spawn_host::CasMerkleStore;
    use spawn_postgres::testing::TestSchema;

    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = TestSchema::new(&format!("feature_map_warm_{tag}"));
    let sep = if url.contains('?') { '&' } else { '?' };
    let db_url = format!("{url}{sep}options=-csearch_path%3D{}", schema.name());
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("connect schema");
    let dir = TempDir::new("warm-cache");
    let cas_dir = dir.0.join("cas");
    let cas = CasMerkleStore::open(&cas_dir).expect("open cas");
    let source = &format!("/tmp/spawn-warm-cache-repo-{tag}");
    let mission_id = store
        .mission_add("Warm Cache Split Mission", &json!([source]), "human")
        .expect("mission_add");
    let backlog = dir.0.join("backlog");
    fs::create_dir_all(&backlog).expect("backlog");
    store
        .mission_configure(
            mission_id,
            Some("/bin/true"),
            "gate",
            None,
            Some(&json!({"backlog": backlog.display().to_string(), "resident": "rsi"})),
            &[],
        )
        .expect("mission_configure");

    let gate_seed = [seed_byte; 32];
    let vd = Sha256::of(b"gate-bin-warm-cache");
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(
        "gate-runner-wc",
        crate::coord_cli::test_ed25519_public_key(&gate_seed),
    );
    trust.insert_gate_verifier_digest("gate-runner-wc", vd);

    let snaps = seed_warm_snaps(&store, &cas, source);
    let (parent_task, parent_digest, split) = create_warm_split(&store, source, mission_id, &snaps);
    let warm_trust = WarmTrust {
        policy: &trust,
        gate_seed: &gate_seed,
        vd,
    };
    let (c1, c2) =
        gate_land_and_persist_warm_children(&store, &cas_dir, &snaps, &split, &warm_trust);
    WarmSplitFixture {
        _dir: dir,
        _schema: schema,
        db_url,
        store,
        cas_dir,
        mission_id,
        parent_task,
        parent_digest,
        c1,
        c2,
        specs: vec![
            test_spec("leaf-a", "capability", None, Some("src/a.rs"), &[], true),
            test_spec("leaf-b", "capability", None, Some("src/b.rs"), &[], true),
        ],
        trust,
    }
}

fn eval_truth_kinds(
    fix: &WarmSplitFixture,
    mission: &Value,
    cas_dir: Option<&std::path::Path>,
) -> (super::super::chain_proof::SingleTruthContext, Vec<String>) {
    use super::super::chain_proof::{
        VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
    };
    let env = VerifyEnv {
        cas_dir,
        trust: Some(&fix.trust),
        config_error: None,
        clock: VerifyClock::from_env(crate::serve::now_ms()),
    };
    let ctx = verify_mission_tasks_crypto(&fix.store, mission, None, None, &env);
    let mut rows = vec![json!({"id": "leaf-a"}), json!({"id": "leaf-b"})];
    attach_single_truth(&fix.specs, None, &ctx, &mut rows);
    let kinds = rows
        .iter()
        .map(|r| {
            r["single_truth"]["kind"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    (ctx, kinds)
}

fn assert_split_row_invalidation(fix: &WarmSplitFixture, mission: &Value) {
    let mut adm = postgres::Client::connect(&fix.db_url, postgres::NoTls).expect("admin client");
    let pd = fix.parent_digest.to_string();
    let saved_split = adm
        .query_one(
            "select parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms from coord_splits where parent_contract = $1",
            &[&pd],
        )
        .expect("read coord_splits");
    let (p_task, p_mission, p_depth, p_budget): (i64, i64, i32, i64) = (
        saved_split.get(0),
        saved_split.get(1),
        saved_split.get(2),
        saved_split.get(3),
    );
    let children_col: Vec<String> = saved_split.get(4);
    let child_budgets_col: Vec<i64> = saved_split.get(5);
    let split_edge_col: Value = saved_split.get(6);
    let at_ms: i64 = saved_split.get(7);

    adm.execute(
        "delete from coord_splits where parent_contract = $1",
        &[&pd],
    )
    .expect("delete coord_splits");
    for cas in [Some(fix.cas_dir.as_path()), None] {
        let (ctx_del, kinds_del) = eval_truth_kinds(fix, mission, cas);
        assert_eq!(kinds_del, vec!["unproven", "unproven"]);
        assert!(ctx_del.verified_tasks.is_empty());
        assert_eq!(ctx_del.unverified_landed_tasks.len(), 2);
    }

    let mut bad_edge = split_edge_col.clone();
    bad_edge["child_budgets"] = json!([49, 51]);
    let bad_budgets = vec![49_i64, 51_i64];
    adm.execute(
        "insert into coord_splits (parent_contract, parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge, at_ms) values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &[&pd, &p_task, &p_mission, &p_depth, &p_budget, &children_col, &bad_budgets, &bad_edge, &at_ms],
    )
    .expect("insert tampered coord_splits");
    for cas in [Some(fix.cas_dir.as_path()), None] {
        let (ctx_bad, kinds_bad) = eval_truth_kinds(fix, mission, cas);
        assert_eq!(kinds_bad, vec!["unproven", "unproven"]);
        assert!(ctx_bad.verified_tasks.is_empty());
    }

    adm.execute(
        "update coord_splits set child_budgets = $2, split_edge = $3 where parent_contract = $1",
        &[&pd, &child_budgets_col, &split_edge_col],
    )
    .expect("restore coord_splits");
    for cas in [Some(fix.cas_dir.as_path()), None] {
        assert_eq!(
            eval_truth_kinds(fix, mission, cas).1,
            vec!["verified", "verified"]
        );
    }
}

#[test]
fn warm_proof_cache_invalidates_on_pg_bundle_and_split_tampering() {
    let fix = setup_warm_split_fixture("cache", 33);
    let missions = fix.store.objective_missions().expect("objective_missions");
    let mission = missions
        .as_array()
        .expect("missions")
        .iter()
        .find(|m| m["id"].as_i64() == Some(fix.mission_id))
        .expect("mission present")
        .clone();
    let seq_for = |id: i64| -> i64 {
        mission["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .find(|t| t["id"].as_i64() == Some(id))
            .and_then(|t| t["landed_seq"].as_i64())
            .expect("landed_seq")
    };
    assert!(fix.c1 < fix.c2);
    assert!(
        seq_for(fix.c2) < seq_for(fix.c1),
        "c2 landed first so landed_seq must order c2 before c1"
    );

    let (ctx_thin1, kinds_thin1) = eval_truth_kinds(&fix, &mission, None);
    let (ctx_thin2, kinds_thin2) = eval_truth_kinds(&fix, &mission, None);
    assert_eq!(kinds_thin1, vec!["verified", "verified"]);
    assert_eq!(kinds_thin2, vec!["verified", "verified"]);
    assert_eq!(ctx_thin2.verified_tasks.len(), 2);
    assert!(
        !ctx_thin1
            .rejected_tasks
            .iter()
            .any(|r| r.task_id == fix.parent_task),
        "cancelled split parent must never appear in rejected_tasks"
    );

    let (c1_dig, c1_orig) = fix
        .store
        .get_chain_bundle(fix.c1)
        .expect("get c1 bundle")
        .expect("c1 bundle present");
    let mut c1_tampered = c1_orig.clone();
    c1_tampered["links"][0]["attestation"]["signature"] = json!("A".repeat(86));
    fix.store
        .save_chain_bundle(fix.c1, &c1_dig, &c1_tampered)
        .expect("tamper c1 bundle");
    let (ctx_tamp, kinds_tamp) = eval_truth_kinds(&fix, &mission, None);
    assert_eq!(kinds_tamp, vec!["unproven", "verified"]);
    assert!(
        ctx_tamp
            .unverified_landed_tasks
            .iter()
            .any(|t| t.task_id == fix.c1),
        "tampered c1 must remain in unverified_landed_tasks"
    );
    fix.store
        .save_chain_bundle(fix.c1, &c1_dig, &c1_orig)
        .expect("restore c1 bundle");
    assert_eq!(
        eval_truth_kinds(&fix, &mission, None).1,
        vec!["verified", "verified"]
    );

    assert_eq!(
        eval_truth_kinds(&fix, &mission, Some(&fix.cas_dir)).1,
        vec!["verified", "verified"]
    );
    assert_eq!(
        eval_truth_kinds(&fix, &mission, Some(&fix.cas_dir)).1,
        vec!["verified", "verified"]
    );
    assert_split_row_invalidation(&fix, &mission);
}

fn shared_source_ctx(
    fix: &WarmSplitFixture,
    own: &[Value],
    landed: &[&Value],
    moves: &[spawn_postgres::SourceMovedEdge],
) -> super::super::chain_proof::SingleTruthContext {
    let mission = json!({"id": fix.mission_id, "baseline": null, "tasks": own});
    let env = super::super::chain_proof::VerifyEnv {
        cas_dir: Some(&fix.cas_dir),
        trust: Some(&fix.trust),
        config_error: None,
        clock: super::super::chain_proof::VerifyClock::from_env(crate::serve::now_ms()),
    };
    super::super::chain_proof::verify_mission_tasks_crypto(
        &fix.store,
        &mission,
        Some((landed.to_vec(), moves, Vec::new())),
        None,
        &env,
    )
}

/// Every landing on one source is one chain, whichever mission landed it:
/// a sibling's link keeps it whole but proves no objective of this mission.
/// Two landings whose result and next base differ are bridged only by a
/// recorded `source.moved` run (`A -> B -> C`); an unrecorded jump keeps
/// them in one chain, which `verify_chain` refuses (`broken_chain_link`).
#[test]
fn shared_source_landings_chain_across_siblings_and_recorded_moves() {
    use spawn_postgres::SourceMovedEdge;

    let fix = setup_warm_split_fixture("shared", 34);
    let missions = fix.store.objective_missions().expect("objective_missions");
    let mission = missions
        .as_array()
        .expect("missions")
        .iter()
        .find(|m| m["id"].as_i64() == Some(fix.mission_id))
        .expect("mission present");
    let task = |id: i64, objective: u32| {
        let mut task = mission["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .find(|t| t["id"].as_i64() == Some(id))
            .expect("task")
            .clone();
        task["objective"] = json!(objective);
        task
    };
    let (c1, c2) = (task(fix.c1, 7), task(fix.c2, 7));

    // c2 is a sibling's landing, c1 this mission's: both links verify, and
    // the sibling's objective 7 never proves this mission's objective 7.
    let ctx = shared_source_ctx(&fix, std::slice::from_ref(&c1), &[&c2, &c1], &[]);
    let objectives: Vec<(i64, Option<u32>)> = ctx
        .verified_tasks
        .iter()
        .map(|proof| (proof.task_id, proof.objective))
        .collect();
    assert_eq!(objectives, [(fix.c1, Some(7)), (fix.c2, None)], "{ctx:?}");
    assert!(ctx.rejected_tasks.is_empty(), "{ctx:?}");
    assert!(ctx.unverified_landed_tasks.is_empty(), "{ctx:?}");

    // Landed the other way round, c1's result is not c2's base: a gap.
    let (mut late_c1, mut late_c2) = (c1.clone(), c2.clone());
    late_c1["landed_seq"] = json!(10);
    late_c2["landed_seq"] = json!(20);
    let (a, c) = (
        task_commit_of(&late_c1),
        late_c2["base"].as_str().expect("base"),
    );
    assert_ne!(a, c);
    let b = "5".repeat(40);
    let edge = |session_seq, from: &str, to: &str| SourceMovedEdge {
        session_seq,
        from: from.to_string(),
        to: to.to_string(),
    };
    let own = [late_c1.clone(), late_c2.clone()];
    let landed = [&late_c1, &late_c2];
    let recorded = [edge(11, &a, &b), edge(12, &b, c)];
    let bridged = shared_source_ctx(&fix, &own, &landed, &recorded);
    assert_eq!(bridged.verified_tasks.len(), 2, "{bridged:?}");
    assert!(bridged.rejected_tasks.is_empty(), "{bridged:?}");

    let x = "6".repeat(40);
    for moves in [
        vec![],
        vec![edge(11, &a, &x)],
        vec![edge(11, &a, &b), edge(12, &x, c)],
    ] {
        let gap = shared_source_ctx(&fix, &own, &landed, &moves);
        let verified: Vec<i64> = gap.verified_tasks.iter().map(|p| p.task_id).collect();
        assert_eq!(verified, [fix.c1], "{gap:?}");
        let rejected = &gap.rejected_tasks;
        assert_eq!(rejected.len(), 1, "{gap:?}");
        assert_eq!(rejected[0].task_id, fix.c2);
        assert!(rejected[0].reason.contains("broken_chain_link"), "{gap:?}");
    }
}

/// A signed baseline `B` re-anchors the landed chain: what landed behind `B`
/// (a contracted `t0`, then an uncontracted gap) no longer breaks it, the
/// landings after `B` verify as one chain from `B` to the mission's main, and
/// a feature none of them touched inherits `B`. A gap after `B` fails closed.
#[test]
fn a_signed_baseline_reanchors_the_landed_chain_past_older_gaps() {
    use super::super::chain_proof::{
        VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
    };
    use spawn_core::coord::{
        BaselineAttestationStatement, BaselineCheckResult, baseline_check_digest,
    };

    let fix = setup_warm_split_fixture("baseline", 35);
    let missions = fix.store.objective_missions().expect("objective_missions");
    let mut missions = missions.as_array().expect("missions").iter();
    let mission = missions
        .find(|m| m["id"].as_i64() == Some(fix.mission_id))
        .expect("mission");
    let landed = |id: i64, seq: i64| {
        let mut tasks = mission["tasks"].as_array().expect("tasks").iter();
        let mut task = tasks
            .find(|t| t["id"].as_i64() == Some(id))
            .expect("task")
            .clone();
        task["landed_seq"] = json!(seq);
        task
    };
    let (m0, m1, m2) = ("1".repeat(40), "2".repeat(40), "4".repeat(40));
    let result = |id: &str| BaselineCheckResult {
        id: id.to_string(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: 0,
        passed: true,
        tests: 1,
        output_digest: Sha256::of(id.as_bytes()),
    };
    let statement = BaselineAttestationStatement {
        commit: CommitId::new(&m0).expect("m0"),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-bin-warm-cache"),
        signer: Text::new("gate-runner-wc").expect("signer"),
        issued_at_ms: Some(crate::serve::now_ms()),
        results: ["leaf-a", "leaf-b", "leaf-c"].map(result).to_vec(),
    };
    let text = String::from_utf8(statement.encode().expect("encode")).expect("utf8");
    let signature = crate::coord_cli::test_ed25519_sign_b64u(&[35; 32], text.as_bytes());
    let stored = fix
        .store
        .feature_attestation_upsert(fix.mission_id, &m0, &text, &signature);
    stored.expect("store baseline");

    let t0 = json!({"id": 9_001, "state": "landed", "landed_seq": 1,
                    "candidate": "7".repeat(40), "chain": {"base_commit": "6".repeat(40)}});
    let gap = |id: i64, seq: i64| json!({"id": id, "state": "landed", "landed_seq": seq});
    let mut specs = fix.specs.clone();
    specs.push(test_spec(
        "leaf-c",
        "capability",
        None,
        Some("src/c.rs"),
        &[],
        true,
    ));
    let eval = |tasks: Vec<Value>| {
        let mission = json!({"id": fix.mission_id, "baseline": m2, "tasks": tasks});
        let env = VerifyEnv {
            cas_dir: Some(fix.cas_dir.as_path()),
            trust: Some(&fix.trust),
            config_error: None,
            clock: VerifyClock::from_env(crate::serve::now_ms()),
        };
        let ctx = verify_mission_tasks_crypto(&fix.store, &mission, None, None, &env);
        let mut rows: Vec<Value> = ["leaf-a", "leaf-b", "leaf-c"]
            .map(|id| json!({"id": id}))
            .into();
        attach_single_truth(&specs, None, &ctx, &mut rows);
        let truth = |row: &Value| {
            format!(
                "{} {}",
                row["single_truth"]["kind"], row["single_truth"]["commit"]
            )
        };
        (ctx, rows.iter().map(truth).collect::<Vec<_>>())
    };

    let (c2, c1) = (landed(fix.c2, 3), landed(fix.c1, 5));
    let (ctx, truths) = eval(vec![t0.clone(), gap(9_002, 2), c2.clone(), c1.clone()]);
    assert!(ctx.rejected_tasks.is_empty(), "{ctx:?}");
    assert!(ctx.unverified_landed_tasks.is_empty(), "{ctx:?}");
    assert_eq!(ctx.verified_chain_anchor.as_deref(), Some(m0.as_str()));
    let verified = |at: &str| format!("\"verified\" \"{at}\"");
    assert_eq!(truths, [verified(&m2), verified(&m1), verified(&m0)]);

    let (ctx, truths) = eval(vec![t0, gap(9_002, 2), c2, gap(9_003, 4), c1]);
    assert!(ctx.baseline.is_none(), "{ctx:?}");
    let rejected = ctx
        .rejected_tasks
        .iter()
        .find(|r| r.task_id == fix.c1)
        .expect("c1");
    assert!(
        rejected.reason.contains("broken horizontal continuity"),
        "{ctx:?}"
    );
    assert_eq!(
        truths,
        ["\"unproven\" null", &verified(&m1), "\"unproven\" null"]
    );
}

fn task_commit_of(task: &Value) -> String {
    task["candidate"].as_str().expect("candidate").to_string()
}
