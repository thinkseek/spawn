#![cfg(test)]

//! The records of `testdata/context-v1/`, built in Rust: each golden vector
//! is the canonical encoding of one of these, so a change to a type's wire
//! form shows up as a golden mismatch, never silently.

use std::collections::BTreeSet;

use crate::coord::{
    Acceptance, Artifact, BaseRef, Blocker, Canonical, ContextBundle, ContextRef, DecisionRecord,
    DraftFact, DriftAction, DriftCause, DriftRecord, Evidence, EvidenceRef, Fact, FileLockLease,
    HandoffDraft, HandoffPacket, Invariant, LeaseMode, LeasePath, NonEmpty, Outcome, Replan,
    RepoPath, Sha256, Sibling, Subject, Supersedes, TaskContract, Text,
};
use crate::id::CommitId;

/// The commits the samples name (real `main` commits).
const C_BASE: &str = "b732e95cb7cdcb4fff955b76ff2ab5a49c1e278b";
const C_MAIN: &str = "c349615810dde4464690be50d79842fe4fe842bf";
pub(super) const C_HEAD: &str = "9e2d4d28121a6dd8a2fa56adce3d8ddaa71de16e";
const C_SIB: &str = "8cff12f224c336598f9469ffb0c19f4a500e960b";
pub(super) const C_NEXT: &str = "b9c2b12be90f0326f82ebd00f31eefb626ad1bc8";

/// The paths the samples name.
pub(super) const PROMPTS: &str = "crates/spawn-cli/src/deliver/prompts.rs";
const PROMPT_TESTS: &str = "crates/spawn-cli/src/deliver/tests/prompts.rs";
pub(super) const REGISTRY: &str = "docs/feature-map/registry.json";
const DELIVER_TESTS: &str = "crates/spawn-cli/src/deliver/tests";

pub(super) fn text<const N: usize>(text: &str) -> Text<N> {
    Text::new(text).expect("sample text")
}

pub(super) fn path(path: &str) -> RepoPath {
    RepoPath::new(path).expect("sample path")
}

/// A digest named by a label: the SHA-256 of the label's bytes.
pub(super) fn sha(label: &str) -> Sha256 {
    Sha256::of(label.as_bytes())
}

fn commit(id: &str) -> CommitId {
    CommitId::new(id).expect("sample commit")
}

pub(super) fn paths(list: &[&str]) -> NonEmpty<BTreeSet<RepoPath>> {
    NonEmpty::new(list.iter().copied().map(path).collect()).expect("sample paths")
}

pub(super) fn lease(path: LeasePath, mode: LeaseMode) -> FileLockLease {
    FileLockLease { path, mode }
}

pub(super) fn contract() -> TaskContract {
    TaskContract {
        task: 612,
        revision: 1,
        mission: 7,
        source: text("spawn"),
        base: BaseRef {
            commit: commit(C_BASE),
            snapshot: sha("snapshot b732e95c"),
        },
        goal: text("Shrink the start prompt to a stub that names the contract digest."),
        non_goals: vec![text("no schema change")],
        leases: BTreeSet::from([
            lease(LeasePath::Dir(path(DELIVER_TESTS)), LeaseMode::Exclusive),
            lease(LeasePath::File(path(REGISTRY)), LeaseMode::Shared),
            lease(LeasePath::File(path(PROMPTS)), LeaseMode::Exclusive),
        ]),
        invariants: BTreeSet::from([
            Invariant::ProtectedPathsUntouched {
                list: sha("rsi/scenarios/protected"),
            },
            Invariant::RegistryCoversFiles {},
            Invariant::BaseTestsKept {},
            Invariant::NoBuildTimeCode {},
            Invariant::LeasesRespected {},
        ]),
        acceptance: NonEmpty::new(vec![
            Acceptance::Check {
                name: text("tests"),
            },
            Acceptance::Scenario {
                name: text("check-features"),
            },
            Acceptance::Test {
                name: text("deliver::tests::prompts"),
            },
            Acceptance::Review {},
        ])
        .expect("sample acceptance"),
        context: ContextRef {
            bundle: sha("bundle mission 7 through 918211"),
            through_event: 918_211,
        },
        split_from: None,
    }
}

fn contract_digest() -> Sha256 {
    contract().digest().expect("contract digest")
}

pub(super) fn draft() -> HandoffDraft {
    HandoffDraft {
        contract: contract_digest(),
        outcome: Outcome::Blocked {
            on: NonEmpty::new(vec![
                Blocker::Decision {
                    question: text("Keep the 400-char quote for old reports?"),
                },
                Blocker::Lease {
                    paths: paths(&[REGISTRY]),
                },
                Blocker::Dependency { task: 611 },
                Blocker::Environment {
                    what: text("no PostgreSQL 16 on the runner"),
                },
            ])
            .expect("sample blockers"),
        },
        summary: text(
            "Stub prompt written \u{2014} the registry entry waits on task 611.\nPrompt tests pass.",
        ),
        facts: vec![
            DraftFact {
                claim: text("The stub stays under 2 KiB."),
                evidence: EvidenceRef::Blob {
                    path: path(PROMPTS),
                },
            },
            DraftFact {
                claim: text("Prompt tests pass."),
                evidence: EvidenceRef::Test {
                    name: text("deliver::tests::prompts"),
                    passed: true,
                },
            },
            DraftFact {
                claim: text("Clippy is clean."),
                evidence: EvidenceRef::Check {
                    name: text("clippy"),
                    passed: true,
                },
            },
        ],
        artifacts: vec![path(PROMPTS)],
        open: vec![Blocker::Decision {
            question: text("Drop the brief-equality dedup now or in PR 3?"),
        }],
    }
}

pub(super) fn fact() -> Fact {
    Fact {
        claim: text("The stub stays under 2 KiB."),
        evidence: Evidence::Blob {
            path: path(PROMPTS),
            blob: sha("blob prompts.rs"),
        },
    }
}

fn fact_digest() -> Sha256 {
    fact().digest().expect("fact digest")
}

/// The prompt tests passing on the commit `on`, as a standalone fact.
pub(super) fn test_fact(on: &str) -> Fact {
    Fact {
        claim: text("Prompt tests pass."),
        evidence: Evidence::Test {
            name: text("deliver::tests::prompts"),
            commit: commit(on),
            passed: true,
        },
    }
}

pub(super) fn packet() -> HandoffPacket {
    HandoffPacket {
        task: 612,
        contract: contract_digest(),
        commit: commit(C_HEAD),
        outcome: Outcome::Done {},
        summary: text("Stub prompt written; prompts stay under 2 KiB."),
        facts: vec![
            fact(),
            test_fact(C_HEAD),
            Fact {
                claim: text("Clippy is clean."),
                evidence: Evidence::Check {
                    name: text("clippy"),
                    commit: commit(C_HEAD),
                    passed: false,
                },
            },
        ],
        artifacts: vec![Artifact {
            path: path(PROMPTS),
            blob: sha("blob prompts.rs"),
        }],
        touched: BTreeSet::from([path(REGISTRY), path(PROMPT_TESTS), path(PROMPTS)]),
        open: vec![Blocker::Dependency { task: 611 }],
    }
}

pub(super) fn decision() -> DecisionRecord {
    DecisionRecord {
        about: Subject::Task { id: 612 },
        text: text(
            "Keep the 400-char quote until PR 3 lands; drop it with the unfinished.rs heuristics.",
        ),
        supersedes: Supersedes::Decision {
            digest: sha("decision 2026-11-28"),
        },
    }
}

pub(super) fn bundle() -> ContextBundle {
    ContextBundle {
        mission: 7,
        through_event: 918_211,
        goal: sha("mission 7 goal"),
        invariants: BTreeSet::from([
            Invariant::RegistryCoversFiles {},
            Invariant::BaseTestsKept {},
        ]),
        facts: BTreeSet::from([fact_digest(), sha("fact 609")]),
        decisions: BTreeSet::from([decision().digest().expect("decision digest")]),
        siblings: BTreeSet::from([
            Sibling {
                task: 611,
                lease: lease(LeasePath::File(path(REGISTRY)), LeaseMode::Shared),
            },
            Sibling {
                task: 612,
                lease: lease(LeasePath::File(path(REGISTRY)), LeaseMode::Shared),
            },
            Sibling {
                task: 613,
                lease: lease(
                    LeasePath::Dir(path("crates/spawn-host/src")),
                    LeaseMode::Exclusive,
                ),
            },
        ]),
    }
}

pub(super) fn drift_main_moved() -> DriftRecord {
    DriftRecord {
        task: 612,
        contract: contract_digest(),
        cause: DriftCause::MainMoved {
            from: commit(C_BASE),
            to: commit(C_MAIN),
            event: 918_377,
        },
        action: DriftAction::Rebase {
            paths: paths(&[REGISTRY]),
        },
    }
}

pub(super) fn drift_sibling_touched() -> DriftRecord {
    DriftRecord {
        task: 612,
        contract: contract_digest(),
        cause: DriftCause::SiblingTouched {
            task: 613,
            commit: commit(C_SIB),
            event: 918_390,
        },
        action: DriftAction::Replan(
            Replan::new(paths(&[REGISTRY, PROMPTS]), paths(&[PROMPTS])).expect("sample replan"),
        ),
    }
}

pub(super) fn drift_refresh_facts() -> DriftRecord {
    DriftRecord {
        task: 612,
        contract: contract_digest(),
        cause: DriftCause::MainMoved {
            from: commit(C_MAIN),
            to: commit(C_NEXT),
            event: 918_400,
        },
        action: DriftAction::RefreshFacts {
            stale: NonEmpty::new(BTreeSet::from([fact_digest()])).expect("sample stale facts"),
        },
    }
}
