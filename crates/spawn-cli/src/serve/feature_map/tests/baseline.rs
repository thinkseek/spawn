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
    SingleTruthSummary, VerifiedTaskProof, attach_single_truth, merge_single_truth_into_graph,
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
    let result = |id: &str| BaselineCheckResult {
        id: id.to_string(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: 0,
        passed: true,
        tests: 5,
        output_digest: Sha256::of(id.as_bytes()),
    };
    BaselineAttestationStatement {
        commit: CommitId::new(commit).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-verifier"),
        signer: Text::new(SIGNER).unwrap(),
        results: vec![result("leaf-a"), result("leaf-b")],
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
    let anchor = json!({"event": 7, "ok": true, "head": head});
    let mut ctx = verify_mission_tasks_crypto(
        &fix.store,
        mission,
        (!peers.is_empty()).then(|| (Vec::new(), &[][..], peers)),
        Some(&anchor),
        None,
        Some(&fix.trust),
        None,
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
    let truths = rows
        .into_iter()
        .map(|row| row["single_truth"].clone())
        .collect();
    (truths, summary, ctx.baseline.is_some())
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
