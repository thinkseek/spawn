//! `spawn-feature-baseline-v1` statements: round trip, domain separation
//! from `spawn-context-v1`, strict ordering and trusted verification.

use super::super::baseline::BASELINE_MAGIC;
use super::chain::{b64u_encode_64, keyed_tag, sign_statement, test_pubkey, test_verify_sig};
use super::samples::{sha, text};
use crate::coord::{
    AttestationKind, AttestationStatement, BaseRef, BaselineAttestationStatement,
    BaselineCheckResult, Canonical, CoordError, MAGIC, NonEmpty, ResultMerge, TrustPolicy,
    baseline_check_digest,
};
use crate::feature_coverage::FeatureCheck;
use crate::id::CommitId;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn result(id: &str, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.to_string(),
        check_digest: baseline_check_digest("test", "cargo test -p spawn-core"),
        exit: i32::from(!passed),
        passed,
        tests: 3,
        output_digest: sha(id),
    }
}

fn statement() -> BaselineAttestationStatement {
    BaselineAttestationStatement {
        commit: CommitId::new(COMMIT).unwrap(),
        registry_digest: sha("registry"),
        verifier_digest: sha("verifier"),
        signer: text("gate-n252"),
        issued_at_ms: Some(1_700_000_000_000),
        results: vec![result("cap-a", true), result("cap-b", false)],
    }
}

fn sign(statement: &BaselineAttestationStatement, label: &str) -> String {
    let bytes = statement.encode().unwrap();
    b64u_encode_64(&keyed_tag(&test_pubkey(label), &bytes))
}

fn trust() -> TrustPolicy {
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key("gate-n252", test_pubkey("gate-n252"));
    trust.insert_gate_verifier_digest("gate-n252", sha("verifier"));
    trust
}

#[test]
fn a_statement_round_trips_and_verifies_under_its_signer() {
    let statement = statement();
    let bytes = statement.encode().unwrap();
    assert!(bytes.starts_with(BASELINE_MAGIC));
    assert_eq!(
        BaselineAttestationStatement::decode(&bytes).unwrap(),
        statement
    );
    let signature = sign(&statement, "gate-n252");
    assert!(statement.verify_trusted(&signature, &trust(), test_verify_sig));
    let mut other = TrustPolicy::default();
    other.insert_gate_key("gate-n252", test_pubkey("other"));
    other.insert_gate_verifier_digest("gate-n252", sha("verifier"));
    assert!(!statement.verify_trusted(&signature, &other, test_verify_sig));
    let mut tampered = statement.clone();
    tampered.results[1].passed = true;
    assert!(!tampered.verify_trusted(&signature, &trust(), test_verify_sig));
}

#[test]
fn untrusted_signers_and_verifier_digests_are_refused() {
    let mut statement = statement();
    let signature = sign(&statement, "gate-n252");
    let mut no_digest = TrustPolicy::default();
    no_digest.insert_gate_key("gate-n252", test_pubkey("gate-n252"));
    assert!(!statement.verify_trusted(&signature, &no_digest, test_verify_sig));
    statement.verifier_digest = sha("other-verifier");
    let resigned = sign(&statement, "gate-n252");
    assert!(!statement.verify_trusted(&resigned, &trust(), test_verify_sig));
    statement.signer = text("stranger");
    let stranger = sign(&statement, "stranger");
    assert!(!statement.verify_trusted(&stranger, &trust(), test_verify_sig));
}

#[test]
fn baseline_and_context_bytes_never_decode_as_each_other() {
    assert_ne!(BASELINE_MAGIC, MAGIC);
    let baseline = statement().encode().unwrap();
    assert_eq!(
        AttestationStatement::decode(&baseline),
        Err(CoordError::BadMagic)
    );
    let commit = CommitId::new(COMMIT).unwrap();
    let chain = AttestationStatement {
        contract: sha("contract"),
        handoff: sha("handoff"),
        producer: text("worker"),
        result: BaseRef {
            commit,
            snapshot: sha("snap"),
        },
        result_merge: ResultMerge::Direct {},
        acceptance: NonEmpty::new(vec![crate::coord::Acceptance::Review {}]).unwrap(),
        merkle_changes_digest: sha("merkle"),
        signer: text("gate-n252"),
        kind: AttestationKind::Gate {
            verifier_digest: sha("verifier"),
            evidence_digest: sha("evidence"),
        },
    };
    let chain_bytes = chain.encode().unwrap();
    assert_eq!(
        BaselineAttestationStatement::decode(&chain_bytes),
        Err(CoordError::BadMagic)
    );
    // A chain attestation's signature never verifies as a baseline's.
    let chain_sig = sign_statement("gate-n252", &chain);
    assert!(!statement().verify_trusted(chain_sig.as_str(), &trust(), test_verify_sig));
    let mut swapped = MAGIC.to_vec();
    swapped.extend_from_slice(&baseline[BASELINE_MAGIC.len()..]);
    assert!(BaselineAttestationStatement::decode(&swapped).is_err());
}

#[test]
fn unsorted_duplicate_empty_ids_and_short_commits_are_refused() {
    let mut unsorted = statement();
    unsorted.results.reverse();
    assert!(unsorted.encode().is_err());
    let mut duplicate = statement();
    duplicate.results[1].id = "cap-a".to_string();
    assert!(duplicate.encode().is_err());
    let mut empty = statement();
    empty.results[0].id = String::new();
    assert!(empty.encode().is_err());
    let mut short = statement();
    short.commit = CommitId::new("abc123").unwrap();
    assert!(short.encode().is_err());
    let mut upper = statement();
    upper.commit = CommitId::new(COMMIT.to_uppercase()).unwrap();
    assert!(upper.encode().is_err());
    for bad_ts in [0, -1, i64::MIN] {
        let mut bad = statement();
        bad.issued_at_ms = Some(bad_ts);
        assert!(bad.encode().is_err(), "issued_at_ms={bad_ts} must fail");
    }
    let mut legacy = statement();
    legacy.issued_at_ms = None;
    let legacy_bytes = legacy.encode().unwrap();
    assert!(
        !String::from_utf8_lossy(&legacy_bytes).contains("issued_at_ms"),
        "None omits issued_at_ms for legacy canonical round-trip"
    );
    assert_eq!(
        BaselineAttestationStatement::decode(&legacy_bytes).unwrap(),
        legacy
    );
    let mut bytes = statement().encode().unwrap();
    bytes.push(b' ');
    assert_eq!(
        BaselineAttestationStatement::decode(&bytes),
        Err(CoordError::NotCanonical)
    );
    let json = String::from_utf8(unsorted_json()).unwrap();
    assert!(BaselineAttestationStatement::decode(json.as_bytes()).is_err());
}

fn unsorted_json() -> Vec<u8> {
    let mut statement = statement();
    statement.results.reverse();
    let mut bytes = BASELINE_MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, &statement).unwrap();
    bytes
}

#[test]
fn check_digests_bind_kind_and_check() {
    let scenario = FeatureCheck::Scenario {
        name: "check-web".to_string(),
    };
    assert_eq!(scenario.run_parts(), Some(("scenario", "check-web")));
    assert_eq!(FeatureCheck::Review {}.run_parts(), None);
    assert_ne!(
        baseline_check_digest("scenario", "x"),
        baseline_check_digest("check", "x")
    );
    assert_ne!(
        baseline_check_digest("ab", "c"),
        baseline_check_digest("a", "bc")
    );
}
