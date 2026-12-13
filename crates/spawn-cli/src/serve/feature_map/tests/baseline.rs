//! Signed `spawn-feature-baseline-v1` attestations in the single-truth map:
//! a trusted baseline at the deploy anchor lifts every passing node to
//! `Live` with a mission root proof hash; a bad signature, an untrusted
//! verifier digest, a changed check, a failed check or another commit
//! never does.

#![cfg(test)]

use serde_json::{Value, json};
use spawn_core::coord::{
    BaselineAttestationStatement, BaselineCheckResult, Sha256, Text, TrustPolicy,
    baseline_check_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::super::chain_proof::{
    BaselineTtlPolicy, SingleTruthSummary, VerifiedTaskProof, VerifyClock, VerifyEnv,
    attach_single_truth, merge_single_truth_into_graph, mission_release_evidence,
    verify_mission_tasks_crypto,
};
use super::chain_proof_e2e::test_spec;

const SIGNER: &str = "orb-gate";

struct Fixture {
    _schema: TestSchema,
    store: PostgresStore,
    mission: i64,
    key: SigningKey,
    trust: TrustPolicy,
}

fn fixture(tag: &str) -> Fixture {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = TestSchema::new(tag);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("connect schema");
    let mission = store
        .mission_add(
            "Baseline Mission",
            &json!(["/tmp/spawn-baseline-repo"]),
            "human",
        )
        .expect("mission_add");
    let key = SigningKey::from_seed(&[42; 32]).unwrap();
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, Sha256::of(b"gate-verifier"));
    Fixture {
        _schema: schema,
        store,
        mission,
        key,
        trust,
    }
}

fn statement(commit: &str) -> BaselineAttestationStatement {
    statement_ids(commit, &["leaf-a", "leaf-b"])
}

fn statement_ids(commit: &str, ids: &[&str]) -> BaselineAttestationStatement {
    statement_ids_at(commit, ids, Some(crate::serve::now_ms()))
}

fn statement_ids_at(
    commit: &str,
    ids: &[&str],
    issued_at_ms: Option<i64>,
) -> BaselineAttestationStatement {
    let result = |id: &str| BaselineCheckResult {
        id: id.to_string(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: 0,
        passed: true,
        tests: 5,
        output_digest: Sha256::of(id.as_bytes()),
    };
    let mut results: Vec<BaselineCheckResult> = ids.iter().map(|id| result(id)).collect();
    results.sort_by(|a, b| a.id.cmp(&b.id));
    BaselineAttestationStatement {
        commit: CommitId::new(commit).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-verifier"),
        signer: Text::new(SIGNER).unwrap(),
        issued_at_ms,
        results,
    }
}

fn store_signed(
    fix: &Fixture,
    at: &str,
    statement: &BaselineAttestationStatement,
    key: &SigningKey,
) {
    let bytes = statement.encode().unwrap();
    let signature = key.sign_b64u(&bytes);
    fix.store
        .feature_attestation_upsert(
            fix.mission,
            at,
            &String::from_utf8(bytes).unwrap(),
            &signature,
        )
        .unwrap();
}

fn evaluate(fix: &Fixture, head: &str) -> (Vec<Value>, SingleTruthSummary, bool) {
    let mission = json!({"id": fix.mission, "baseline": null, "tasks": []});
    evaluate_mission(fix, &mission, Vec::new(), head)
}

fn evaluate_mission(
    fix: &Fixture,
    mission: &Value,
    peers: Vec<i64>,
    head: &str,
) -> (Vec<Value>, SingleTruthSummary, bool) {
    evaluate_with(fix, mission, peers, head, Vec::new())
}

fn evaluate_with(
    fix: &Fixture,
    mission: &Value,
    peers: Vec<i64>,
    head: &str,
    older_tasks: Vec<VerifiedTaskProof>,
) -> (Vec<Value>, SingleTruthSummary, bool) {
    let (rows, summary, verified) = evaluate_rows(fix, mission, peers, head, older_tasks);
    let truths = rows
        .into_iter()
        .map(|row| row["single_truth"].clone())
        .collect();
    (truths, summary, verified)
}

/// The full feature rows (evidence included) for one evaluation.
fn evaluate_rows(
    fix: &Fixture,
    mission: &Value,
    peers: Vec<i64>,
    head: &str,
    older_tasks: Vec<VerifiedTaskProof>,
) -> (Vec<Value>, SingleTruthSummary, bool) {
    let anchor = json!({"event": 7, "ok": true, "head": head, "at_ms": 1_000});
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(&fix.trust),
        config_error: None,
        clock: VerifyClock::from_env(crate::serve::now_ms()),
    };
    let mut ctx = verify_mission_tasks_crypto(
        &fix.store,
        mission,
        (!peers.is_empty()).then(|| (Vec::new(), &[][..], peers)),
        Some(&anchor),
        &env,
    );
    ctx.verified_tasks.extend(older_tasks);
    let mut leaf_a = test_spec(
        "leaf-a",
        "capability",
        Some("domain-root"),
        Some("crates/a/lib.rs"),
        &[],
        true,
    );
    leaf_a.objectives = vec![9];
    let specs = vec![
        test_spec("domain-root", "domain", None, None, &[], false),
        leaf_a,
        test_spec(
            "leaf-b",
            "capability",
            Some("domain-root"),
            Some("crates/b/lib.rs"),
            &["leaf-a"],
            true,
        ),
    ];
    let mut rows = vec![
        json!({"id": "domain-root"}),
        json!({"id": "leaf-a"}),
        json!({"id": "leaf-b"}),
    ];
    let summary = attach_single_truth(&specs, Some(&anchor), &ctx, &mut rows);
    (rows, summary, ctx.baseline.is_some())
}

fn kinds(truths: &[Value]) -> Vec<&str> {
    truths
        .iter()
        .map(|t| t["kind"].as_str().unwrap_or_default())
        .collect()
}

#[test]
fn a_trusted_baseline_at_the_anchor_lifts_every_node_live_with_a_root_hash() {
    let fix = fixture("feature_map_baseline_live");
    let head = "a1".repeat(20);
    store_signed(&fix, &head, &statement(&head), &fix.key);
    let (truths, summary, verified) = evaluate(&fix, &head);
    assert!(verified);
    assert_eq!(kinds(&truths), ["live", "live", "live"], "{truths:?}");
    assert!(
        truths
            .iter()
            .all(|t| t["commit"] == head.as_str() && t["deploy_event"] == 7)
    );
    let root = summary
        .root_proof_hash
        .clone()
        .expect("a mission root proof hash");
    assert!(root.starts_with("sha256:"));
    let graph = merge_single_truth_into_graph(json!({}), &summary);
    assert_eq!(graph["single_truth_root_proof_hash"], json!(root));
    assert_eq!(graph["single_truth_counts"]["live"], 3);
}

#[test]
fn bad_signatures_untrusted_verifiers_and_other_commits_fail_closed() {
    let fix = fixture("feature_map_baseline_refused");
    let head = "b2".repeat(20);
    let stranger = SigningKey::from_seed(&[9; 32]).unwrap();
    store_signed(&fix, &head, &statement(&head), &stranger);
    let (truths, summary, verified) = evaluate(&fix, &head);
    assert!(!verified, "a stranger's signature is refused");
    assert_eq!(kinds(&truths), ["unproven", "unproven", "unproven"]);
    assert!(summary.root_proof_hash.is_none());

    let mut untrusted = statement(&head);
    untrusted.verifier_digest = Sha256::of(b"another gate");
    store_signed(&fix, &head, &untrusted, &fix.key);
    assert!(
        !evaluate(&fix, &head).2,
        "an unapproved verifier_digest is refused"
    );

    let other = "c3".repeat(20);
    store_signed(&fix, &head, &statement(&other), &fix.key);
    assert!(
        !evaluate(&fix, &head).2,
        "a statement for another commit is refused"
    );
    store_signed(&fix, &other, &statement(&other), &fix.key);
    let (truths, _, verified) = evaluate(&fix, &head);
    assert!(!verified, "no baseline is stored at the anchor head");
    assert_eq!(kinds(&truths), ["unproven", "unproven", "unproven"]);
}

#[test]
fn changed_checks_and_failed_results_stay_unproven() {
    let fix = fixture("feature_map_baseline_checks");
    let head = "d4".repeat(20);
    let mut changed = statement(&head);
    changed.results[0].check_digest = baseline_check_digest("check", "clippy");
    store_signed(&fix, &head, &changed, &fix.key);
    let (truths, summary, verified) = evaluate(&fix, &head);
    assert!(verified);
    assert_eq!(
        kinds(&truths),
        ["unproven", "unproven", "unproven"],
        "{truths:?}"
    );
    assert_eq!(truths[2]["unverified_dependencies"], json!(["leaf-a"]));
    assert!(summary.root_proof_hash.is_none());

    let mut failed = statement(&head);
    failed.results[1].passed = false;
    failed.results[1].exit = 1;
    store_signed(&fix, &head, &failed, &fix.key);
    let (truths, summary, _) = evaluate(&fix, &head);
    assert_eq!(
        kinds(&truths),
        ["unproven", "live", "unproven"],
        "{truths:?}"
    );
    assert!(summary.root_proof_hash.is_none());
}

/// Another project's mission, whose main `B` is not the deploy head, takes
/// the signed baseline at `B`, a sibling mission's on its source too:
/// `verified` at `B`, never `live`, not poisoned by an earlier landing that
/// lacks a chain proof, and a check that failed at `B` names that failure.
#[test]
fn a_baseline_at_the_missions_own_main_verifies_and_names_its_failures() {
    let fix = fixture("feature_map_baseline_own_main");
    let source = json!(["/tmp/spawn-baseline-repo"]);
    let sibling = fix.store.mission_add("Sibling", &source, "human").unwrap();
    let (main, deploy) = ("e5".repeat(20), "f6".repeat(20));
    let mut failed = statement(&main);
    failed.results[1].passed = false;
    failed.results[1].exit = 3;
    let bytes = failed.encode().unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    let signature = fix.key.sign_b64u(&bytes);
    let stored = fix
        .store
        .feature_attestation_upsert(sibling, &main, &text, &signature);
    stored.unwrap();
    let unproven_landing =
        json!({"id": 1, "state": "landed", "objective": 9, "candidate": "0a".repeat(20)});
    let mission = json!({"id": fix.mission, "baseline": main, "tasks": [unproven_landing]});

    assert!(!evaluate_mission(&fix, &mission, Vec::new(), &deploy).2);
    let (truths, _, verified) = evaluate_mission(&fix, &mission, vec![sibling], &deploy);
    assert!(verified, "the sibling's baseline at main is found");
    assert_eq!(
        kinds(&truths),
        ["unproven", "verified", "unproven"],
        "{truths:?}"
    );
    assert_eq!(truths[1]["commit"], main.as_str());
    let reason = format!("baseline check did not pass at {} (exit 3)", &main[..12]);
    assert_eq!(truths[2]["reason"], reason, "{truths:?}");
}

/// A direct baseline at the target that failed `leaf-a`'s check, or ran
/// another one, fails closed: an older verified task never masks it.
/// The release evidence names the four kinds separately: the deploy version,
/// the signed task-line baseline, the verification source, and runtime. A
/// signed baseline proves Live without any runtime observation.
#[test]
fn a_trusted_baseline_separates_deploy_baseline_verification_and_runtime() {
    let fix = fixture("feature_map_baseline_evidence");
    let head = "c8".repeat(20);
    store_signed(&fix, &head, &statement(&head), &fix.key);
    let mission = json!({"id": fix.mission, "baseline": head, "tasks": []});
    let (rows, _, verified) = evaluate_rows(&fix, &mission, Vec::new(), &head, Vec::new());
    assert!(verified);

    let leaf = &rows[1];
    assert_eq!(leaf["single_truth"]["kind"], "live");
    let evidence = &leaf["release_evidence"];
    assert_eq!(evidence["deploy"]["event"], 7);
    assert_eq!(evidence["deploy"]["head"], head.as_str());
    assert_eq!(evidence["deploy"]["at_ms"], 1_000);
    assert_eq!(evidence["baseline"]["commit"], head.as_str());
    assert_eq!(evidence["baseline"]["signed"], true);
    assert_eq!(evidence["verification"]["state"], "live");
    assert_eq!(evidence["verification"]["source"], "signed_baseline");
    assert_eq!(evidence["verification"]["commit"], head.as_str());
    assert_eq!(evidence["runtime"]["state"], "unknown");
    assert_eq!(evidence["runtime"]["source"], "none");
}

/// An untrusted or tampered signature is named as such and never lifts a
/// feature to Live; a later correct signature does.
#[test]
fn untrusted_and_tampered_baselines_are_named_and_never_live() {
    let fix = fixture("feature_map_baseline_untrusted");
    let head = "d9".repeat(20);
    let stranger = SigningKey::from_seed(&[7; 32]).unwrap();
    store_signed(&fix, &head, &statement(&head), &stranger);
    let mission = json!({"id": fix.mission, "baseline": head, "tasks": []});
    let (rows, summary, verified) = evaluate_rows(&fix, &mission, Vec::new(), &head, Vec::new());
    assert!(!verified);
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["kind"], "unproven");
    assert_eq!(rows[1]["single_truth"]["cause"], "untrusted_signature");
    assert_eq!(
        rows[1]["release_evidence"]["verification"]["state"],
        "untrusted"
    );
    assert!(
        rows[1]["single_truth"]["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("trusted gate verifier")),
        "{:?}",
        rows[1]["single_truth"]
    );

    // A statement changed after signing verifies no better.
    let signed = statement(&head);
    let bytes = signed.encode().unwrap();
    let signature = fix.key.sign_b64u(&bytes);
    let mut tampered = statement(&head);
    tampered.results[0].passed = false;
    tampered.results[0].exit = 1;
    fix.store
        .feature_attestation_upsert(
            fix.mission,
            &head,
            &String::from_utf8(tampered.encode().unwrap()).unwrap(),
            &signature,
        )
        .unwrap();
    let (rows, summary, verified) = evaluate_rows(&fix, &mission, Vec::new(), &head, Vec::new());
    assert!(!verified);
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["cause"], "untrusted_signature");

    store_signed(&fix, &head, &statement(&head), &fix.key);
    let (rows, summary, verified) = evaluate_rows(&fix, &mission, Vec::new(), &head, Vec::new());
    assert!(verified, "the trusted signature proves the feature");
    assert_eq!(summary.live, 3);
    assert_eq!(rows[1]["single_truth"]["kind"], "live");
}

/// An old signature for a previous commit never overwrites a newer deploy:
/// the feature is Verified at the old commit, not Live. A feature the old
/// baseline does not cover is a stale signature, and a late replay of the old
/// signature changes nothing. A new signature on the new deploy does.
#[test]
fn an_old_signature_never_overwrites_a_newer_deploy() {
    let fix = fixture("feature_map_baseline_stale");
    let (old, new) = ("e1".repeat(20), "f2".repeat(20));
    store_signed(&fix, &old, &statement_ids(&old, &["leaf-a"]), &fix.key);
    let mission = json!({"id": fix.mission, "baseline": old, "tasks": []});

    let (rows, summary, verified) = evaluate_rows(&fix, &mission, Vec::new(), &new, Vec::new());
    assert!(
        verified,
        "the old baseline is still valid evidence at its commit"
    );
    assert_eq!(summary.live, 0, "nothing is live on the newer deploy");
    assert_eq!(rows[1]["single_truth"]["kind"], "verified");
    assert_eq!(rows[1]["single_truth"]["commit"], old.as_str());
    assert_eq!(rows[1]["release_evidence"]["deploy"]["head"], new.as_str());
    assert_eq!(rows[2]["single_truth"]["kind"], "unproven");
    assert_eq!(rows[2]["single_truth"]["cause"], "stale_signature");
    assert!(
        rows[2]["single_truth"]["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("Re-run")),
        "{:?}",
        rows[2]["single_truth"]
    );

    // A late replay of the old signature (same commit) changes nothing.
    store_signed(&fix, &old, &statement_ids(&old, &["leaf-a"]), &fix.key);
    let (rows, summary, _) = evaluate_rows(&fix, &mission, Vec::new(), &new, Vec::new());
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["kind"], "verified");
    assert_eq!(rows[2]["single_truth"]["cause"], "stale_signature");

    // A signature on the new deploy is the only thing that makes it Live.
    store_signed(&fix, &new, &statement(&new), &fix.key);
    let (rows, summary, verified) = evaluate_rows(&fix, &mission, Vec::new(), &new, Vec::new());
    assert!(verified);
    assert_eq!(summary.live, 3);
    assert_eq!(rows[1]["single_truth"]["deploy_event"], 7);
    assert_eq!(rows[1]["release_evidence"]["deploy"]["head"], new.as_str());
    assert_eq!(
        rows[1]["release_evidence"]["baseline"]["commit"],
        new.as_str()
    );
}

/// Two published deploys: the anchor picks the newest, and a rollback to an
/// older head cannot resurrect the newer commit's Live state.
#[test]
fn concurrent_deploys_and_a_rollback_anchor_pick_one_version() {
    let fix = fixture("feature_map_baseline_rollback");
    let (older, newer) = ("a3".repeat(20), "b4".repeat(20));
    store_signed(&fix, &older, &statement(&older), &fix.key);
    store_signed(&fix, &newer, &statement(&newer), &fix.key);
    let mission = json!({"id": fix.mission, "baseline": newer, "tasks": []});

    let (rows, summary, _) = evaluate_rows(&fix, &mission, Vec::new(), &newer, Vec::new());
    assert_eq!(summary.live, 3);
    assert_eq!(rows[1]["single_truth"]["commit"], newer.as_str());
    assert_eq!(
        rows[1]["release_evidence"]["deploy"]["head"],
        newer.as_str()
    );

    // Rollback: the newest deploy ships the older commit.
    let (rows, summary, _) = evaluate_rows(&fix, &mission, Vec::new(), &older, Vec::new());
    assert_eq!(summary.live, 3, "the older head has its own signature");
    assert_eq!(rows[1]["single_truth"]["commit"], older.as_str());
    assert_eq!(
        rows[1]["release_evidence"]["deploy"]["head"],
        older.as_str()
    );
    assert_ne!(rows[1]["single_truth"]["commit"], newer.as_str());
}

#[test]
fn a_failing_direct_baseline_is_never_masked_by_an_older_verified_task() {
    let fix = fixture("feature_map_baseline_no_mask");
    let head = "a7".repeat(20);
    let older = VerifiedTaskProof {
        task_id: 3,
        objective: Some(9),
        changed_files_set: ["crates/a/lib.rs".to_string()].into(),
        commit: "0b".repeat(20),
        proof_hash: Sha256::of(b"older task").to_string(),
    };
    let mission = json!({"id": fix.mission, "baseline": null, "tasks": []});
    let mut failed = statement(&head);
    failed.results[0].passed = false;
    failed.results[0].exit = 1;
    let mut changed = statement(&head);
    changed.results[0].check_digest = baseline_check_digest("check", "clippy");
    for broken in [failed, changed] {
        store_signed(&fix, &head, &broken, &fix.key);
        let (truths, _, verified) =
            evaluate_with(&fix, &mission, Vec::new(), &head, vec![older.clone()]);
        assert!(verified);
        assert_eq!(truths[1]["kind"], "unproven", "{truths:?}");
    }
}

fn eval_with_clock(
    fix: &Fixture,
    mission: &Value,
    anchor: &Value,
    clock: VerifyClock,
) -> (Vec<Value>, SingleTruthSummary, Value) {
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(&fix.trust),
        config_error: None,
        clock,
    };
    let ctx = verify_mission_tasks_crypto(&fix.store, mission, None, Some(anchor), &env);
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
    ];
    let mut rows = vec![
        json!({"id": "domain-root"}),
        json!({"id": "leaf-a"}),
        json!({"id": "leaf-b"}),
    ];
    let summary = attach_single_truth(&specs, Some(anchor), &ctx, &mut rows);
    let m_ev = mission_release_evidence(mission, Some(anchor), &ctx, &summary, None);
    (rows, summary, m_ev)
}

/// Issue #754 Part 1: verifier-authored signature TTL, hotfix non-exemption,
/// bounded rollback grace, missing timestamp fail-closed, and fresh re-sign recovery.
#[test]
fn baseline_signature_ttl_enforces_expiry_hotfix_and_bounded_rollback_grace() {
    let fix = fixture("feature_map_baseline_ttl");
    let head = "ab".repeat(20);
    let mission = json!({"id": fix.mission, "baseline": head, "tasks": []});
    let clock = |now_ms: i64| VerifyClock {
        now_ms,
        ttl_policy: BaselineTtlPolicy {
            ttl: 100_000,
            rollback_grace: 20_000,
            max_future_skew: 5_000,
        },
        runtime_probe_max_ttl_ms: 60_000,
    };

    store_signed(
        &fix,
        &head,
        &statement_ids_at(&head, &["leaf-a", "leaf-b"], Some(1_000_000)),
        &fix.key,
    );
    let forward = json!({"event": 10, "ok": true, "head": head, "at_ms": 1_050_000, "reason": "self-upgrade v2"});
    let (rows, summary, m_ev) = eval_with_clock(&fix, &mission, &forward, clock(1_080_000));
    assert_eq!(summary.live, 3);
    assert_eq!(
        rows[1]["release_evidence"]["baseline"]["ttl_state"],
        "fresh"
    );
    assert_eq!(m_ev["baseline"]["expires_at_ms"], 1_100_000);

    // Hotfix with expired baseline -> NEVER exempt -> StaleSignature.
    let hotfix = json!({"event": 11, "ok": true, "head": head, "at_ms": 1_110_000, "reason": "hotfix patch"});
    let (rows, summary, m_ev) = eval_with_clock(&fix, &mission, &hotfix, clock(1_120_000));
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["cause"], "stale_signature");
    assert_eq!(m_ev["baseline"]["ttl_state"], "expired");

    // Explicit rollback within bounded grace -> Live with rollback_grace; past grace -> StaleSignature.
    let rollback = json!({"event": 12, "ok": true, "head": head, "at_ms": 1_115_000, "reason": "rollback v2 -> v1"});
    let (rows, summary, _) = eval_with_clock(&fix, &mission, &rollback, clock(1_130_000));
    assert_eq!(summary.live, 3);
    assert_eq!(
        rows[1]["release_evidence"]["baseline"]["ttl_state"],
        "rollback_grace"
    );
    assert_eq!(
        rows[1]["release_evidence"]["baseline"]["rollback_grace_until_ms"],
        1_135_000
    );
    let (rows, summary, _) = eval_with_clock(&fix, &mission, &rollback, clock(1_135_001));
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["cause"], "stale_signature");

    // Missing timestamp -> StaleSignature even on rollback; future skew -> UntrustedSignature.
    store_signed(
        &fix,
        &head,
        &statement_ids_at(&head, &["leaf-a", "leaf-b"], None),
        &fix.key,
    );
    let (rows, summary, _) = eval_with_clock(&fix, &mission, &rollback, clock(1_120_000));
    assert_eq!(summary.live, 0);
    assert_eq!(
        rows[1]["release_evidence"]["baseline"]["ttl_state"],
        "missing_timestamp"
    );
    store_signed(
        &fix,
        &head,
        &statement_ids_at(&head, &["leaf-a", "leaf-b"], Some(1_200_000)),
        &fix.key,
    );
    let (rows, summary, _) = eval_with_clock(&fix, &mission, &forward, clock(1_120_000));
    assert_eq!(summary.live, 0);
    assert_eq!(rows[1]["single_truth"]["cause"], "untrusted_signature");

    // Fresh re-sign on the deployed commit recovers immediately to Live.
    store_signed(
        &fix,
        &head,
        &statement_ids_at(&head, &["leaf-a", "leaf-b"], Some(1_120_000)),
        &fix.key,
    );
    let (rows, summary, _) = eval_with_clock(&fix, &mission, &forward, clock(1_120_000));
    assert_eq!(summary.live, 3);
    assert_eq!(rows[1]["single_truth"]["kind"], "live");
}

/// Issue #754 Part 2: per-feature online runtime observation via PG probes
/// (route/file/scenario), expiry fallback to unknown, commit scoping, and
/// strict orthogonality (healthy probe never lifts unproven to verified/live).
#[test]
fn per_feature_runtime_probes_attribute_expire_and_never_fabricate_proofs() {
    let fix = fixture("feature_map_runtime_probes");
    let (head, old) = ("cd".repeat(20), "ef".repeat(20));
    let mission = json!({"id": fix.mission, "baseline": head, "sources": ["/tmp/spawn-baseline-repo"], "tasks": []});
    let anchor = json!({"event": 21, "ok": true, "head": head, "at_ms": 1_000_000});
    let clock = |now_ms: i64| VerifyClock {
        now_ms,
        ttl_policy: BaselineTtlPolicy::default(),
        runtime_probe_max_ttl_ms: 60_000,
    };

    fix.store
        .feature_runtime_probe_upsert(&spawn_postgres::FeatureRuntimeProbe {
            mission_id: fix.mission,
            target_kind: "file",
            target: "crates/a/lib.rs",
            commit: &head,
            status: "healthy",
            source: "http_probe",
            detail: Some("200 OK"),
            observed_at_ms: 1_010_000,
            expires_at_ms: 1_040_000,
        })
        .unwrap();
    fix.store
        .feature_runtime_probe_upsert(&spawn_postgres::FeatureRuntimeProbe {
            mission_id: fix.mission,
            target_kind: "file",
            target: "crates/b/lib.rs",
            commit: &old,
            status: "healthy",
            source: "http_probe",
            detail: None,
            observed_at_ms: 1_010_000,
            expires_at_ms: 1_040_000,
        })
        .unwrap();

    // Healthy probe never lifts unproven -> verified/live; unobserved stays unknown.
    let (rows, _, m_ev) = eval_with_clock(&fix, &mission, &anchor, clock(1_020_000));
    assert_eq!(rows[1]["single_truth"]["kind"], "unproven");
    assert_eq!(rows[1]["release_evidence"]["runtime"]["state"], "healthy");
    assert_eq!(rows[2]["release_evidence"]["runtime"]["state"], "unknown");
    assert_eq!(rows[2]["release_evidence"]["runtime"]["source"], "none");
    assert_eq!(rows[0]["release_evidence"]["runtime"]["state"], "unknown");
    assert_eq!(m_ev["runtime"]["state"], "unknown");
    assert_eq!(m_ev["runtime"]["healthy_features"], 1);
    assert_eq!(m_ev["runtime"]["unobserved_features"], 1);

    // Expired probe falls back to unknown (stale=true), never a feature failure.
    let (rows, _, m_ev) = eval_with_clock(&fix, &mission, &anchor, clock(1_045_000));
    assert_eq!(rows[1]["release_evidence"]["runtime"]["state"], "unknown");
    assert_eq!(rows[1]["release_evidence"]["runtime"]["stale"], true);
    assert_eq!(m_ev["runtime"]["state"], "unknown");

    // Red probe on leaf-b marks leaf-b, domain-root, and mission red while leaf-a stays healthy.
    fix.store
        .feature_runtime_probe_upsert(&spawn_postgres::FeatureRuntimeProbe {
            mission_id: fix.mission,
            target_kind: "file",
            target: "crates/b/lib.rs",
            commit: &head,
            status: "red",
            source: "canary",
            detail: Some("503 backend timeout"),
            observed_at_ms: 1_020_000,
            expires_at_ms: 1_050_000,
        })
        .unwrap();
    let (rows, _, m_ev) = eval_with_clock(&fix, &mission, &anchor, clock(1_025_000));
    assert_eq!(rows[1]["release_evidence"]["runtime"]["state"], "healthy");
    assert_eq!(rows[2]["release_evidence"]["runtime"]["state"], "red");
    assert_eq!(rows[0]["release_evidence"]["runtime"]["state"], "red");
    assert_eq!(m_ev["runtime"]["state"], "red");
    assert_eq!(m_ev["runtime"]["red_features"], 1);
}
