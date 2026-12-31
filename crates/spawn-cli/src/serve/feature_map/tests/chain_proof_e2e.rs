#![cfg(test)]

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, AttestationKind, AttestationStatement, BaseRef, BaselineAttestationStatement,
    BaselineCheckResult, Canonical, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode,
    LeasePath, MerkleFileChange, NonEmpty, Outcome, RepoPath, ResultMerge, Sha256, TaskContract,
    Text, TrustPolicy, attestation_statement_bytes, baseline_check_digest, merkle_changes_digest,
};
use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};
use spawn_core::id::CommitId;
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{PostgresStore, SourceMovedEdge};

use super::super::chain_proof::{
    CachedChainLinkProof, CachedMissionChainOutcome, FeatureTruth, LivePromotionPolicy,
    PROOF_CACHE_CAP, ProofCacheKey, RejectedTaskProof, SingleTruthContext, SingleTruthSummary,
    UnverifiedLandedTask, VerifiedTaskProof, VerifyClock, VerifyEnv, attach_single_truth,
    build_proof_cache_key, cached_verify, merge_single_truth_into_graph, mission_release_evidence,
    trust_policy_digest, verify_mission_tasks_crypto,
};
use super::super::model::{Relation, Spec};
use super::read_map;
use crate::serve::tests::{UdsScratch, short_uds_sock_dir};

pub(super) fn feature_row<'a>(map: &'a Value, id: &str) -> &'a Value {
    map["missions"][0]["features"]
        .as_array()
        .expect("features array")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing feature {id} in {map}"))
}

fn rows_for(ids: &[&str]) -> Vec<Value> {
    ids.iter().map(|id| json!({"id": id})).collect()
}

fn proof(task_id: i64, file: &str, commit: &str, tag: &[u8]) -> VerifiedTaskProof {
    VerifiedTaskProof {
        task_id,
        objective: None,
        changed_files_set: BTreeSet::from([file.to_string()]),
        commit: commit.to_string(),
        proof_hash: Sha256::of(tag).to_string(),
    }
}

pub(super) fn connect_test_schema(tag: &str) -> (TestSchema, String, PostgresStore) {
    let schema = TestSchema::new(tag);
    let db_url = spawn_postgres::testing::common::schema_url(&schema);
    let store = schema.store();
    (schema, db_url, store)
}

pub(super) fn mk_contract(
    task: i64,
    mission: i64,
    source: &str,
    base: (&str, Sha256),
    goal: &str,
    lease: LeasePath,
    bundle: Sha256,
) -> TaskContract {
    TaskContract {
        task,
        revision: 1,
        mission,
        source: Text::new(source).expect("source"),
        base: BaseRef {
            commit: CommitId::new(base.0).expect("base commit"),
            snapshot: base.1,
        },
        goal: Text::new(goal).expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([FileLockLease {
            path: lease,
            mode: LeaseMode::Exclusive,
        }]),
        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
        acceptance: NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance"),
        context: ContextRef {
            bundle,
            through_event: 1,
        },
        split_from: None,
        intent: None,
    }
}

pub(super) fn seal_handoff(
    store: &PostgresStore,
    task: i64,
    contract: Sha256,
    commit: &str,
    summary: &str,
    rel_file: &str,
) -> Sha256 {
    store.task_delivered(task, 1).expect("deliver task");
    let handoff = HandoffPacket {
        task,
        contract,
        commit: CommitId::new(commit).expect("commit"),
        outcome: Outcome::Done {},
        summary: Text::new(summary).expect("summary"),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched: BTreeSet::from([RepoPath::new(rel_file).expect("repo path")]),
        open: Vec::new(),
    };
    let digest = handoff.digest().expect("handoff digest");
    assert!(
        store
            .task_reported_handoff(&handoff)
            .expect("report handoff"),
        "sealed handoff"
    );
    digest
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
    let contract = mk_contract(
        task_id,
        mission_id,
        "/tmp/spawn-chain-e2e-repo",
        (
            base_hex,
            Sha256::of(format!("base-snap-{task_id}").as_bytes()),
        ),
        &format!("Deliver {rel_file}"),
        LeasePath::File(RepoPath::new(rel_file).expect("repo path")),
        Sha256::of(format!("bundle-{task_id}").as_bytes()),
    );
    store.task_contract(&contract).expect("record contract");
    let handoff_digest = seal_handoff(
        store,
        task_id,
        contract.digest().expect("contract digest"),
        cand_hex,
        "completed production change",
        rel_file,
    );
    let gate_rec = json!({
        "type": "task.gated", "id": task_id, "verdict": "accepted", "revision": 0,
        "base": base_hex, "candidate": cand_hex,
        "handoff_commit": cand_hex, "handoff_digest": handoff_digest.to_string(),
        "verifier": "gate-node-e2e", "verifier_digest": Sha256::of(b"gate-script").to_string(),
        "log": "all checks green", "attestation_signature": "S".repeat(86),
    });
    store
        .integrator_record(&gate_rec)
        .expect("record signed gate");
}

fn write_chain_features_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let backlog = dir.join("backlog");
    fs::create_dir_all(&backlog).expect("create backlog dir");
    let features_path = dir.join("features.json");
    fs::write(
        &features_path,
        json!({"features": [
            {"id": "domain-root", "title": "Root Domain", "kind": "domain", "files": []},
            {"id": "leaf-a", "title": "Leaf A", "kind": "capability", "parent": "domain-root",
             "files": ["crates/core/src/a.rs"], "relations": []},
            {"id": "leaf-b", "title": "Leaf B", "kind": "capability", "parent": "domain-root",
             "files": ["crates/core/src/b.rs"],
             "relations": [{"kind": "depends_on", "target": "leaf-a"}]}
        ]})
        .to_string(),
    )
    .expect("write features.json");
    (backlog, features_path)
}

fn assert_undefined_without_legacy_chain(map: &Value, check_prod_edges: bool, check_root: bool) {
    let graph = &map["missions"][0]["graph"];
    if check_prod_edges {
        assert!(
            graph.get("production_edges").is_none(),
            "legacy unverified graph fields absent"
        );
    }
    assert!(graph.get("chain_verified_count").is_none());
    if check_root {
        assert!(graph.get("root_proof_hash").is_none());
    }
    for id in ["leaf-a", "leaf-b", "domain-root"] {
        let row = feature_row(map, id);
        assert!(row.get("chain_verified").is_none(), "{row}");
        assert!(row.get("chain_proof").is_none(), "{row}");
        assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
    }
}

#[test]
fn live_pg_chain_proofs_roll_up_bottom_up_in_three_stages() {
    let (_schema, _, store) = connect_test_schema("feature_map_chain_e2e");
    let dir = short_uds_sock_dir("cp-pg-rollup");
    let (backlog, features_path) = write_chain_features_fixture(&dir);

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
    assert_undefined_without_legacy_chain(&stage1, true, true);

    record_signed_gate_for_file(
        &store,
        mission_id,
        "worker-a",
        "crates/core/src/a.rs",
        &"a".repeat(40),
        &"b".repeat(40),
    );
    let stage2 = read_map(&store, Some(mission_id), 50).expect("stage 2 read_map");
    assert_undefined_without_legacy_chain(&stage2, false, false);

    record_signed_gate_for_file(
        &store,
        mission_id,
        "worker-b",
        "crates/core/src/b.rs",
        &"c".repeat(40),
        &"d".repeat(40),
    );
    let stage3 = read_map(&store, Some(mission_id), 50).expect("stage 3 read_map");
    assert_undefined_without_legacy_chain(&stage3, false, true);
    assert!(
        stage3["missions"][0]["graph"]["single_truth_root_proof_hash"].is_null(),
        "undefined tree must not produce single_truth_root_proof_hash"
    );
}

pub(super) fn test_spec(
    id: &str,
    kind: &str,
    parent: Option<&str>,
    file: Option<&str>,
    deps: &[&str],
    defined: bool,
) -> Spec {
    Spec {
        id: id.to_string(),
        title: id.to_string(),
        summary: None,
        parent: parent.map(str::to_string),
        kind: kind.to_string(),
        tags: Vec::new(),
        files: file.into_iter().map(str::to_string).collect(),
        relations: deps
            .iter()
            .map(|t| Relation {
                kind: "depends_on".to_string(),
                target: (*t).to_string(),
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
        chain_tier: None,
        effect_probe: None,
    }
}

fn cap(id: &str, parent: Option<&str>, file: &str, deps: &[&str], defined: bool) -> Spec {
    test_spec(id, "capability", parent, Some(file), deps, defined)
}

fn sample_single_truth_specs() -> (Vec<Spec>, Vec<Value>) {
    let specs = vec![
        test_spec("domain-root", "domain", None, None, &[], false),
        cap("leaf-a", Some("domain-root"), "crates/a/lib.rs", &[], true),
        cap(
            "leaf-b",
            Some("domain-root"),
            "crates/b/lib.rs",
            &["leaf-a"],
            true,
        ),
        cap("leaf-undef", None, "crates/c/lib.rs", &[], false),
        cap("leaf-drift", None, "crates/d/lib.rs", &[], false),
    ];
    (
        specs,
        rows_for(&[
            "domain-root",
            "leaf-a",
            "leaf-b",
            "leaf-undef",
            "leaf-drift",
        ]),
    )
}

#[test]
fn single_truth_drift_deploy_evidence_and_rollback_contract() {
    let (specs, mut rows) = sample_single_truth_specs();
    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let ctx = SingleTruthContext {
        rejected_tasks: vec![RejectedTaskProof {
            task_id: 10,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            commit: Some("bbbb2222".to_string()),
            landed_commit: None,
            reason: "verify_chain refused task #10: invalid_attestation_signature".to_string(),
        }],
        unverified_landed_tasks: vec![UnverifiedLandedTask {
            task_id: 20,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/d/lib.rs".to_string()]),
            commit: Some("aaaa1111".to_string()),
            landed_commit: None,
        }],
        ..Default::default()
    };
    let summary = attach_spawn(&specs, Some(&anchor), &ctx, &mut rows);
    assert_eq!(rows[3]["single_truth"], json!({"kind": "undefined"}));
    assert_eq!(
        (
            &rows[4]["single_truth"]["kind"],
            &rows[4]["single_truth"]["deploy_event"]
        ),
        (&json!("unverified_live_drift"), &json!(99))
    );
    assert!(
        rows[4]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("task #20"))
    );
    assert_eq!(rows[1]["single_truth"]["kind"], "unproven");
    assert!(
        rows[1]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("invalid_attestation_signature"))
    );
    assert_eq!(
        (
            summary.undefined,
            summary.unproven,
            summary.unverified_live_drift
        ),
        (1, 3, 1)
    );
    assert!(summary.root_proof_hash.is_none());
}

fn attach_spawn(
    specs: &[Spec],
    anchor: Option<&Value>,
    ctx: &SingleTruthContext,
    rows: &mut [Value],
) -> SingleTruthSummary {
    attach_single_truth(
        specs,
        LivePromotionPolicy::SpawnDeployAnchor { anchor },
        ctx,
        rows,
    )
}

#[test]
fn single_truth_deploy_evidence_and_rollback_contract() {
    // Deploy event alone never promotes to live; deploy / verification / runtime stay distinct.
    let (specs, mut dep_rows) = sample_single_truth_specs();
    let dep_anchor = json!({"event": 7, "ok": true, "head": "aaaa1111", "at_ms": 500});
    let empty = SingleTruthContext::default();
    let dep_sum = attach_spawn(&specs, Some(&dep_anchor), &empty, &mut dep_rows);
    assert_eq!(dep_sum.live, 0);
    assert!(
        dep_rows
            .iter()
            .all(|row| row["single_truth"]["kind"] != "live")
    );
    let leaf_a = &dep_rows[1];
    assert_eq!(
        (
            &leaf_a["single_truth"]["kind"],
            &leaf_a["single_truth"]["cause"]
        ),
        (&json!("unproven"), &json!("missing_signature"))
    );
    assert!(
        leaf_a["single_truth"]["next_step"]
            .as_str()
            .is_some_and(|s| s.contains("trusted gate verifier"))
    );
    let ev = &leaf_a["release_evidence"];
    assert_eq!(
        (
            &ev["deploy"]["event"],
            &ev["deploy"]["head"],
            &ev["verification"]["state"],
            &ev["verification"]["source"],
            &ev["runtime"]["state"]
        ),
        (
            &json!(7),
            &json!("aaaa1111"),
            &json!("unproven"),
            &json!("none"),
            &json!("unknown")
        )
    );
    assert!(ev["baseline"].is_null());
    let miss = mission_release_evidence(
        &json!({"baseline": null}),
        Some(&dep_anchor),
        &empty,
        &dep_sum,
        None,
    );
    assert_eq!(
        (
            &miss["deploy"]["event"],
            &miss["verification"]["counts"]["unproven"],
            &miss["runtime"]["state"]
        ),
        (&json!(7), &json!(3), &json!("unknown"))
    );
    assert!(miss["baseline"].is_null());

    // Rollback anchor never promotes newer verified evidence; matching head promotes to live.
    let (_, mut rb_rows) = sample_single_truth_specs();
    let newer = "cccc3333";
    let rolled_back = json!({"event": 12, "ok": true, "head": "bbbb2222", "at_ms": 900});
    let rb_ctx = SingleTruthContext {
        verified_tasks: vec![proof(31, "crates/a/lib.rs", newer, b"newer")],
        verified_chain_head: Some(newer.to_string()),
        verified_chain_commits: BTreeSet::from([newer.to_string()]),
        ..Default::default()
    };
    assert_eq!(
        attach_spawn(&specs, Some(&rolled_back), &rb_ctx, &mut rb_rows).live,
        0
    );
    assert_eq!(
        (
            &rb_rows[1]["single_truth"]["kind"],
            &rb_rows[1]["single_truth"]["commit"],
            &rb_rows[1]["release_evidence"]["deploy"]["head"]
        ),
        (&json!("verified"), &json!(newer), &json!("bbbb2222"))
    );
    let (_, mut live_rows) = sample_single_truth_specs();
    let at_newer = json!({"event": 13, "ok": true, "head": newer, "at_ms": 1_000});
    attach_spawn(&specs, Some(&at_newer), &rb_ctx, &mut live_rows);
    assert_eq!(
        (
            &live_rows[1]["single_truth"]["kind"],
            &live_rows[1]["single_truth"]["deploy_event"]
        ),
        (&json!("live"), &json!(13))
    );
}

#[test]
fn single_truth_rollup_cycles_and_strict_adt_contract() {
    let (specs, mut rows_partial) = sample_single_truth_specs();
    let anchor = json!({"event": 99, "ok": true, "head": "aaaa1111"});
    let proof_b = proof(11, "crates/b/lib.rs", "bbbb2222", b"proof-b");
    let ctx_partial = SingleTruthContext {
        verified_tasks: vec![proof_b.clone()],
        ..Default::default()
    };
    let s_partial = attach_spawn(&specs, Some(&anchor), &ctx_partial, &mut rows_partial);
    assert_eq!(
        (
            &rows_partial[2]["single_truth"]["kind"],
            &rows_partial[2]["single_truth"]["unverified_dependencies"]
        ),
        (&json!("unproven"), &json!(["leaf-a"]))
    );
    assert!(s_partial.root_proof_hash.is_none());

    let (_, mut rows_mixed) = sample_single_truth_specs();
    let ctx_all = SingleTruthContext {
        verified_tasks: vec![
            proof_b,
            proof(12, "crates/a/lib.rs", "aaaa1111", b"proof-a"),
        ],
        ..Default::default()
    };
    let s_mixed = attach_spawn(&specs, Some(&anchor), &ctx_all, &mut rows_mixed);
    assert_eq!(
        (
            &rows_mixed[1]["single_truth"]["kind"],
            &rows_mixed[1]["single_truth"]["deploy_event"],
            &rows_mixed[2]["single_truth"]["kind"],
            &rows_mixed[0]["single_truth"]["kind"],
            s_mixed.live,
            s_mixed.verified,
        ),
        (
            &json!("live"),
            &json!(99),
            &json!("verified"),
            &json!("verified"),
            1,
            2
        )
    );
    assert!(s_mixed.root_proof_hash.is_none());

    let clean_specs = specs[..3].to_vec();
    let mut clean_rows = rows_for(&["domain-root", "leaf-a", "leaf-b"]);
    let s_clean = attach_spawn(&clean_specs, Some(&anchor), &ctx_all, &mut clean_rows);
    assert!(
        s_clean
            .root_proof_hash
            .as_deref()
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    let merged = merge_single_truth_into_graph(json!({}), &s_clean);
    assert_eq!(
        (
            &merged["single_truth_root_proof_hash"],
            &merged["single_truth_counts"]["live"],
            &merged["single_truth_counts"]["verified"]
        ),
        (&json!(s_clean.root_proof_hash), &json!(1), &json!(2))
    );

    let cycle_specs = vec![
        cap("cyc-a", None, "crates/ca/lib.rs", &["cyc-b"], true),
        cap("cyc-b", None, "crates/cb/lib.rs", &["cyc-a"], true),
        cap("cyc-self", None, "crates/cs/lib.rs", &["cyc-self"], true),
    ];
    let mut cycle_rows = rows_for(&["cyc-a", "cyc-b", "cyc-self"]);
    let cyc_ctx = SingleTruthContext {
        verified_tasks: vec![
            proof(21, "crates/ca/lib.rs", "cccc1111", b"ca"),
            proof(22, "crates/cb/lib.rs", "cccc2222", b"cb"),
            proof(23, "crates/cs/lib.rs", "cccc3333", b"cs"),
        ],
        ..Default::default()
    };
    let s_cyc = attach_spawn(&cycle_specs, Some(&anchor), &cyc_ctx, &mut cycle_rows);
    assert!(
        cycle_rows
            .iter()
            .all(|row| row["single_truth"]["kind"] == "unproven")
    );
    assert!(s_cyc.unproven == 3 && s_cyc.root_proof_hash.is_none());
    for bad in [
        r#"{"kind":"undefined","extra":1}"#,
        r#"{"kind":"unproven","reason":"x","extra":1}"#,
    ] {
        assert!(serde_json::from_str::<FeatureTruth>(bad).is_err());
    }
}

#[test]
fn proof_cache_hits_invalidation_and_capacity_cap_contract() {
    let cache: Mutex<HashMap<ProofCacheKey, CachedMissionChainOutcome>> =
        Mutex::new(HashMap::new());
    let cas_dir = PathBuf::from("/tmp/w3b-cache-test-cas");
    let mut trust = TrustPolicy::default();
    trust.gate_keys.insert("gate-1".to_string(), [1u8; 32]);
    let policy_digest = trust_policy_digest(&trust);

    let mut task = json!({
        "id": 101,
        "chain": {
            "contract_digest": Sha256::of(b"contract-a").to_string(),
            "handoff_digest": Sha256::of(b"handoff-a").to_string(),
            "verifier_digest": Sha256::of(b"verifier-1").to_string(),
            "gate_verdict": "accepted"
        }
    });
    let key1 = build_proof_cache_key(&task, &policy_digest, Some(&cas_dir), None).expect("key");
    let thin_key = build_proof_cache_key(&task, &policy_digest, None, None).expect("thin key");
    assert_eq!(thin_key.cas_dir, PathBuf::from("<pg-bundle>"));
    assert_ne!(key1, thin_key);

    let calls = Cell::new(0usize);
    let verified = CachedMissionChainOutcome {
        verified_links: vec![CachedChainLinkProof {
            task_id: 101,
            changed_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            commit: "a".repeat(40),
            proof_hash: Sha256::of(b"proof-101").to_string(),
        }],
        verified_head: Some("a".repeat(40)),
        verified_anchor: None,
        rejected: Vec::new(),
    };
    let run = |k: ProofCacheKey| {
        cached_verify(&cache, Some(k), || {
            calls.set(calls.get() + 1);
            Ok(verified.clone())
        })
        .expect("verified")
    };
    assert_eq!(run(key1.clone()), run(key1));
    assert_eq!(calls.get(), 1);

    task["chain"]["handoff_digest"] = json!(Sha256::of(b"handoff-b").to_string());
    run(build_proof_cache_key(&task, &policy_digest, Some(&cas_dir), None).expect("new key"));
    assert_eq!(calls.get(), 2);

    trust.gate_keys.insert("gate-1".to_string(), [2u8; 32]);
    let rotated = trust_policy_digest(&trust);
    assert_ne!(policy_digest, rotated);
    run(build_proof_cache_key(&task, &rotated, Some(&cas_dir), None).expect("rotated key"));
    assert_eq!(calls.get(), 3);

    for idx in 0..=(PROOF_CACHE_CAP + 5) {
        let task_id = 1000 + i64::try_from(idx).expect("idx");
        let k = ProofCacheKey {
            task_id,
            contract_digest: format!("c-{idx}"),
            handoff_digest: format!("h-{idx}"),
            verifier_digest: None,
            gate_verdict: None,
            trust_policy_digest: "tp".to_string(),
            cas_dir: cas_dir.clone(),
            persisted_chain_digest: None,
        };
        cached_verify(&cache, Some(k), || {
            Ok(CachedMissionChainOutcome {
                verified_links: Vec::new(),
                verified_head: None,
                verified_anchor: None,
                rejected: vec![(task_id, "cap".to_string())],
            })
        })
        .expect("insert bounded");
    }
    assert!(cache.lock().expect("lock cache").len() <= PROOF_CACHE_CAP);
}

#[test]
fn proof_cache_caches_cryptographic_rejections_and_skips_transient_or_empty() {
    use crate::coord_cli::TaskChainVerifyError;

    let cache: Mutex<HashMap<ProofCacheKey, CachedMissionChainOutcome>> =
        Mutex::new(HashMap::new());
    let cas_dir = PathBuf::from("/tmp/w3b-cache-test-cas-2");
    let key_for = |id: i64, c: String, h: String| {
        build_proof_cache_key(
            &json!({"id": id, "chain": {"contract_digest": c, "handoff_digest": h}}),
            "tp",
            Some(&cas_dir),
            None,
        )
    };
    assert!(key_for(201, Sha256::of(b"c").to_string(), String::new()).is_none());
    assert!(key_for(202, "   ".to_string(), Sha256::of(b"h").to_string()).is_none());

    let calls = Cell::new(0usize);
    for _ in 0..2 {
        let out = cached_verify(&cache, None, || {
            calls.set(calls.get() + 1);
            Ok(CachedMissionChainOutcome {
                verified_links: vec![CachedChainLinkProof {
                    task_id: 201,
                    changed_files_set: BTreeSet::new(),
                    commit: "b".repeat(40),
                    proof_hash: Sha256::of(b"p").to_string(),
                }],
                verified_head: Some("b".repeat(40)),
                verified_anchor: None,
                rejected: Vec::new(),
            })
        })
        .expect("uncached ok");
        assert_eq!(out.verified_links.len(), 1);
    }
    assert_eq!(calls.get(), 2);

    let crypto_key = key_for(
        203,
        Sha256::of(b"c-203").to_string(),
        Sha256::of(b"h-203").to_string(),
    )
    .unwrap();
    let crypto_calls = Cell::new(0usize);
    for _ in 0..2 {
        let out = cached_verify(&cache, Some(crypto_key.clone()), || {
            crypto_calls.set(crypto_calls.get() + 1);
            Ok(CachedMissionChainOutcome {
                verified_links: Vec::new(),
                verified_head: None,
                verified_anchor: None,
                rejected: vec![(203, "invalid_signature".to_string())],
            })
        })
        .unwrap();
        assert_eq!(out.rejected, vec![(203, "invalid_signature".to_string())]);
    }
    assert_eq!(crypto_calls.get(), 1);

    let transient_key = key_for(
        204,
        Sha256::of(b"c-204").to_string(),
        Sha256::of(b"h-204").to_string(),
    )
    .unwrap();
    let transient_calls = Cell::new(0usize);
    for _ in 0..2 {
        let err = cached_verify(&cache, Some(transient_key.clone()), || {
            transient_calls.set(transient_calls.get() + 1);
            Err(TaskChainVerifyError::Transient("pg timeout".to_string()).into_message())
        })
        .unwrap_err();
        assert_eq!(err, "pg timeout");
    }
    assert_eq!(transient_calls.get(), 2);
}

pub(super) fn put_src_tree(
    cas: &spawn_host::CasMerkleStore,
    files: &[(&[u8], &[u8])],
) -> spawn_cas::Digest {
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

pub(super) fn record_warm_snap(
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

struct WarmPairFixture {
    _dir: UdsScratch,
    _schema: TestSchema,
    store: PostgresStore,
    cas_dir: PathBuf,
    mission_id: i64,
    c1: i64,
    c2: i64,
    specs: Vec<Spec>,
    trust: TrustPolicy,
}

impl WarmPairFixture {
    fn mission(&self) -> Value {
        self.store
            .objective_missions()
            .expect("objective_missions")
            .as_array()
            .expect("missions")
            .iter()
            .find(|m| m["id"].as_i64() == Some(self.mission_id))
            .expect("mission present")
            .clone()
    }

    fn verify_env<'a>(&'a self, cas_dir: Option<&'a Path>) -> VerifyEnv<'a> {
        VerifyEnv {
            cas_dir,
            trust: Some(&self.trust),
            trust_digest: None,
            config_error: None,
            clock: VerifyClock::from_env(crate::serve::now_ms()),
            prefetched_probes: None,
            prefetched_source_reds: None,
            current_input_digests: None,
            attestation_cache: None,
        }
    }
}

fn mission_task(mission: &Value, id: i64) -> Value {
    mission["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .find(|t| t["id"].as_i64() == Some(id))
        .expect("task")
        .clone()
}

struct GateChildInput<'a> {
    commits: (&'a str, &'a str, &'a str),
    result_snap: Sha256,
    touched_path: &'a str,
    merkle: &'a [MerkleFileChange],
    result_merge: ResultMerge,
}

fn seal_and_gate_task(
    store: &PostgresStore,
    task: i64,
    contract_digest: Sha256,
    input: GateChildInput<'_>,
    gate_seed: &[u8; 32],
    vd: Sha256,
) {
    let (hc, jb, rc) = input.commits;
    let hd = seal_handoff(store, task, contract_digest, hc, "done", input.touched_path);
    let tc = store.task_signing_context(task).expect("ctx").expect("ctx");
    let mut gated = json!({
        "type": "task.gated", "id": task, "verdict": "accepted", "revision": tc.revisions,
        "handoff_digest": hd.to_string(), "handoff_commit": hc,
        "base": jb, "candidate": rc,
        "verifier": "gate-runner-wc", "verifier_digest": vd.to_string(), "log": "ok",
    });
    let ev_digest =
        spawn_postgres::evidence_record_digest("task.gated", &gated).expect("ev digest");
    let stmt = AttestationStatement {
        contract: contract_digest,
        handoff: hd,
        producer: Text::new(&tc.producer).expect("p"),
        producer_model: tc
            .producer_model
            .as_deref()
            .map(|raw| Text::new(raw).expect("producer model")),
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
    gated["attestation_signature"] = json!(crate::coord_cli::test_ed25519_sign_b64u(
        gate_seed,
        &attestation_statement_bytes(&stmt).expect("stmt"),
    ));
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
    policy: &'a TrustPolicy,
    gate_seed: &'a [u8; 32],
    vd: Sha256,
}

fn create_warm_pair(
    store: &PostgresStore,
    source: &str,
    mission_id: i64,
    snaps: &WarmSnaps,
) -> ((i64, Sha256), (i64, Sha256)) {
    let mk_task = |name: &str, file: &str| {
        let task = store
            .task_assign(
                mission_id,
                "ephemeral",
                name,
                &format!("deliver {file}"),
                "default",
            )
            .expect("assign");
        let contract = mk_contract(
            task,
            mission_id,
            source,
            (&snaps.m0, snaps.s0),
            &format!("deliver {file}"),
            LeasePath::File(RepoPath::new(file).expect("file")),
            Sha256::of(b"wc-bundle"),
        );
        store.task_contract(&contract).expect("record contract");
        (task, contract.digest().expect("digest"))
    };
    (mk_task("wc-1", "src/a.rs"), mk_task("wc-2", "src/b.rs"))
}

fn gate_land_and_persist_warm_pair(
    store: &PostgresStore,
    cas_dir: &Path,
    snaps: &WarmSnaps,
    ((c1, d1), (c2, d2)): ((i64, Sha256), (i64, Sha256)),
    trust: &WarmTrust<'_>,
) -> (i64, i64) {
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
    seal_and_gate_task(
        store,
        c2,
        d2,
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
    seal_and_gate_task(
        store,
        c1,
        d1,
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
    for (task, from, to) in [(c2, &snaps.m0, &snaps.m1), (c1, &snaps.m1, &snaps.m2)] {
        store
            .integrator_record(&json!({"type": "task.landed", "id": task, "from": from, "to": to}))
            .expect("land");
        let (bundle, res) = crate::coord_cli::verify_task_chain_classified(
            store,
            Some(cas_dir),
            task,
            Some(to),
            trust.policy,
        )
        .expect("verify");
        crate::coord_cli::persist_verified_chain_bundle(store, task, &bundle, &res)
            .expect("persist");
    }
    (c1, c2)
}

fn setup_warm_pair_fixture(tag: &str, seed_byte: u8) -> WarmPairFixture {
    let (schema, _db_url, store) = connect_test_schema(&format!("feature_map_warm_{tag}"));
    let dir = short_uds_sock_dir("cp-warm-cache");
    let cas_dir = dir.join("cas");
    let cas = spawn_host::CasMerkleStore::open(&cas_dir).expect("open cas");
    let source = &format!("/tmp/spawn-warm-cache-repo-{tag}");
    let mission_id = store
        .mission_add("Warm Cache Pair Mission", &json!([source]), "human")
        .expect("mission_add");
    let backlog = dir.join("backlog");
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
    let pair = create_warm_pair(&store, source, mission_id, &snaps);
    let (c1, c2) = gate_land_and_persist_warm_pair(
        &store,
        &cas_dir,
        &snaps,
        pair,
        &WarmTrust {
            policy: &trust,
            gate_seed: &gate_seed,
            vd,
        },
    );
    WarmPairFixture {
        _dir: dir,
        _schema: schema,
        store,
        cas_dir,
        mission_id,
        c1,
        c2,
        specs: vec![
            cap("leaf-a", None, "src/a.rs", &[], true),
            cap("leaf-b", None, "src/b.rs", &[], true),
        ],
        trust,
    }
}

fn eval_truth_kinds(
    fix: &WarmPairFixture,
    mission: &Value,
    cas_dir: Option<&Path>,
) -> (SingleTruthContext, Vec<String>) {
    let ctx =
        verify_mission_tasks_crypto(&fix.store, mission, None, None, &fix.verify_env(cas_dir));
    let mut rows = rows_for(&["leaf-a", "leaf-b"]);
    attach_spawn(&fix.specs, None, &ctx, &mut rows);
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

#[test]
fn warm_proof_cache_invalidates_on_pg_bundle_tampering() {
    let fix = setup_warm_pair_fixture("cache", 33);
    let mission = fix.mission();
    let seq_for = |id: i64| {
        mission_task(&mission, id)["landed_seq"]
            .as_i64()
            .expect("landed_seq")
    };
    assert!(fix.c1 < fix.c2);
    assert!(
        seq_for(fix.c2) < seq_for(fix.c1),
        "c2 landed first so landed_seq orders c2 before c1"
    );

    let (_ctx_thin1, kinds_thin1) = eval_truth_kinds(&fix, &mission, None);
    let (ctx_thin2, kinds_thin2) = eval_truth_kinds(&fix, &mission, None);
    assert_eq!(kinds_thin1, ["verified", "verified"]);
    assert_eq!(kinds_thin2, ["verified", "verified"]);
    assert_eq!(ctx_thin2.verified_tasks.len(), 2);

    let (c1_dig, c1_orig) = fix
        .store
        .get_chain_bundles(&[fix.c1])
        .expect("get c1")
        .get(&fix.c1)
        .cloned()
        .expect("c1 bundle");
    let mut c1_tampered = c1_orig.clone();
    c1_tampered["links"][0]["attestation"]["signature"] = json!("A".repeat(86));
    fix.store
        .save_chain_bundle(fix.c1, &c1_dig, &c1_tampered)
        .expect("tamper c1");
    let (ctx_tamp, kinds_tamp) = eval_truth_kinds(&fix, &mission, None);
    assert_eq!(kinds_tamp, ["unproven", "verified"]);
    assert!(
        ctx_tamp
            .unverified_landed_tasks
            .iter()
            .any(|t| t.task_id == fix.c1),
        "tampered c1 must remain in unverified_landed_tasks"
    );
    fix.store
        .save_chain_bundle(fix.c1, &c1_dig, &c1_orig)
        .expect("restore c1");
    assert_eq!(
        eval_truth_kinds(&fix, &mission, None).1,
        ["verified", "verified"]
    );
    assert_eq!(
        eval_truth_kinds(&fix, &mission, Some(&fix.cas_dir)).1,
        ["verified", "verified"]
    );
    assert_eq!(
        eval_truth_kinds(&fix, &mission, Some(&fix.cas_dir)).1,
        ["verified", "verified"]
    );
}

fn shared_source_ctx(
    fix: &WarmPairFixture,
    own: &[Value],
    landed: &[&Value],
    moves: &[SourceMovedEdge],
) -> SingleTruthContext {
    let mission = json!({"id": fix.mission_id, "baseline": null, "tasks": own});
    verify_mission_tasks_crypto(
        &fix.store,
        &mission,
        Some((landed.to_vec(), moves, Vec::new())),
        None,
        &fix.verify_env(Some(&fix.cas_dir)),
    )
}

#[test]
fn shared_source_landings_chain_across_siblings_and_recorded_moves() {
    let fix = setup_warm_pair_fixture("shared", 34);
    let mission = fix.mission();
    let task = |id: i64, objective: u32| {
        let mut t = mission_task(&mission, id);
        t["objective"] = json!(objective);
        t
    };
    let (c1, c2) = (task(fix.c1, 7), task(fix.c2, 7));

    let ctx = shared_source_ctx(&fix, std::slice::from_ref(&c1), &[&c2, &c1], &[]);
    let objectives: Vec<(i64, Option<u32>)> = ctx
        .verified_tasks
        .iter()
        .map(|p| (p.task_id, p.objective))
        .collect();
    assert_eq!(objectives, [(fix.c1, Some(7)), (fix.c2, None)], "{ctx:?}");
    assert!(ctx.rejected_tasks.is_empty(), "{ctx:?}");
    assert!(ctx.unverified_landed_tasks.is_empty(), "{ctx:?}");

    let (mut late_c1, mut late_c2) = (c1.clone(), c2.clone());
    late_c1["landed_seq"] = json!(10);
    late_c2["landed_seq"] = json!(20);
    let (a, c) = (
        late_c1["candidate"]
            .as_str()
            .expect("candidate")
            .to_string(),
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
    let bridged = shared_source_ctx(&fix, &own, &landed, &[edge(11, &a, &b), edge(12, &b, c)]);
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
        assert_eq!(gap.rejected_tasks.len(), 1, "{gap:?}");
        assert_eq!(gap.rejected_tasks[0].task_id, fix.c2);
        assert!(
            gap.rejected_tasks[0].reason.contains("broken_chain_link"),
            "{gap:?}"
        );
    }
}

#[test]
fn a_signed_baseline_reanchors_the_landed_chain_past_older_gaps() {
    let fix = setup_warm_pair_fixture("baseline", 35);
    let mission = fix.mission();
    let landed = |id: i64, seq: i64| {
        let mut t = mission_task(&mission, id);
        t["landed_seq"] = json!(seq);
        t
    };
    let (m0, m1, m2) = ("1".repeat(40), "2".repeat(40), "4".repeat(40));
    let result = |id: &str| BaselineCheckResult {
        id: id.to_string(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: 0,
        passed: true,
        tests: 1,
        output_digest: Sha256::of(id.as_bytes()),
        input_digest: None,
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
    fix.store
        .feature_attestation_upsert_for_signer(fix.mission_id, &m0, "", &text, &signature)
        .expect("store baseline");

    let t0 = json!({"id": 9_001, "state": "landed", "landed_seq": 1,
                    "candidate": "7".repeat(40), "chain": {"base_commit": "6".repeat(40)}});
    let gap = |id: i64, seq: i64| json!({"id": id, "state": "landed", "landed_seq": seq});
    let mut specs = fix.specs.clone();
    specs.push(cap("leaf-c", None, "src/c.rs", &[], true));
    let eval = |tasks: Vec<Value>| {
        let m = json!({"id": fix.mission_id, "baseline": m2, "tasks": tasks});
        let ctx = verify_mission_tasks_crypto(
            &fix.store,
            &m,
            None,
            None,
            &fix.verify_env(Some(&fix.cas_dir)),
        );
        let mut rows = rows_for(&["leaf-a", "leaf-b", "leaf-c"]);
        attach_spawn(&specs, None, &ctx, &mut rows);
        let truths = rows
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r["single_truth"]["kind"], r["single_truth"]["commit"]
                )
            })
            .collect::<Vec<_>>();
        (ctx, truths)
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

#[test]
fn fallback_baseline_still_reanchors_past_older_gaps_and_domain_contains_rolls_up() {
    let fix = setup_warm_pair_fixture("reanchor_fb", 36);
    let mission = fix.mission();
    let landed = |id: i64, seq: i64| {
        let mut t = mission_task(&mission, id);
        t["landed_seq"] = json!(seq);
        t
    };
    let (m0, m2) = ("1".repeat(40), "4".repeat(40));
    let store_bl = |commit: &str, ids: &[&str]| {
        let results = ids
            .iter()
            .map(|id| BaselineCheckResult {
                id: (*id).to_string(),
                check_digest: baseline_check_digest("check", "tests"),
                exit: 0,
                passed: true,
                tests: 1,
                output_digest: Sha256::of(id.as_bytes()),
                input_digest: None,
            })
            .collect();
        let stmt = BaselineAttestationStatement {
            commit: CommitId::new(commit).expect("commit"),
            registry_digest: Sha256::of(b"registry"),
            verifier_digest: Sha256::of(b"gate-bin-warm-cache"),
            signer: Text::new("gate-runner-wc").expect("signer"),
            issued_at_ms: Some(crate::serve::now_ms()),
            results,
        };
        let text = String::from_utf8(stmt.encode().expect("encode")).expect("utf8");
        let sig = crate::coord_cli::test_ed25519_sign_b64u(&[36; 32], text.as_bytes());
        fix.store
            .feature_attestation_upsert_for_signer(fix.mission_id, commit, "", &text, &sig)
            .expect("store baseline");
    };
    store_bl(&m0, &["leaf-a", "leaf-b", "leaf-c"]);

    let t0 = json!({"id": 9_101, "state": "landed", "landed_seq": 1,
                    "candidate": "7".repeat(40), "chain": {"base_commit": "6".repeat(40)}});
    let gap = json!({"id": 9_102, "state": "landed", "landed_seq": 2});
    let mut dom = test_spec("domain-contains", "domain", None, None, &[], false);
    dom.relations = ["leaf-a", "leaf-c"]
        .map(|target| Relation {
            kind: "contains".into(),
            target: target.into(),
            label: None,
        })
        .to_vec();
    let specs = vec![
        dom,
        fix.specs[0].clone(),
        fix.specs[1].clone(),
        cap("leaf-c", None, "src/c.rs", &[], true),
    ];
    let anchor = json!({"event": 88, "ok": true, "head": m2, "at_ms": crate::serve::now_ms()});

    // 1. mission_baseline=m0 loads as fallback baseline while live_anchor=m2.
    let m_fb = json!({"id": fix.mission_id, "baseline": m0,
                      "tasks": [t0.clone(), gap.clone(), landed(fix.c2, 3), landed(fix.c1, 5)]});
    let ctx = verify_mission_tasks_crypto(
        &fix.store,
        &m_fb,
        None,
        Some(&anchor),
        &fix.verify_env(Some(&fix.cas_dir)),
    );
    assert!(ctx.rejected_tasks.is_empty(), "{ctx:?}");
    assert!(ctx.unverified_landed_tasks.is_empty(), "{ctx:?}");
    let mut rows = rows_for(&["domain-contains", "leaf-a", "leaf-b", "leaf-c"]);
    let summary = attach_spawn(&specs, Some(&anchor), &ctx, &mut rows);
    assert_eq!((summary.live, summary.unverified_live_drift), (4, 0));
    assert!(summary.root_proof_hash.is_some());

    // 2. Direct signed baseline on deploy anchor m2 ignores pre-baseline rejected tasks
    //    at older commits and rolls up `domain` `contains` children to Live.
    store_bl(&m2, &["leaf-a", "leaf-c"]);
    let pre_rej = json!({"id": 9_104, "state": "landed", "landed_seq": 6,
                         "candidate": "8".repeat(40),
                         "chain": {"base_commit": "7".repeat(40), "touched": ["src/b.rs"]}});
    let m_direct = json!({"id": fix.mission_id, "baseline": m2, "tasks": [t0, gap, pre_rej]});
    let ctx2 = verify_mission_tasks_crypto(
        &fix.store,
        &m_direct,
        None,
        Some(&anchor),
        &fix.verify_env(Some(&fix.cas_dir)),
    );
    assert!(ctx2.rejected_tasks.iter().any(|r| r.task_id == 9_104));
    assert_eq!(
        ctx2.baseline.as_ref().map(|b| b.statement.commit.as_str()),
        Some(m2.as_str())
    );
    let mut rows2 = rows_for(&["domain-contains", "leaf-a", "leaf-b", "leaf-c"]);
    let summary2 = attach_spawn(&specs, Some(&anchor), &ctx2, &mut rows2);
    let kinds: Vec<&str> = rows2
        .iter()
        .map(|r| r["single_truth"]["kind"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(kinds, ["live", "live", "unproven", "live"], "{rows2:?}");
    assert_eq!(summary2.unverified_live_drift, 0);
}

fn assert_missing_trust_and_config_error(fix: &WarmPairFixture) {
    let empty_m = json!({"id": fix.mission_id, "baseline": null, "tasks": []});
    for (config_error, expected_reason, expected_step) in [
        (None, "not set", "Configure SPAWN_TRUST_ANCHORS_FILE"),
        (
            Some("trust anchors file /missing/trust.json does not exist (No such file)"),
            "does not exist",
            "exists on this host",
        ),
    ] {
        let env = VerifyEnv {
            cas_dir: None,
            trust: None,
            trust_digest: None,
            config_error,
            clock: VerifyClock::from_env(crate::serve::now_ms()),
            prefetched_probes: None,
            prefetched_source_reds: None,
            current_input_digests: None,
            attestation_cache: None,
        };
        let ctx = verify_mission_tasks_crypto(&fix.store, &empty_m, None, None, &env);
        let mut rows = rows_for(&["leaf-a"]);
        attach_spawn(&fix.specs[..1], None, &ctx, &mut rows);
        let truth = &rows[0]["single_truth"];
        assert_eq!(truth["cause"], "verification_unavailable");
        assert!(
            truth["reason"]
                .as_str()
                .is_some_and(|r| r.contains(expected_reason)),
            "{truth}"
        );
        assert!(
            truth["next_step"]
                .as_str()
                .is_some_and(|s| s.contains(expected_step)),
            "{truth}"
        );
    }
}

#[test]
fn live_closure_source_move_trust_error_and_squash_drift_contract() {
    let fix = setup_warm_pair_fixture("closure_squash", 37);
    let mission = fix.mission();
    let (mut c1, mut c2) = (
        mission_task(&mission, fix.c1),
        mission_task(&mission, fix.c2),
    );
    c1["landed_seq"] = json!(10);
    c2["landed_seq"] = json!(20);
    let (a, c) = (
        c1["candidate"].as_str().unwrap().to_string(),
        c2["base"].as_str().unwrap().to_string(),
    );
    let c2_head = c2["candidate"].as_str().unwrap().to_string();
    let edge = SourceMovedEdge {
        session_seq: 11,
        from: a.clone(),
        to: c,
    };

    // 1. Across an unsigned source.moved, pre-move commit `a` is cleared from verified_chain_commits
    //    and cannot become Live on post-move anchor `c2_head`; live_closure also holds back a domain
    //    and a dependent capability whose dep `leaf-a` is only Verified (not Live).
    let bridged = shared_source_ctx(&fix, &[c1.clone(), c2.clone()], &[&c1, &c2], &[edge]);
    assert!(bridged.verified_chain_commits.contains(&c2_head));
    assert!(!bridged.verified_chain_commits.contains(&a));
    let mut dep_spec = fix.specs[1].clone();
    dep_spec.relations.push(Relation {
        kind: "depends_on".into(),
        target: "leaf-a".into(),
        label: None,
    });
    let dom = test_spec("domain-all", "domain", None, None, &[], false);
    let mut child_a = fix.specs[0].clone();
    child_a.parent = Some("domain-all".into());
    dep_spec.parent = Some("domain-all".into());
    let specs = vec![dom, child_a, dep_spec];
    let anchor = json!({"event": 91, "ok": true, "head": c2_head, "at_ms": crate::serve::now_ms()});
    let mut rows = rows_for(&["domain-all", "leaf-a", "leaf-b"]);
    let summary = attach_spawn(&specs, Some(&anchor), &bridged, &mut rows);
    assert_eq!((summary.live, summary.verified), (0, 3), "{rows:?}");

    // 2. Missing trust config vs config_error with zero tasks both report verification_unavailable.
    assert_missing_trust_and_config_error(&fix);

    // 3. Squash landing (`landed_commit != candidate`): unverified squash landing on deploy anchor
    //    surfaces UnverifiedLiveDrift naming both commits; verified candidate stays Verified (never Live).
    let (cand, squash) = ("d".repeat(40), "e".repeat(40));
    let sq_anchor =
        json!({"event": 92, "ok": true, "head": squash, "at_ms": crate::serve::now_ms()});
    let unv_task = json!({"id": 9_201, "state": "landed", "landed_seq": 30,
                          "candidate": cand, "landed_commit": squash,
                          "chain": {"touched": ["src/a.rs"]}});
    let sq_m = json!({"id": fix.mission_id, "baseline": "f".repeat(40), "tasks": [unv_task]});
    let ctx_sq = verify_mission_tasks_crypto(
        &fix.store,
        &sq_m,
        None,
        Some(&sq_anchor),
        &fix.verify_env(Some(&fix.cas_dir)),
    );
    let mut sq_rows = rows_for(&["leaf-a"]);
    let sq_sum = attach_spawn(&fix.specs[..1], Some(&sq_anchor), &ctx_sq, &mut sq_rows);
    assert_eq!(sq_sum.unverified_live_drift, 1, "{sq_rows:?}");
    let reason = sq_rows[0]["single_truth"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("squash") && reason.contains(&cand[..12]),
        "{reason}"
    );

    let mut ver_rows = rows_for(&["leaf-a"]);
    attach_spawn(&fix.specs[..1], Some(&sq_anchor), &bridged, &mut ver_rows);
    assert_eq!(ver_rows[0]["single_truth"]["kind"], "verified");
}

#[test]
fn read_map_surfaces_task_evidence_gate_gap_and_squash_commit_from_pg() {
    let schema = TestSchema::new("fm_read_map_evidence");
    let store = schema.store();
    let dir = crate::test_scratch::TestScratch::new("fm", "evidence-pg");
    let reg = dir.join("registry.json");
    std::fs::write(
        &reg,
        json!({
            "schema_version": 1, "initiative_id": "demo",
            "boundary": {"project_name": "demo", "description": "d", "included_categories": [], "exclusions": []},
            "features": [{
                "id": "cap-demo", "title": "Demo", "kind": "capability", "parent": null,
                "summary": "demo", "files": ["src/demo.rs"], "relations": [],
                "provenance": {"objectives": ["001"], "tasks": [], "agents": [], "commits": [],
                               "tests": [], "deploys": [], "artifacts": [], "discussions": []}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let m = store
        .mission_add("Demo", &json!(["/tmp/demo.git"]), "human")
        .unwrap();
    let cfg = json!({"backlog": "/tmp/missing-backlog", "resident": "demo", "features": reg.display().to_string()});
    store
        .mission_configure(m, Some("/g"), "gate", None, Some(&cfg), &[])
        .unwrap();
    let (cand, squash) = ("1".repeat(40), "2".repeat(40));
    let t_sq = store
        .task_assign(m, "ephemeral", "w1", "squash", "default")
        .unwrap();
    store.task_delivered(t_sq, 1).unwrap();
    assert!(store.task_reported(t_sq, "done").unwrap());
    store.integrator_record(&json!({"type": "task.gated", "id": t_sq, "revision": 0, "verdict": "accepted", "base": "0".repeat(40), "candidate": cand})).unwrap();
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": t_sq, "from": "0".repeat(40), "to": squash}),
        )
        .unwrap();
    let t_gap = store
        .task_assign(m, "ephemeral", "w2", "gap", "default")
        .unwrap();
    store.task_delivered(t_gap, 2).unwrap();
    assert!(store.task_reported(t_gap, "done").unwrap());
    let missing = "missing Test(cargo test -p spawn-cli)";
    store.integrator_record(&json!({"type": "task.gated", "id": t_gap, "revision": 0, "verdict": "host_fault", "base": squash, "evidence": "gate_evidence_gap", "missing_evidence": missing, "reason": missing, "backoff_ms": 1_000, "escalate": false})).unwrap();
    std::fs::write(
        &reg,
        json!({
            "schema_version": 1, "initiative_id": "demo",
            "boundary": {"project_name": "demo", "description": "d", "included_categories": [], "exclusions": []},
            "features": [{
                "id": "cap-demo", "title": "Demo", "kind": "capability", "parent": null,
                "summary": "demo", "files": ["src/demo.rs"], "relations": [],
                "provenance": {"objectives": [], "tasks": [t_sq.to_string(), t_gap.to_string()], "agents": [], "commits": [],
                               "tests": [], "deploys": [], "artifacts": [], "discussions": []}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let map = super::read_map(&store, Some(m), 10).unwrap();
    let feat = &map["missions"][0]["features"][0];
    let tasks = feat["evidence"]["tasks"].as_array().unwrap();
    assert_eq!(feat["evidence"]["tasks_total"], 2);
    let sq = tasks.iter().find(|t| t["id"] == t_sq).unwrap();
    assert_eq!(
        (&sq["candidate"], &sq["landed_commit"]),
        (&json!(cand), &json!(squash))
    );
    let gap = tasks.iter().find(|t| t["id"] == t_gap).unwrap();
    assert_eq!(gap["gate_gap"]["missing"], missing);
}

fn runtime_probe_fixture(head: &str, now: i64) -> (Vec<Spec>, SingleTruthContext) {
    use super::super::runtime_obs::{
        RuntimeProbeObservation, RuntimeProbeStatus, RuntimeProbeTarget,
    };
    use spawn_core::feature_coverage::EffectProbe;

    let mut active = cap("cap-active", None, "src/live.rs", &[], true);
    active.effect_probe = Some(EffectProbe::HttpHealth {
        url: "https://creator.chenllm.com/healthz".into(),
        expect_status: 200,
    });
    let mut parked = cap("cap-parked", None, "src/parked.rs", &[], true);
    parked.effect_probe = Some(EffectProbe::ParkedUntilConsumer {
        consumer: "ummInfer".into(),
        reason: "awaiting consumer".into(),
    });
    let ctx = SingleTruthContext {
        mission_baseline: Some(head.to_string()),
        evaluated_at_ms: now,
        verified_tasks: vec![
            VerifiedTaskProof {
                task_id: 1,
                objective: None,
                changed_files_set: ["src/live.rs".to_string()].into_iter().collect(),
                commit: head.to_string(),
                proof_hash: "p1".repeat(32),
            },
            VerifiedTaskProof {
                task_id: 2,
                objective: None,
                changed_files_set: ["src/parked.rs".to_string()].into_iter().collect(),
                commit: head.to_string(),
                proof_hash: "p2".repeat(32),
            },
        ],
        runtime_probes: vec![
            RuntimeProbeObservation {
                target: RuntimeProbeTarget::File {
                    path: "src/live.rs".into(),
                },
                status: RuntimeProbeStatus::Healthy,
                commit: head.to_string(),
                source: "n252-probe".into(),
                detail: Some("200 OK".into()),
                observed_at_ms: now - 1_000,
                expires_at_ms: now + 60_000,
            },
            RuntimeProbeObservation {
                target: RuntimeProbeTarget::File {
                    path: "src/parked.rs".into(),
                },
                status: RuntimeProbeStatus::Healthy,
                commit: head.to_string(),
                source: "n252-probe".into(),
                detail: None,
                observed_at_ms: now - 1_000,
                expires_at_ms: now + 60_000,
            },
        ],
        ..SingleTruthContext::default()
    };
    (vec![active, parked], ctx)
}

#[test]
fn cross_repo_runtime_probe_promotes_verified_to_live_and_respects_parked() {
    let head = "a".repeat(40);
    let now = 1_700_000_000_000i64;
    let (specs, ctx) = runtime_probe_fixture(&head, now);

    // 1. Cross-repo policy: fresh Healthy runtime probe promotes active to Live, parked stays Verified.
    let mut features = vec![json!({"id": "cap-active"}), json!({"id": "cap-parked"})];
    let summary = attach_single_truth(
        &specs,
        LivePromotionPolicy::CrossRepoRuntimeProbe {},
        &ctx,
        &mut features,
    );
    assert_eq!(features[0]["single_truth"]["kind"], "live");
    assert_eq!(features[0]["single_truth"]["deploy_event"], 0);
    assert_eq!(features[1]["single_truth"]["kind"], "verified");
    assert_eq!((summary.live, summary.verified), (1, 1));

    // 2. Undeployed spawn.git policy (`anchor: None`): MUST NOT promote via runtime probe alone.
    let mut spawn_features = vec![json!({"id": "cap-active"}), json!({"id": "cap-parked"})];
    let spawn_summary = attach_spawn(&specs, None, &ctx, &mut spawn_features);
    assert_eq!(spawn_features[0]["single_truth"]["kind"], "verified");
    assert_eq!(spawn_features[1]["single_truth"]["kind"], "verified");
    assert_eq!((spawn_summary.live, spawn_summary.verified), (0, 2));
}

#[test]
fn build_map_enforces_spawn_deploy_vs_cross_repo_live_policy() {
    use super::super::answer::{MapOptions, build_with_fallback};
    use std::collections::BTreeMap;

    let head = "a".repeat(40);
    let now = 1_700_000_000_000i64;
    let (_, ctx) = runtime_probe_fixture(&head, now);

    let dir = std::env::temp_dir().join(format!(
        "spawn-cross-repo-live-{}-{}",
        std::process::id(),
        now
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let reg_path = dir.join("registry.json");
    std::fs::write(
        &reg_path,
        serde_json::to_string(&json!({
            "schema_version": 1,
            "initiative_id": "test-cross-repo",
            "features": [
                {
                    "id": "cap-active", "title": "Active", "summary": "Live endpoint",
                    "kind": "capability", "files": ["src/live.rs"],
                    "verification": { "check": { "kind": "test", "command": "cargo test" } },
                    "effect_probe": { "kind": "http_health", "url": "https://creator.chenllm.com/healthz", "expect_status": 200 }
                },
                {
                    "id": "cap-parked", "title": "Parked", "summary": "Waiting for consumer",
                    "kind": "capability", "files": ["src/parked.rs"],
                    "verification": { "check": { "kind": "test", "command": "cargo test" } },
                    "effect_probe": { "kind": "parked_until_consumer", "consumer": "ummInfer", "reason": "waiting" }
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let reg_str = reg_path.to_str().unwrap();
    let missions = vec![
        json!({
            "id": 1, "text": "Spawn Mission", "state": "active", "baseline": head,
            "sources": ["/m/missions/spawn.git"], "features_file": reg_str, "tasks": [], "objectives": []
        }),
        json!({
            "id": 2, "text": "Creator Mission", "state": "active", "baseline": head,
            "sources": ["/m/missions/creator.git"], "features_file": reg_str, "tasks": [], "objectives": []
        }),
    ];
    let mut single_truth = BTreeMap::new();
    single_truth.insert(1, ctx.clone());
    single_truth.insert(2, ctx);
    let map = build_with_fallback(
        &missions,
        &json!([]),
        &Value::Null,
        &json!([]),
        MapOptions {
            release_head: None,
            fallback: None,
            canonical: Some(Path::new("/m/missions/spawn.git")),
            single_truth: &single_truth,
            now,
        },
    );
    let _ = std::fs::remove_dir_all(&dir);
    let m_spawn = &map["missions"][0];
    let m_creator = &map["missions"][1];
    assert_eq!(m_spawn["mapping"]["error"], Value::Null, "{m_spawn:?}");
    assert_eq!(m_creator["mapping"]["error"], Value::Null, "{m_creator:?}");
    assert_eq!(m_spawn["graph"]["single_truth_counts"]["live"], 0);
    assert_eq!(m_spawn["graph"]["single_truth_counts"]["verified"], 2);
    assert_eq!(m_creator["graph"]["single_truth_counts"]["live"], 1);
    assert_eq!(m_creator["graph"]["single_truth_counts"]["verified"], 1);
}

#[test]
fn feature_truth_rollup_verified_kernel_exhaustive_state_matrix() {
    use super::super::feature_truth_rollup_verified::{
        SpawnFeatureTruthRollupLivePolicyMode as Policy, SpawnFeatureTruthRollupNodeRole as Role,
        SpawnFeatureTruthRollupTruthState as State, spawn_feature_truth_rollup_combine_dep_truth,
        spawn_feature_truth_rollup_reconcile_live_truth,
        spawn_feature_truth_rollup_rollup_base_truth,
    };

    let all_states = [
        State::Undefined,
        State::Unproven,
        State::Verified,
        State::Live,
        State::UnverifiedLiveDrift,
    ];
    for (idx, s) in all_states.iter().enumerate() {
        let code = i32::try_from(idx).unwrap();
        assert_eq!(State::from_i32(code), Some(*s));
        assert_eq!(s.as_i32(), code);
    }
    assert_eq!(State::from_i32(5), None);
    assert_eq!(Role::from_i32(3), None);
    assert_eq!(Policy::from_i32(3), None);

    // 1. Exhaustive 5x5 combiner matrix: associative, commutative, idempotent, fail-closed.
    for a in all_states {
        assert_eq!(spawn_feature_truth_rollup_combine_dep_truth(a, a), a);
        for b in all_states {
            let ab = spawn_feature_truth_rollup_combine_dep_truth(a, b);
            assert_eq!(ab, spawn_feature_truth_rollup_combine_dep_truth(b, a));
            if a == State::UnverifiedLiveDrift || b == State::UnverifiedLiveDrift {
                assert_eq!(ab, State::UnverifiedLiveDrift);
            }
            if ab == State::Live {
                assert_eq!((a, b), (State::Live, State::Live));
            }
            if matches!(ab, State::Verified | State::Live) {
                assert!(matches!(a, State::Verified | State::Live));
                assert!(matches!(b, State::Verified | State::Live));
            }
            for c in all_states {
                let lhs = spawn_feature_truth_rollup_combine_dep_truth(ab, c);
                let bc = spawn_feature_truth_rollup_combine_dep_truth(b, c);
                assert_eq!(lhs, spawn_feature_truth_rollup_combine_dep_truth(a, bc));
            }
        }
    }

    // 2. Exhaustive base-truth rollup matrix.
    for role in [
        Role::DomainEmpty,
        Role::DomainWithChildren,
        Role::Capability,
    ] {
        for defined in [false, true] {
            for own_ok in [false, true] {
                for deps in all_states {
                    let out =
                        spawn_feature_truth_rollup_rollup_base_truth(role, defined, own_ok, deps);
                    assert!(!matches!(out, State::Live | State::UnverifiedLiveDrift));
                    if matches!(
                        deps,
                        State::Undefined | State::Unproven | State::UnverifiedLiveDrift
                    ) {
                        assert_ne!(out, State::Verified);
                    }
                    if role == Role::DomainEmpty {
                        assert_ne!(out, State::Verified);
                    }
                }
            }
        }
    }

    // 3. Exhaustive live reconciliation matrix.
    for base in all_states {
        for deps in all_states {
            for policy in [Policy::NoAnchor, Policy::DeployAnchor, Policy::RuntimeProbe] {
                for parked in [false, true] {
                    for eligible in [false, true] {
                        for drift in [false, true] {
                            let out = spawn_feature_truth_rollup_reconcile_live_truth(
                                base, deps, policy, parked, eligible, drift,
                            );
                            if deps == State::UnverifiedLiveDrift {
                                assert!(!matches!(out, State::Live | State::Verified));
                            }
                            if matches!(deps, State::Undefined | State::Unproven) {
                                assert!(!matches!(out, State::Live | State::Verified));
                            }
                            if parked || policy == Policy::NoAnchor {
                                assert_ne!(out, State::Live);
                            }
                            if policy == Policy::DeployAnchor && deps != State::Live {
                                assert_ne!(out, State::Live);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn single_truth_drifted_dependency_prevents_parent_verified_or_live() {
    let head = "aaaa1111";
    let anchor = json!({"event": 42, "ok": true, "head": head});
    let specs = vec![
        test_spec("domain-root", "domain", None, None, &[], false),
        cap(
            "dep-drifted",
            Some("domain-root"),
            "crates/a/lib.rs",
            &[],
            true,
        ),
        cap(
            "parent-cap",
            Some("domain-root"),
            "crates/b/lib.rs",
            &["dep-drifted"],
            true,
        ),
    ];
    let mut rows = rows_for(&["domain-root", "dep-drifted", "parent-cap"]);
    let ctx = SingleTruthContext {
        verified_tasks: vec![proof(1, "crates/b/lib.rs", head, b"parent-ok")],
        unverified_landed_tasks: vec![UnverifiedLandedTask {
            task_id: 2,
            objective: None,
            touched_files_set: BTreeSet::from(["crates/a/lib.rs".to_string()]),
            commit: Some(head.to_string()),
            landed_commit: None,
        }],
        ..Default::default()
    };
    let summary = attach_spawn(&specs, Some(&anchor), &ctx, &mut rows);
    assert_eq!(rows[1]["single_truth"]["kind"], "unverified_live_drift");
    assert_eq!(rows[2]["single_truth"]["kind"], "unproven");
    assert_eq!(rows[0]["single_truth"]["kind"], "unproven");
    assert_eq!(
        (
            summary.verified,
            summary.live,
            summary.unverified_live_drift
        ),
        (0, 0, 1)
    );
    assert!(summary.root_proof_hash.is_none());
}
