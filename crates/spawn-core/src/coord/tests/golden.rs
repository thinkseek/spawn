#![cfg(test)]

//! The golden `spawn-context-v1` vectors of `testdata/context-v1/`: each is
//! the canonical encoding of a sample record, its digest is `sha256:` over
//! those bytes, and records name each other by those digests.

use std::fmt::Debug;

use super::samples::{self, C_HEAD, C_NEXT, text};
use crate::coord::{
    Canonical, DecisionRecord, Evidence, Fact, Failure, HandoffPacket, Outcome, Sha256, Subject,
    Supersedes, TaskContract,
};

const MANIFEST: &str = include_str!("../../../testdata/context-v1/MANIFEST.sha256");

/// Every golden vector, by file name.
const GOLDEN: [(&str, &[u8]); 10] = [
    (
        "context-bundle.ctx",
        include_bytes!("../../../testdata/context-v1/context-bundle.ctx"),
    ),
    (
        "decision.ctx",
        include_bytes!("../../../testdata/context-v1/decision.ctx"),
    ),
    (
        "drift-main-moved.ctx",
        include_bytes!("../../../testdata/context-v1/drift-main-moved.ctx"),
    ),
    (
        "drift-refresh-facts.ctx",
        include_bytes!("../../../testdata/context-v1/drift-refresh-facts.ctx"),
    ),
    (
        "drift-sibling-touched.ctx",
        include_bytes!("../../../testdata/context-v1/drift-sibling-touched.ctx"),
    ),
    (
        "fact.ctx",
        include_bytes!("../../../testdata/context-v1/fact.ctx"),
    ),
    (
        "fact-test.ctx",
        include_bytes!("../../../testdata/context-v1/fact-test.ctx"),
    ),
    (
        "handoff-draft.ctx",
        include_bytes!("../../../testdata/context-v1/handoff-draft.ctx"),
    ),
    (
        "handoff-packet.ctx",
        include_bytes!("../../../testdata/context-v1/handoff-packet.ctx"),
    ),
    (
        "task-contract.ctx",
        include_bytes!("../../../testdata/context-v1/task-contract.ctx"),
    ),
];

/// The golden vector `name`.
pub(super) fn golden(name: &str) -> &'static [u8] {
    GOLDEN
        .iter()
        .find(|(file, _)| *file == name)
        .unwrap_or_else(|| panic!("no golden vector {name}"))
        .1
}

/// The golden vector's text, edited: `from` (which must occur exactly once)
/// replaced by `to`.
pub(super) fn edited(name: &str, from: &str, to: &str) -> Vec<u8> {
    let text = std::str::from_utf8(golden(name)).expect("golden vectors are UTF-8");
    assert_eq!(text.matches(from).count(), 1, "{from:?} once in {name}");
    text.replacen(from, to, 1).into_bytes()
}

/// `record` encodes to exactly the golden bytes, they decode back to it,
/// and its digest is `sha256:` over them.
fn assert_golden<T: Canonical + PartialEq + Debug>(name: &str, record: &T) {
    let bytes = golden(name);
    let encoded = record.encode().expect("encode");
    assert_eq!(
        String::from_utf8_lossy(&encoded),
        String::from_utf8_lossy(bytes),
        "{name}: the encoding drifted from the golden vector"
    );
    assert_eq!(&T::decode(bytes).expect("decode"), record, "{name}");
    assert_eq!(
        record.digest().expect("digest"),
        Sha256::of(bytes),
        "{name}"
    );
}

#[test]
fn golden_vectors_are_the_canonical_encodings_of_their_records() {
    assert_golden("task-contract.ctx", &samples::contract());
    assert_golden("handoff-draft.ctx", &samples::draft());
    assert_golden("handoff-packet.ctx", &samples::packet());
    assert_golden("fact.ctx", &samples::fact());
    assert_golden("fact-test.ctx", &samples::test_fact(C_HEAD));
    assert_golden("decision.ctx", &samples::decision());
    assert_golden("context-bundle.ctx", &samples::bundle());
    assert_golden("drift-main-moved.ctx", &samples::drift_main_moved());
    assert_golden(
        "drift-sibling-touched.ctx",
        &samples::drift_sibling_touched(),
    );
    assert_golden("drift-refresh-facts.ctx", &samples::drift_refresh_facts());
}

#[test]
fn manifest_names_every_golden_vector_with_its_digest() {
    let listed: Vec<(&str, &str)> = MANIFEST
        .lines()
        .map(|line| {
            let (hex, name) = line.split_once("  ").expect("`<hex>  <name>` lines");
            (name, hex)
        })
        .collect();
    let mut files: Vec<&str> = GOLDEN.iter().map(|(name, _)| *name).collect();
    files.sort_unstable();
    let names: Vec<&str> = listed.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, files, "MANIFEST.sha256 lists every vector, sorted");
    for (name, hex) in listed {
        assert_eq!(
            Sha256::of(golden(name)).to_string(),
            format!("sha256:{hex}"),
            "{name}"
        );
    }
}

#[test]
fn records_name_each_other_by_digest() {
    let contract = samples::contract().digest().expect("contract digest");
    assert_eq!(samples::draft().contract, contract);
    assert_eq!(samples::packet().contract, contract);
    assert_eq!(samples::drift_main_moved().contract, contract);
    let fact = samples::fact().digest().expect("fact digest");
    assert!(samples::bundle().facts.contains(&fact));
    let decision = samples::decision().digest().expect("decision digest");
    assert!(samples::bundle().decisions.contains(&decision));
}

#[test]
fn a_digest_depends_on_the_value_never_on_how_it_was_built() {
    let mut rebuilt = samples::contract();
    rebuilt.leases = samples::contract()
        .leases
        .into_iter()
        .rev()
        .chain(samples::contract().leases)
        .collect();
    assert_eq!(
        rebuilt.digest().expect("digest"),
        samples::contract().digest().expect("digest"),
        "sets are values: insertion order and repeats do not show"
    );
    let decoded = TaskContract::decode(golden("task-contract.ctx")).expect("decode");
    assert_eq!(
        decoded.digest().expect("digest"),
        Sha256::of(golden("task-contract.ctx"))
    );
    let mut revised = samples::contract();
    revised.revision = 2;
    assert_ne!(
        revised.digest().expect("digest"),
        samples::contract().digest().expect("digest")
    );
}

#[test]
fn a_test_or_check_fact_names_the_commit_it_verified() {
    let on_head = samples::test_fact(C_HEAD);
    let on_next = samples::test_fact(C_NEXT);
    let check = |on: &Fact| Fact {
        claim: text("Clippy is clean."),
        evidence: match &on.evidence {
            Evidence::Test { commit, .. } => Evidence::Check {
                name: text("clippy"),
                commit: commit.clone(),
                passed: true,
            },
            other => panic!("a test fact, not {other:?}"),
        },
    };
    for (head, next) in [
        (on_head.clone(), on_next.clone()),
        (check(&on_head), check(&on_next)),
    ] {
        assert_ne!(
            head.digest().expect("digest"),
            next.digest().expect("digest"),
            "the same result on two commits is two facts"
        );
        for fact in [head, next] {
            let bytes = fact.encode().expect("encode");
            assert_eq!(Fact::decode(&bytes).expect("decode"), fact);
        }
    }
    let unbound = edited("fact-test.ctx", &format!(r#""commit":"{C_HEAD}","#), "");
    assert!(
        Fact::decode(&unbound).is_err(),
        "a test fact without its commit"
    );
}

#[test]
fn every_variant_round_trips() {
    let mut packet = samples::packet();
    for failure in [
        Failure::Infeasible {
            why: text("The registry cannot be sharded in one task."),
        },
        Failure::Budget {},
        Failure::Engine {
            error: text("engine exited 137"),
        },
    ] {
        packet.outcome = Outcome::Failed { failure };
        let bytes = packet.encode().expect("encode");
        assert_eq!(HandoffPacket::decode(&bytes).expect("decode"), packet);
    }
    let mut decision = samples::decision();
    for (about, supersedes) in [
        (Subject::Mission { id: 7 }, Supersedes::Nothing {}),
        (Subject::Fleet {}, Supersedes::Nothing {}),
    ] {
        decision.about = about;
        decision.supersedes = supersedes;
        let bytes = decision.encode().expect("encode");
        assert_eq!(DecisionRecord::decode(&bytes).expect("decode"), decision);
    }
}
