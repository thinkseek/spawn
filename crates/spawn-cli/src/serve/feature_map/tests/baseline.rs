#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use spawn_core::coord::{
    AttestationKind, AttestationStatement, BaseRef, BaselineAttestationStatement,
    BaselineCheckResult, Canonical, LeasePath, MerkleFileChange, RepoPath, ResultMerge, Sha256,
    Text, TrustPolicy, attestation_statement_bytes, baseline_check_digest, merkle_changes_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::super::chain_proof::{
    LivePromotionPolicy, VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
};
use super::chain_proof_e2e::{
    connect_test_schema, feature_row, mk_contract, put_src_tree, record_warm_snap, seal_handoff,
    test_spec,
};
use super::read_map;
use crate::serve::tests::{UdsScratch, short_uds_sock_dir};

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
        .feature_attestation_upsert_for_signer(
            mission_id,
            head,
            "",
            &String::from_utf8(bytes).unwrap(),
            &sig,
        )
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
        attestation_cache: None,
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
        .feature_attestation_upsert_for_signer(mission_id, head, "", "{}", "bad-sig")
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
        attestation_cache: None,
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

fn resolve_ca(
    rows: &[serde_json::Value],
    digests: &std::collections::BTreeMap<String, Sha256>,
    trust: &TrustPolicy,
    clock: VerifyClock,
) -> std::collections::BTreeMap<(String, Sha256), super::super::runtime_obs::ContentAddressedProof>
{
    super::super::runtime_obs::resolve_ca_proofs(
        rows,
        digests,
        trust,
        None,
        clock
            .now_ms
            .saturating_add(clock.ttl_policy.max_future_skew),
    )
}

fn ca_setup(seed: u8) -> (SigningKey, Sha256, TrustPolicy, Sha256, Sha256, VerifyClock) {
    use super::super::runtime_obs::BaselineTtlPolicy;
    let key = SigningKey::from_seed(&[seed; 32]).unwrap();
    let verifier = Sha256::of(b"ver-1");
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, verifier);
    let cd = baseline_check_digest("test", "cargo test -p a");
    let d1 = Sha256::of(b"d1");
    let clock = VerifyClock {
        now_ms: 30 * 86_400_000 + 10_000_000,
        ttl_policy: BaselineTtlPolicy::default(),
        runtime_probe_max_ttl_ms: 60_000,
    };
    (key, verifier, trust, cd, d1, clock)
}

fn ca_cap(id: &str) -> super::super::model::Spec {
    use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};
    let mut s = test_spec(id, "capability", None, None, &[], true);
    s.files = vec!["crates/a/lib.rs".into()];
    s.verification = Some(FeatureVerificationSpec {
        check: FeatureCheck::Test {
            command: "cargo test -p a".into(),
        },
        invariants: Vec::new(),
    });
    s
}

#[test]
fn content_addressed_carry_forward_is_immutable_and_fail_closed() {
    use std::collections::BTreeMap;

    let (key, verifier, trust, cd, d1, clock) = ca_setup(31);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let (now, old_ts, d2) = (clock.now_ms, 10_000_000, Sha256::of(b"d2"));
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
    let resolved = resolve_ca(&rows, &digests, &trust, clock);
    let proof = resolved.get(&("cap-a".into(), cd)).expect("30d valid");
    assert!(proof.result.passed && proof.attested_commit == commit_a);

    let changed = BTreeMap::from([("cap-a".to_string(), d2)]);
    assert!(resolve_ca(&rows, &changed, &trust, clock).is_empty());
    let mut no_key = TrustPolicy::default();
    no_key.insert_gate_verifier_digest(SIGNER, verifier);
    assert!(resolve_ca(&rows, &digests, &no_key, clock).is_empty());
    let mut no_ver = TrustPolicy::default();
    no_ver.insert_gate_key(SIGNER, key.public_key().0);
    assert!(resolve_ca(&rows, &digests, &no_ver, clock).is_empty());
    for (rc, issued, at_ms, inp) in [
        (&commit_a, Some(old_ts), old_ts, None),
        (&commit_a, None, old_ts, Some(d1)),
        (&commit_a, Some(now + 400_000), now, Some(d1)),
        (&commit_b, Some(old_ts), old_ts, Some(d1)),
    ] {
        let bad = ca_row(
            &key,
            rc,
            &commit_a,
            verifier,
            issued,
            at_ms,
            vec![ca_res("cap-a", cd, inp, true)],
        );
        assert!(resolve_ca(&[bad], &digests, &trust, clock).is_empty());
    }
}

#[test]
fn content_addressed_dominance_matrix_prefers_failure_unless_strictly_newer() {
    use std::collections::BTreeMap;

    let (key, verifier, trust, cd, d1, clock) = ca_setup(33);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let digests = BTreeMap::from([("cap-a".to_string(), d1)]);
    let mk = |c: &str, issued: i64, at_ms: i64, ok: bool| {
        ca_row(
            &key,
            c,
            c,
            verifier,
            Some(issued),
            at_ms,
            vec![ca_res("cap-a", cd, Some(d1), ok)],
        )
    };
    for (r1, r2, expect_pass) in [
        (
            mk(&commit_a, 100, 101, false),
            mk(&commit_b, 100, 102, true),
            false,
        ),
        (
            mk(&commit_a, 150, 150, true),
            mk(&commit_b, 100, 200, false),
            false,
        ),
        (
            mk(&commit_a, 100, 999, true),
            mk(&commit_b, 200, 200, false),
            false,
        ),
        (
            mk(&commit_a, 100, 100, false),
            mk(&commit_b, 200, 200, true),
            true,
        ),
    ] {
        let map = resolve_ca(&[r1, r2], &digests, &trust, clock);
        assert_eq!(map[&("cap-a".into(), cd)].result.passed, expect_pass);
    }
}

#[test]
fn content_addressed_proof_promotes_live_and_blocks_fallback_on_failure() {
    use super::super::chain_proof::SingleTruthContext;
    use std::collections::BTreeMap;

    let (key, verifier, trust, cd, d1, clock) = ca_setup(32);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let (now, old_ts) = (clock.now_ms, 10_000_000);
    let digests = BTreeMap::from([("cap-a".to_string(), d1)]);
    let pass_row = ca_row(
        &key,
        &commit_a,
        &commit_a,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), true)],
    );
    let fail_row = ca_row(
        &key,
        &commit_b,
        &commit_b,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), false)],
    );
    let resolved = resolve_ca(std::slice::from_ref(&pass_row), &digests, &trust, clock);
    let fail_map = resolve_ca(&[pass_row, fail_row], &digests, &trust, clock);
    assert!(!fail_map[&("cap-a".into(), cd)].result.passed);
    let cap = ca_cap("cap-a");
    let anchor_v = json!({"event": 12, "ok": true, "head": commit_b, "at_ms": now});
    let policy = LivePromotionPolicy::SpawnDeployAnchor {
        anchor: Some(&anchor_v),
    };
    let mut out_ok = vec![json!({"id": "cap-a"})];
    let sum_ok = attach_single_truth(
        std::slice::from_ref(&cap),
        policy,
        &SingleTruthContext {
            content_addressed_proofs: resolved,
            content_addressed_target: Some(commit_b.clone()),
            evaluated_at_ms: now,
            ..SingleTruthContext::default()
        },
        &mut out_ok,
    );
    assert_eq!(sum_ok.live, 1);
    assert!(sum_ok.root_proof_hash.is_some());
    assert_eq!(
        out_ok[0]["release_evidence"]["verification"]["source"],
        "content_addressed_baseline"
    );
    assert_eq!(out_ok[0]["release_evidence"]["baseline"]["signed"], true);
    let mut out_fail = vec![json!({"id": "cap-a"})];
    let sum_fail = attach_single_truth(
        &[cap],
        policy,
        &SingleTruthContext {
            content_addressed_proofs: fail_map,
            content_addressed_target: Some(commit_b),
            evaluated_at_ms: now,
            ..SingleTruthContext::default()
        },
        &mut out_fail,
    );
    assert_eq!(sum_fail.live, 0);
    assert_eq!(out_fail[0]["single_truth"]["cause"], "verification_failed");
}

#[test]
fn content_addressed_fallback_not_direct_blocks_old_baseline() {
    use super::super::chain_proof::{SingleTruthContext, VerifiedBaseline};
    use super::super::runtime_obs::BaselineTtlState;
    use std::collections::BTreeMap;

    let (key, verifier, trust, cd, d1, clock) = ca_setup(34);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let (now, old_ts) = (clock.now_ms, 10_000_000);
    let digests = BTreeMap::from([("cap-a".to_string(), d1)]);
    let pass_row = ca_row(
        &key,
        &commit_a,
        &commit_a,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), true)],
    );
    let fail_row = ca_row(
        &key,
        &commit_b,
        &commit_b,
        verifier,
        Some(old_ts),
        old_ts,
        vec![ca_res("cap-a", cd, Some(d1), false)],
    );
    let resolved = resolve_ca(std::slice::from_ref(&pass_row), &digests, &trust, clock);
    let fail_map = resolve_ca(&[pass_row, fail_row], &digests, &trust, clock);
    let cap_a = ca_cap("cap-a");
    let anchor_v = json!({"event": 12, "ok": true, "head": commit_b, "at_ms": now});
    let policy = LivePromotionPolicy::SpawnDeployAnchor {
        anchor: Some(&anchor_v),
    };
    let fallback_bl = VerifiedBaseline {
        statement: BaselineAttestationStatement {
            commit: CommitId::new(&commit_a).unwrap(),
            registry_digest: Sha256::of(b"reg"),
            verifier_digest: verifier,
            signer: Text::new(SIGNER).unwrap(),
            issued_at_ms: Some(now - 1_000),
            results: vec![ca_res("cap-a", cd, None, true)],
        },
        digest: Sha256::of(b"fb"),
        at_ms: Some(now - 1_000),
        ttl_state: BaselineTtlState::Fresh,
        expires_at_ms: now + 60_000,
    };
    let eval_fb = |proofs, err| {
        let mut out = vec![json!({"id": "cap-a"})];
        let sum = attach_single_truth(
            std::slice::from_ref(&cap_a),
            policy,
            &SingleTruthContext {
                mission_baseline: Some(commit_a.clone()),
                baseline: Some(fallback_bl.clone()),
                content_addressed_proofs: proofs,
                content_addressed_target: Some(commit_b.clone()),
                content_addressed_error: err,
                evaluated_at_ms: now,
                ..SingleTruthContext::default()
            },
            &mut out,
        );
        (sum, out)
    };
    let (fb_ok_sum, fb_ok_out) = eval_fb(resolved, None);
    assert_eq!(fb_ok_sum.live, 1);
    assert_eq!(
        fb_ok_out[0]["release_evidence"]["verification"]["source"],
        "content_addressed_baseline"
    );
    let (fb_fail_sum, fb_fail_out) = eval_fb(fail_map, None);
    assert_eq!((fb_fail_sum.live, fb_fail_sum.verified), (0, 0));
    assert_eq!(
        fb_fail_out[0]["single_truth"]["cause"],
        "verification_failed"
    );
    let (_, fb_err_out) = eval_fb(BTreeMap::new(), Some("db down".into()));
    assert_eq!(
        fb_err_out[0]["single_truth"]["cause"],
        "verification_unavailable"
    );
}

#[test]
fn content_addressed_mixed_stale_evidence() {
    use super::super::chain_proof::SingleTruthContext;
    use super::super::runtime_obs::{BaselineTtlState, StaleBaseline};
    use std::collections::BTreeMap;

    let (key, verifier, trust, cd, d1, clock) = ca_setup(35);
    let (commit_a, commit_b) = ("a".repeat(40), "b".repeat(40));
    let (now, old_ts) = (clock.now_ms, 10_000_000);
    let digests = BTreeMap::from([("cap-a".to_string(), d1), ("cap-b".to_string(), d1)]);
    let row = ca_row(
        &key,
        &commit_a,
        &commit_a,
        verifier,
        Some(old_ts),
        old_ts,
        vec![
            ca_res("cap-a", cd, Some(d1), true),
            ca_res("cap-b", cd, Some(d1), false),
        ],
    );
    let resolved = resolve_ca(&[row], &digests, &trust, clock);
    let anchor_v = json!({"event": 12, "ok": true, "head": commit_b, "at_ms": now});
    let policy = LivePromotionPolicy::SpawnDeployAnchor {
        anchor: Some(&anchor_v),
    };
    let mut mixed_out = vec![json!({"id": "cap-a"}), json!({"id": "cap-b"})];
    attach_single_truth(
        &[ca_cap("cap-a"), ca_cap("cap-b")],
        policy,
        &SingleTruthContext {
            content_addressed_proofs: resolved,
            content_addressed_target: Some(commit_b),
            baseline_stale: Some(StaleBaseline {
                commit: commit_a,
                issued_at_ms: Some(old_ts),
                expires_at_ms: Some(old_ts + 1_000),
                at_ms: Some(old_ts),
                ttl_state: BaselineTtlState::Expired,
                reason: "legacy baseline expired".into(),
            }),
            evaluated_at_ms: now,
            ..SingleTruthContext::default()
        },
        &mut mixed_out,
    );
    assert_eq!(mixed_out[0]["release_evidence"]["baseline"]["signed"], true);
    assert_eq!(
        mixed_out[1]["release_evidence"]["baseline"]["stale_reason"],
        "legacy baseline expired"
    );
}

#[test]
fn attestation_cache_deduplicates_mission_lookups() {
    use super::super::chain_proof::AttestationCache;

    let schema = TestSchema::new("fm_attest_cache");
    let store = schema.store();
    let m1 = store
        .mission_add("Cache M1", &json!(["/tmp/spawn-cache-repo"]), "human")
        .unwrap();
    let m2 = store
        .mission_add("Cache M2", &json!(["/tmp/spawn-cache-repo"]), "human")
        .unwrap();
    let key = SigningKey::from_seed(&[77; 32]).unwrap();
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, Sha256::of(b"gate-verifier"));

    let now = crate::serve::now_ms();
    let head = "2222222222222222222222222222222222222222";
    let stmt = BaselineAttestationStatement {
        commit: CommitId::new(head).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-verifier"),
        signer: Text::new(SIGNER).unwrap(),
        issued_at_ms: Some(now),
        results: vec![check_result("leaf-a", true)],
    };
    store_signed(&store, m1, &key, &stmt);

    let cache = AttestationCache::default();
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(&trust),
        trust_digest: None,
        config_error: None,
        clock: VerifyClock::from_env(now),
        prefetched_probes: None,
        prefetched_source_reds: None,
        current_input_digests: None,
        attestation_cache: Some(&cache),
    };
    let anchor = json!({"event": 1, "ok": true, "head": head, "at_ms": now});
    let mv1 = json!({"id": m1, "baseline": null, "tasks": []});
    let mv2 = json!({"id": m2, "baseline": null, "tasks": []});

    let ctx1 = verify_mission_tasks_crypto(
        &store,
        &mv1,
        Some((vec![], &[], vec![m1, m2])),
        Some(&anchor),
        &env,
    );
    assert!(ctx1.baseline.is_some());

    // Tamper with DB row after warming the per-request cache: sibling mission reuses cached rows
    // instead of re-querying `feature_attestations_list(m1, head)`.
    store
        .feature_attestation_upsert_for_signer(m1, head, SIGNER, "{}", "bad-sig")
        .unwrap();
    let ctx2 = verify_mission_tasks_crypto(
        &store,
        &mv2,
        Some((vec![], &[], vec![m1, m2])),
        Some(&anchor),
        &env,
    );
    assert!(
        ctx2.baseline.is_some(),
        "sibling mission must reuse cached attestation rows without N+1 re-query"
    );

    // Unattested commit short-circuits cleanly via cached attested commit set.
    let unattested_anchor = json!({"event": 2, "ok": true, "head": "3".repeat(40), "at_ms": now});
    let ctx3 = verify_mission_tasks_crypto(
        &store,
        &mv1,
        Some((vec![], &[], vec![m1, m2])),
        Some(&unattested_anchor),
        &env,
    );
    assert!(ctx3.baseline.is_none() && ctx3.baseline_rejected.is_none());
}

struct W5cReanchorFixture {
    _dir: UdsScratch,
    _schema: TestSchema,
    store: PostgresStore,
    dir: PathBuf,
    repo: PathBuf,
    mission_id: i64,
    anchor_sha: String,
    head_sha: String,
    key_path: PathBuf,
    anchors_path: PathBuf,
}

fn w5c_git(repo: &Path, args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_w5c_repo_and_mission(store: &PostgresStore, dir: &Path) -> (PathBuf, i64, String, String) {
    let repo = dir.join("spawn-repo");
    fs::create_dir_all(repo.join("docs/feature-map")).unwrap();
    fs::create_dir_all(repo.join("rsi/scenarios")).unwrap();
    fs::create_dir_all(repo.join("scripts/rsi")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    let reg = json!({
        "schema_version": spawn_core::feature_coverage::SCHEMA_VERSION,
        "initiative_id": "spawn-w5c",
        "boundary": {
            "project_name": "spawn-w5c", "description": "w5c",
            "included_categories": ["tracked-source"], "exclusions": []
        },
        "features": [
            {
                "id": "dom-root", "title": "Root Domain", "kind": "domain", "parent": null,
                "summary": "Root", "files": [],
                "relations": [{"kind": "contains", "target": "cap-a"}, {"kind": "contains", "target": "cap-b"}],
                "provenance": {}
            },
            {
                "id": "cap-a", "title": "Cap A", "kind": "capability", "parent": "dom-root",
                "summary": "Cap A", "files": ["src/a.rs"], "relations": [], "provenance": {},
                "verification": {"check": {"kind": "test", "command": "echo '# pass 1'"}}
            },
            {
                "id": "cap-b", "title": "Cap B", "kind": "capability", "parent": "dom-root",
                "summary": "Cap B", "files": ["src/b.rs"], "relations": [], "provenance": {},
                "verification": {"check": {"kind": "test", "command": "echo '# pass 2'"}}
            }
        ]
    });
    let reg_path = repo.join("docs/feature-map/registry.json");
    fs::write(&reg_path, serde_json::to_vec_pretty(&reg).unwrap()).unwrap();
    fs::write(repo.join("scripts/rsi/gate.sh"), "#!/bin/sh\n").unwrap();
    fs::write(repo.join("rsi/scenarios/check-noop.sh"), "echo ok\n").unwrap();
    fs::write(repo.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(repo.join("src/b.rs"), "pub fn b() {}\n").unwrap();
    w5c_git(&repo, &["init", "-q"]);
    w5c_git(&repo, &["add", "-A"]);
    w5c_git(&repo, &["commit", "-qm", "anchor commit after task 29"]);
    let anchor_sha = w5c_git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("src/b.rs"), "pub fn b() -> u32 { 2 }\n").unwrap();
    w5c_git(&repo, &["commit", "-qam", "task 30 on top of anchor"]);
    let head_sha = w5c_git(&repo, &["rev-parse", "HEAD"]);

    let source = repo.to_str().unwrap();
    let mission_id = store
        .mission_add(
            "Mission 1",
            &json!([source, "https://github.com/thinkseek/spawn.git"]),
            "human",
        )
        .unwrap();
    let backlog = dir.join("backlog");
    fs::create_dir_all(&backlog).unwrap();
    store
        .mission_configure(
            mission_id,
            Some("/bin/true"),
            "gate",
            None,
            Some(&json!({
                "backlog": backlog.display().to_string(),
                "resident": "rsi",
                "features": reg_path.display().to_string(),
            })),
            &[],
        )
        .unwrap();
    (repo, mission_id, anchor_sha, head_sha)
}

fn seed_w5c_legacy_tasks(store: &PostgresStore, mission_id: i64, source: &str, anchor_sha: &str) {
    for idx in 1..=28 {
        let tid = store
            .task_assign(
                mission_id,
                "ephemeral",
                "w-old",
                &format!("old {idx}"),
                "default",
            )
            .unwrap();
        if idx == 28 {
            let c28 = mk_contract(
                tid,
                mission_id,
                source,
                (&"1".repeat(40), Sha256::of(b"old-s")),
                "legacy contracted",
                LeasePath::File(RepoPath::new("src/a.rs").unwrap()),
                Sha256::of(b"old-b"),
            );
            store.task_contract(&c28).unwrap();
            let hd28 = seal_handoff(
                store,
                tid,
                c28.digest().unwrap(),
                &"2".repeat(40),
                "done",
                "src/a.rs",
            );
            store
                .integrator_record(&json!({
                    "type": "task.gated", "id": tid, "revision": 0, "verdict": "accepted",
                    "base": "1".repeat(40), "candidate": "2".repeat(40),
                    "handoff_commit": "2".repeat(40), "handoff_digest": hd28.to_string(),
                    "verifier": "orb-gate", "verifier_digest": Sha256::of(b"old-gate").to_string(),
                    "log": "ok", "attestation_signature": crate::coord_cli::test_ed25519_sign_b64u(&[19; 32], b"old-gate"),
                }))
                .unwrap();
            store
                .integrator_record(&json!({"type": "task.landed", "id": tid, "from": "1".repeat(40), "to": "2".repeat(40)}))
                .unwrap();
        } else {
            store.task_cancel(tid).unwrap();
        }
    }
    let t29 = store
        .task_assign(
            mission_id,
            "ephemeral",
            "w-legacy",
            "legacy task 29",
            "default",
        )
        .unwrap();
    assert_eq!(t29, 29);
    store.task_delivered(t29, 1).unwrap();
    store.task_reported(t29, "done").unwrap();
    store
        .integrator_record(&json!({"type": "task.gated", "id": t29, "revision": 0, "verdict": "accepted", "base": "2".repeat(40), "candidate": anchor_sha}))
        .unwrap();
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": t29, "from": "2".repeat(40), "to": anchor_sha}),
        )
        .unwrap();
}

fn write_w5c_gate_material(
    dir: &Path,
    repo: &Path,
    gate_seed: &[u8; 32],
) -> (PathBuf, PathBuf, Sha256, spawn_node_proto::PublicKey) {
    let gate_key = spawn_node_proto::SigningKey::from_seed(gate_seed).unwrap();
    let gate_pub = gate_key.public_key();
    let key_path = dir.join("gate.seed");
    fs::write(&key_path, spawn_node_proto::PublicKey(*gate_seed).to_b64u()).unwrap();
    let scenarios_sha = spawn_cas::scenarios_sha256(&repo.join("rsi/scenarios")).unwrap();
    let gate_sha =
        crate::feature_landings::sha256_file_hex(&repo.join("scripts/rsi/gate.sh")).unwrap();
    let verifier_digest = crate::integrate::resolve_gate_verifier_digest(
        &json!({ "scenarios_sha256": scenarios_sha }),
        &json!({ "gate_script_sha256": gate_sha }),
    )
    .unwrap();
    let anchors_path = dir.join("trust-anchors.json");
    fs::write(
        &anchors_path,
        serde_json::to_vec(&json!({
            "gate_keys": { "orb-gate": gate_pub.to_b64u() },
            "gate_verifier_digests": { "orb-gate": [verifier_digest.to_string()] }
        }))
        .unwrap(),
    )
    .unwrap();
    (key_path, anchors_path, verifier_digest, gate_pub)
}

fn record_w5c_task30_snaps(
    store: &PostgresStore,
    cas_dir: &Path,
    source: &str,
    anchor_sha: &str,
    head_sha: &str,
) -> (Sha256, Sha256) {
    let cas = spawn_host::CasMerkleStore::open(cas_dir).unwrap();
    let s0 = record_warm_snap(
        store,
        source,
        "w5c-s0",
        anchor_sha,
        &put_src_tree(&cas, &[(b"b.rs", b"pub fn b() {}\n")]),
        &[],
    );
    let s0_d = spawn_cas::Digest::parse(&Sha256::of(b"w5c-s0").to_string()).unwrap();
    let s1 = record_warm_snap(
        store,
        source,
        "w5c-s1",
        head_sha,
        &put_src_tree(&cas, &[(b"b.rs", b"pub fn b() -> u32 { 2 }\n")]),
        &[&s0_d],
    );
    (s0, s1)
}

fn seed_w5c_contracted_task_30(
    store: &PostgresStore,
    dir: &Path,
    repo: &Path,
    mission_id: i64,
    anchor_sha: &str,
    head_sha: &str,
) -> (PathBuf, PathBuf) {
    let source = repo.to_str().unwrap();
    let cas_dir = dir.join("cas");
    let (s0, s1) = record_w5c_task30_snaps(store, &cas_dir, source, anchor_sha, head_sha);

    let gate_seed = [41u8; 32];
    let (key_path, anchors_path, verifier_digest, gate_pub) =
        write_w5c_gate_material(dir, repo, &gate_seed);

    let task_id = store
        .task_assign(
            mission_id,
            "ephemeral",
            "w-30",
            "contracted task 30",
            "default",
        )
        .unwrap();
    assert_eq!(task_id, 30);
    let c30 = mk_contract(
        task_id,
        mission_id,
        source,
        (anchor_sha, s0),
        "Deliver cap-b",
        LeasePath::File(RepoPath::new("src/b.rs").unwrap()),
        Sha256::of(b"bundle-30"),
    );
    let d30 = c30.digest().unwrap();
    store.task_contract(&c30).unwrap();
    let hd30 = seal_handoff(store, task_id, d30, head_sha, "done", "src/b.rs");
    let ctx30 = store.task_signing_context(task_id).unwrap().unwrap();
    let mut gated30 = json!({
        "type": "task.gated", "id": task_id, "verdict": "accepted", "revision": ctx30.revisions,
        "handoff_digest": hd30.to_string(), "handoff_commit": head_sha,
        "base": anchor_sha, "candidate": head_sha,
        "verifier": "orb-gate", "verifier_digest": verifier_digest.to_string(), "log": "ok",
    });
    let ev30 = spawn_postgres::evidence_record_digest("task.gated", &gated30).unwrap();
    let merkle30 = vec![MerkleFileChange::Modified {
        path: RepoPath::new("src/b.rs").unwrap(),
        base_blob: Sha256::of(b"pub fn b() {}\n"),
        result_blob: Sha256::of(b"pub fn b() -> u32 { 2 }\n"),
    }];
    let stmt30 = AttestationStatement {
        contract: d30,
        handoff: hd30,
        producer: Text::new(&ctx30.producer).unwrap(),
        producer_model: ctx30
            .producer_model
            .as_deref()
            .map(|r| Text::new(r).unwrap()),
        result: BaseRef {
            commit: CommitId::new(head_sha).unwrap(),
            snapshot: s1,
        },
        result_merge: ResultMerge::Direct {},
        acceptance: ctx30.held.contract.acceptance,
        merkle_changes_digest: merkle_changes_digest(&merkle30),
        signer: Text::new("orb-gate").unwrap(),
        kind: AttestationKind::Gate {
            verifier_digest,
            evidence_digest: ev30,
        },
    };
    gated30["attestation_signature"] = json!(crate::coord_cli::test_ed25519_sign_b64u(
        &gate_seed,
        &attestation_statement_bytes(&stmt30).unwrap(),
    ));
    store.integrator_record(&gated30).unwrap();
    store
        .integrator_record(
            &json!({"type": "task.landed", "id": task_id, "from": anchor_sha, "to": head_sha}),
        )
        .unwrap();

    let mut trust = TrustPolicy::default();
    trust.insert_gate_key("orb-gate", gate_pub.0);
    trust.insert_gate_verifier_digest("orb-gate", verifier_digest);
    let (bundle30, receipt30) = crate::coord_cli::verify_task_chain_classified(
        store,
        Some(&cas_dir),
        task_id,
        Some(head_sha),
        &trust,
    )
    .unwrap();
    crate::coord_cli::persist_verified_chain_bundle(store, task_id, &bundle30, &receipt30).unwrap();
    store
        .deploy_record(&json!({"type": "deploy.finished", "ok": true, "head": head_sha, "by": "landing", "reason": ""}))
        .unwrap();
    (key_path, anchors_path)
}

fn setup_w5c_reanchor_fixture() -> W5cReanchorFixture {
    let (schema, _, store) = connect_test_schema("fm_w5c_reanchor_e2e");
    let scratch = short_uds_sock_dir("w5c-reanchor");
    let dir = scratch.to_path_buf();
    let (repo, mission_id, anchor_sha, head_sha) = init_w5c_repo_and_mission(&store, &dir);
    seed_w5c_legacy_tasks(&store, mission_id, repo.to_str().unwrap(), &anchor_sha);
    let (key_path, anchors_path) =
        seed_w5c_contracted_task_30(&store, &dir, &repo, mission_id, &anchor_sha, &head_sha);
    W5cReanchorFixture {
        _dir: scratch,
        _schema: schema,
        store,
        dir,
        repo,
        mission_id,
        anchor_sha,
        head_sha,
        key_path,
        anchors_path,
    }
}

fn assert_trust_anchor_error_causes(fix: &W5cReanchorFixture) {
    let read_with = |raw: Option<&str>| {
        crate::coord_cli::with_test_trust_anchors_env(raw, || {
            read_map(&fix.store, Some(fix.mission_id), 10).unwrap()
        })
    };
    let unset_map = read_with(None);
    assert_eq!(
        feature_row(&unset_map, "cap-a")["single_truth"]["cause"],
        "verification_unavailable"
    );
    assert!(
        feature_row(&unset_map, "cap-a")["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("not set"))
    );

    let empty_map = read_with(Some("  "));
    assert!(
        feature_row(&empty_map, "cap-a")["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("empty path"))
    );

    let missing_path = fix.dir.join("missing-anchors.json");
    let missing_map = read_with(Some(missing_path.to_str().unwrap()));
    assert!(
        feature_row(&missing_map, "cap-a")["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("does not exist"))
    );
    assert!(
        feature_row(&missing_map, "cap-a")["single_truth"]["next_step"]
            .as_str()
            .is_some_and(|s| s.contains("exists on this host"))
    );

    let bad_path = fix.dir.join("bad-anchors.json");
    fs::write(&bad_path, b"{bad").unwrap();
    let bad_map = read_with(Some(bad_path.to_str().unwrap()));
    assert!(
        feature_row(&bad_map, "cap-a")["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("malformed JSON"))
    );
}

#[test]
fn read_map_trust_anchors_errors_and_signed_baseline_reanchors_past_legacy_task_29() {
    let fix = setup_w5c_reanchor_fixture();
    assert_trust_anchor_error_causes(&fix);

    let anchors = fix.anchors_path.to_str().unwrap();
    let before_map = crate::coord_cli::with_test_trust_anchors_env(Some(anchors), || {
        read_map(&fix.store, Some(fix.mission_id), 10).unwrap()
    });
    let cap_a_before = &feature_row(&before_map, "cap-a")["single_truth"];
    assert!(
        !cap_a_before["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("SPAWN_TRUST_ANCHORS_FILE"),
        "{cap_a_before}"
    );
    assert!(
        !cap_a_before["next_step"]
            .as_str()
            .unwrap_or_default()
            .contains("SPAWN_TRUST_ANCHORS_FILE"),
        "{cap_a_before}"
    );
    let reanchor_before = &before_map["missions"][0]["release_evidence"]["reanchor"];
    assert_eq!(reanchor_before["blocking_task_id"], json!(29));
    assert_eq!(reanchor_before["baseline_signed"], json!(false));
    assert_eq!(
        reanchor_before["remediation_hint"],
        json!(format!("spawn features verify --commit {}", fix.head_sha))
    );

    let verify_args = [
        "--commit",
        &fix.anchor_sha,
        "--repo",
        fix.repo.to_str().unwrap(),
        "--mission",
        &fix.mission_id.to_string(),
        "--signer",
        "orb-gate",
        "--key",
        fix.key_path.to_str().unwrap(),
    ]
    .map(str::to_string);
    assert_eq!(
        crate::feature_verify::cmd_verify_with_store(&verify_args, Some(&fix.store)).unwrap(),
        0
    );

    let after_map = crate::coord_cli::with_test_trust_anchors_env(Some(anchors), || {
        read_map(&fix.store, Some(fix.mission_id), 10).unwrap()
    });
    let m0_row = &after_map["missions"][0];
    assert_eq!(
        m0_row["graph"]["single_truth_counts"]["live"],
        json!(3),
        "{m0_row}"
    );
    assert_eq!(
        m0_row["graph"]["single_truth_counts"]["unproven"],
        json!(0),
        "{m0_row}"
    );
    assert!(m0_row["graph"]["single_truth_root_proof_hash"].is_string());
    assert_eq!(
        m0_row["release_evidence"]["reanchor"],
        json!({"blocking_task_id": null, "baseline_signed": true, "remediation_hint": null})
    );
    for id in ["dom-root", "cap-a", "cap-b"] {
        assert_eq!(
            feature_row(&after_map, id)["single_truth"]["kind"],
            "live",
            "{id}"
        );
    }
}

#[test]
fn signed_baseline_on_head_following_remediation_hint_lifts_past_legacy_task_29_and_post_gap_task()
{
    let fix = setup_w5c_reanchor_fixture();
    let anchors = fix.anchors_path.to_str().unwrap();

    // Follow remediation_hint literally: sign the currently deployed head_sha
    // even though task #30 landed on top of legacy task #29.
    let verify_args = [
        "--commit",
        &fix.head_sha,
        "--repo",
        fix.repo.to_str().unwrap(),
        "--mission",
        &fix.mission_id.to_string(),
        "--signer",
        "orb-gate",
        "--key",
        fix.key_path.to_str().unwrap(),
    ]
    .map(str::to_string);
    assert_eq!(
        crate::feature_verify::cmd_verify_with_store(&verify_args, Some(&fix.store)).unwrap(),
        0
    );

    let after_map = crate::coord_cli::with_test_trust_anchors_env(Some(anchors), || {
        read_map(&fix.store, Some(fix.mission_id), 10).unwrap()
    });
    let m0_row = &after_map["missions"][0];
    assert_eq!(
        m0_row["graph"]["single_truth_counts"]["live"],
        json!(3),
        "{m0_row}"
    );
    assert_eq!(
        m0_row["graph"]["single_truth_counts"]["unverified_live_drift"],
        json!(0),
        "{m0_row}"
    );
    assert_eq!(
        m0_row["graph"]["single_truth_counts"]["unproven"],
        json!(0),
        "{m0_row}"
    );
    assert!(m0_row["graph"]["single_truth_root_proof_hash"].is_string());
    assert_eq!(
        m0_row["release_evidence"]["reanchor"],
        json!({"blocking_task_id": null, "baseline_signed": true, "remediation_hint": null})
    );
    for id in ["dom-root", "cap-a", "cap-b"] {
        assert_eq!(
            feature_row(&after_map, id)["single_truth"]["kind"],
            "live",
            "{id}"
        );
    }
}
