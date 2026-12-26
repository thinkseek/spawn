#![cfg(test)]

use serde_json::json;
use spawn_core::coord::{
    BaselineAttestationStatement, BaselineCheckResult, Sha256, Text, TrustPolicy,
    baseline_check_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;
use spawn_postgres::testing::TestSchema;

use super::super::chain_proof::{
    LivePromotionPolicy, VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
};
use super::chain_proof_e2e::test_spec;

const SIGNER: &str = "orb-gate";

#[test]
fn signed_baseline_attestation_lifts_trusted_and_rejects_tampered() {
    let schema = TestSchema::new("fm_baseline");
    let store = schema.store();
    let mission_id = store
        .mission_add(
            "Baseline Mission",
            &json!(["/tmp/spawn-baseline-repo"]),
            "human",
        )
        .unwrap();
    let key = SigningKey::from_seed(&[42; 32]).unwrap();
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, Sha256::of(b"gate-verifier"));

    let head = "1111111111111111111111111111111111111111";
    let stmt = BaselineAttestationStatement {
        commit: CommitId::new(head).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-verifier"),
        signer: Text::new(SIGNER).unwrap(),
        issued_at_ms: Some(crate::serve::now_ms()),
        results: vec![BaselineCheckResult {
            id: "leaf-a".into(),
            check_digest: baseline_check_digest("check", "tests"),
            exit: 0,
            passed: true,
            tests: 5,
            output_digest: Sha256::of(b"leaf-a"),
            input_digest: None,
        }],
    };
    let bytes = stmt.encode().unwrap();
    let sig = key.sign_b64u(&bytes);
    store
        .feature_attestation_upsert(mission_id, head, &String::from_utf8(bytes).unwrap(), &sig)
        .unwrap();

    let mission_v = json!({"id": mission_id, "baseline": null, "tasks": []});
    let anchor = json!({"event": 7, "ok": true, "head": head, "at_ms": 1_000});
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(&trust),
        trust_digest: None,
        config_error: None,
        clock: VerifyClock::from_env(crate::serve::now_ms()),
        prefetched_probes: None,
        prefetched_source_reds: None,
        current_input_digests: None,
    };
    let ctx = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let specs = vec![
        test_spec("leaf-a", "capability", None, None, &[], true),
        test_spec("leaf-b", "capability", None, None, &[], true),
    ];
    let mut rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let summary = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx,
        &mut rows,
    );
    assert_eq!((summary.live, summary.unproven), (1, 1));
    assert_eq!(
        rows[1]["single_truth"]["cause"], "missing_signature",
        "uncovered feature on a valid signed baseline must report missing_signature: {rows:?}"
    );

    store
        .feature_attestation_upsert(mission_id, head, "{}", "bad-sig")
        .unwrap();
    let ctx_bad = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let mut bad_rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let bad_sum = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx_bad,
        &mut bad_rows,
    );
    assert_eq!(bad_sum.verified, 0);
    assert_eq!(bad_rows[0]["single_truth"]["cause"], "untrusted_signature");
    assert!(
        bad_rows[0]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("canonical statement")),
        "tampered baseline rejection reason must surface: {bad_rows:?}"
    );
}

fn check_result(id: &str, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.into(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: i32::from(!passed),
        passed,
        tests: 3,
        output_digest: Sha256::of(id.as_bytes()),
        input_digest: None,
    }
}

fn store_signed(
    store: &spawn_postgres::PostgresStore,
    mission_id: i64,
    key: &SigningKey,
    stmt: &BaselineAttestationStatement,
) {
    let bytes = stmt.encode().unwrap();
    let sig = key.sign_b64u(&bytes);
    store
        .feature_attestation_upsert_for_signer(
            mission_id,
            stmt.commit.as_str(),
            stmt.signer.as_str(),
            &String::from_utf8(bytes).unwrap(),
            &sig,
        )
        .unwrap();
}

fn eval_two_leaves(
    store: &spawn_postgres::PostgresStore,
    mission_id: i64,
    head: &str,
    now: i64,
    trust: &TrustPolicy,
) -> (
    super::super::chain_proof::SingleTruthContext,
    Vec<serde_json::Value>,
    super::super::chain_proof::SingleTruthSummary,
) {
    let mission_v = json!({"id": mission_id, "baseline": null, "tasks": []});
    let anchor = json!({"event": 9, "ok": true, "head": head, "at_ms": now});
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(trust),
        trust_digest: None,
        config_error: None,
        clock: VerifyClock::from_env(now),
        prefetched_probes: None,
        prefetched_source_reds: None,
        current_input_digests: None,
    };
    let specs = vec![
        test_spec("leaf-a", "capability", None, None, &[], true),
        test_spec("leaf-b", "capability", None, None, &[], true),
    ];
    let ctx = verify_mission_tasks_crypto(store, &mission_v, None, Some(&anchor), &env);
    let mut rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let summary = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx,
        &mut rows,
    );
    (ctx, rows, summary)
}

#[test]
fn multi_signer_baseline_merges_disjoint_results_and_fails_closed_on_conflict() {
    let schema = TestSchema::new("fm_baseline_multi");
    let store = schema.store();
    let mission_id = store
        .mission_add("Multi Signer", &json!(["/tmp/spawn-multi-repo"]), "human")
        .unwrap();
    let (key_a, key_b) = (
        SigningKey::from_seed(&[11; 32]).unwrap(),
        SigningKey::from_seed(&[22; 32]).unwrap(),
    );
    let (signer_a, signer_b) = ("n252-gate", "orb-gate");
    let (ver_a, ver_b) = (Sha256::of(b"verifier-n252"), Sha256::of(b"verifier-orb"));
    let reg = Sha256::of(b"shared-registry");

    let mut trust = TrustPolicy::default();
    for (s, k, v) in [(signer_a, &key_a, ver_a), (signer_b, &key_b, ver_b)] {
        trust.insert_gate_key(s, k.public_key().0);
        trust.insert_gate_verifier_digest(s, v);
    }

    let head = "2222222222222222222222222222222222222222";
    let now = crate::serve::now_ms();
    let put = |key: &SigningKey, signer: &str, r, v, ts, results| {
        let st = BaselineAttestationStatement {
            commit: CommitId::new(head).unwrap(),
            registry_digest: r,
            verifier_digest: v,
            signer: Text::new(signer).unwrap(),
            issued_at_ms: Some(ts),
            results,
        };
        store_signed(&store, mission_id, key, &st);
    };

    // 1. Disjoint results from both trusted signers merge cleanly; both features become live.
    put(
        &key_a,
        signer_a,
        reg,
        ver_a,
        now - 10_000,
        vec![check_result("leaf-a", true)],
    );
    put(
        &key_b,
        signer_b,
        reg,
        ver_b,
        now - 5_000,
        vec![check_result("leaf-b", true)],
    );
    let (ctx, rows, summary) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert_eq!(
        ctx.baseline.as_ref().unwrap().statement.issued_at_ms,
        Some(now - 10_000)
    );
    assert_eq!((summary.live, summary.unproven), (2, 0), "{rows:?}");

    // 2. Same feature ID: signer_a passes leaf-a, signer_b fails leaf-a -> fail closed (unproven).
    put(
        &key_b,
        signer_b,
        reg,
        ver_b,
        now - 2_000,
        vec![check_result("leaf-a", false), check_result("leaf-b", true)],
    );
    let (_, conflict_rows, conflict_sum) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert_eq!((conflict_sum.live, conflict_sum.unproven), (1, 1));
    assert_eq!(conflict_rows[0]["single_truth"]["kind"], "unproven");
    assert_eq!(conflict_rows[1]["single_truth"]["kind"], "live");

    // 3. Disagreement on registry_digest fails closed (rejects the entire merged baseline).
    put(
        &key_b,
        signer_b,
        Sha256::of(b"other-registry"),
        ver_b,
        now - 1_000,
        vec![check_result("leaf-b", true)],
    );
    let (ctx_reg, _, _) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert!(ctx_reg.baseline.is_none());
    assert!(
        ctx_reg
            .baseline_rejected
            .as_deref()
            .is_some_and(|r| r.contains("registry_digest"))
    );
}

fn ca_row(
    key: &SigningKey,
    row_commit: &str,
    stmt_commit: &str,
    verifier: Sha256,
    issued_at_ms: Option<i64>,
    at_ms: i64,
    results: Vec<BaselineCheckResult>,
) -> serde_json::Value {
    let statement = BaselineAttestationStatement {
        commit: CommitId::new(stmt_commit).unwrap(),
        registry_digest: Sha256::of(b"reg"),
        verifier_digest: verifier,
        signer: Text::new(SIGNER).unwrap(),
        issued_at_ms,
        results,
    };
    let bytes = statement.encode().unwrap();
    let sig = key.sign_b64u(&bytes);
    json!({
        "commit": row_commit,
        "statement": String::from_utf8(bytes).unwrap(),
        "signature": sig,
        "at_ms": at_ms,
        "signer": SIGNER,
    })
}

fn ca_res(id: &str, cd: Sha256, input_digest: Option<Sha256>, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.into(),
        check_digest: cd,
        exit: i32::from(!passed),
        passed,
        tests: 1,
        output_digest: Sha256::of(b"out"),
        input_digest,
    }
}

#[test]
fn content_addressed_carry_forward_is_immutable_and_fail_closed() {
    use super::super::runtime_obs::{
        BaselineTtlPolicy, resolve_content_addressed_proofs_from_rows,
    };
    use std::collections::BTreeMap;

    let key = SigningKey::from_seed(&[31; 32]).unwrap();
    let verifier = Sha256::of(b"ver-1");
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, verifier);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let now = 30 * 86_400_000 + 10_000_000;
    let old_ts = 10_000_000; // 30 days ago (far past 7d TTL)
    let cd = baseline_check_digest("test", "cargo test -p a");
    let (d1, d2) = (Sha256::of(b"d1"), Sha256::of(b"d2"));
    let clock = VerifyClock {
        now_ms: now,
        ttl_policy: BaselineTtlPolicy::default(),
        runtime_probe_max_ttl_ms: 60_000,
    };
    let digests = BTreeMap::from([("cap-a".to_string(), d1)]);
    let rows = vec![ca_row(
        &key,
        &commit_a,
        &commit_a,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), true)],
    )];
    let resolved = resolve_content_addressed_proofs_from_rows(&rows, &digests, &trust, clock);
    let proof = resolved.get(&("cap-a".into(), cd)).expect("30d valid");
    assert!(proof.passed && proof.attested_commit == commit_a);

    // Fail-closed: changed input digest, revoked key, removed verifier_digest, legacy None,
    // missing/future issued_at_ms, and spoofed row commit all yield empty map.
    let changed = BTreeMap::from([("cap-a".to_string(), d2)]);
    assert!(resolve_content_addressed_proofs_from_rows(&rows, &changed, &trust, clock).is_empty());
    let mut no_key = TrustPolicy::default();
    no_key.insert_gate_verifier_digest(SIGNER, verifier);
    assert!(resolve_content_addressed_proofs_from_rows(&rows, &digests, &no_key, clock).is_empty());
    let mut no_ver = TrustPolicy::default();
    no_ver.insert_gate_key(SIGNER, key.public_key().0);
    assert!(resolve_content_addressed_proofs_from_rows(&rows, &digests, &no_ver, clock).is_empty());
    for bad_row in [
        ca_row(
            &key,
            &commit_a,
            &commit_a,
            verifier,
            Some(old_ts),
            old_ts,
            vec![ca_res("cap-a", cd, None, true)],
        ),
        ca_row(
            &key,
            &commit_a,
            &commit_a,
            verifier,
            None,
            old_ts,
            vec![ca_res("cap-a", cd, Some(d1), true)],
        ),
        ca_row(
            &key,
            &commit_a,
            &commit_a,
            verifier,
            Some(now + 400_000),
            now,
            vec![ca_res("cap-a", cd, Some(d1), true)],
        ),
        ca_row(
            &key,
            &commit_b,
            &commit_a,
            verifier,
            Some(old_ts),
            old_ts,
            vec![ca_res("cap-a", cd, Some(d1), true)],
        ),
    ] {
        assert!(
            resolve_content_addressed_proofs_from_rows(&[bad_row], &digests, &trust, clock)
                .is_empty()
        );
    }
}

#[test]
fn content_addressed_proof_promotes_live_and_blocks_fallback_on_failure() {
    use super::super::chain_proof::SingleTruthContext;
    use super::super::runtime_obs::{
        BaselineTtlPolicy, resolve_content_addressed_proofs_from_rows,
    };
    use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};
    use std::collections::BTreeMap;

    let key = SigningKey::from_seed(&[32; 32]).unwrap();
    let verifier = Sha256::of(b"ver-1");
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, verifier);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let now = 30 * 86_400_000 + 10_000_000;
    let old_ts = 10_000_000;
    let cd = baseline_check_digest("test", "cargo test -p a");
    let d1 = Sha256::of(b"d1");
    let clock = VerifyClock {
        now_ms: now,
        ttl_policy: BaselineTtlPolicy::default(),
        runtime_probe_max_ttl_ms: 60_000,
    };
    let digests = BTreeMap::from([("cap-a".to_string(), d1)]);
    let pass_rows = vec![ca_row(
        &key,
        &commit_a,
        &commit_a,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), true)],
    )];
    let resolved = resolve_content_addressed_proofs_from_rows(&pass_rows, &digests, &trust, clock);
    let fail_rows = vec![
        pass_rows[0].clone(),
        ca_row(
            &key,
            &commit_b,
            &commit_b,
            verifier,
            Some(old_ts),
            old_ts,
            vec![ca_res("cap-a", cd, Some(d1), false)],
        ),
    ];
    let fail_map = resolve_content_addressed_proofs_from_rows(&fail_rows, &digests, &trust, clock);
    assert!(!fail_map[&("cap-a".into(), cd)].passed);
    let mut cap = test_spec("cap-a", "capability", None, None, &[], true);
    cap.files = vec!["crates/a/lib.rs".into()];
    cap.verification = Some(FeatureVerificationSpec {
        check: FeatureCheck::Test {
            command: "cargo test -p a".into(),
        },
        invariants: Vec::new(),
    });
    let anchor_v = json!({"event": 12, "ok": true, "head": commit_b, "at_ms": now});
    let policy = LivePromotionPolicy::SpawnDeployAnchor {
        anchor: Some(&anchor_v),
    };
    let ctx_ok = SingleTruthContext {
        content_addressed_proofs: resolved,
        content_addressed_target: Some(commit_b.clone()),
        evaluated_at_ms: now,
        ..SingleTruthContext::default()
    };
    let mut out_ok = vec![json!({"id": "cap-a"})];
    let sum_ok = attach_single_truth(std::slice::from_ref(&cap), policy, &ctx_ok, &mut out_ok);
    assert_eq!(sum_ok.live, 1);
    assert!(sum_ok.root_proof_hash.is_some());
    assert_eq!(
        out_ok[0]["release_evidence"]["verification"]["source"],
        "content_addressed_baseline"
    );
    assert_eq!(out_ok[0]["release_evidence"]["baseline"]["signed"], true);
    let ctx_fail = SingleTruthContext {
        content_addressed_proofs: fail_map,
        content_addressed_target: Some(commit_b),
        evaluated_at_ms: now,
        ..SingleTruthContext::default()
    };
    let mut out_fail = vec![json!({"id": "cap-a"})];
    let sum_fail = attach_single_truth(&[cap], policy, &ctx_fail, &mut out_fail);
    assert_eq!(sum_fail.live, 0);
    assert_eq!(out_fail[0]["single_truth"]["cause"], "verification_failed");
}
