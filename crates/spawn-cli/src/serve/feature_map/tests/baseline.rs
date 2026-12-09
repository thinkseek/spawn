//! Signed `spawn-feature-baseline-v1` attestations in the single-truth map:
//! a trusted baseline at the deploy anchor lifts every passing node to
//! `Live` with a mission root proof hash; a bad signature, an untrusted
//! verifier digest, a changed check, a failed check or another commit
//! never does.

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
    SingleTruthSummary, attach_single_truth, merge_single_truth_into_graph,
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
    let anchor = json!({"event": 7, "ok": true, "head": head});
    let ctx = verify_mission_tasks_crypto(
        &fix.store,
        &mission,
        None,
        Some(&anchor),
        None,
        Some(&fix.trust),
        None,
    );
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
