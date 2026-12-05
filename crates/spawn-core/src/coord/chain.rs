//! Stateless, IO-free verification of a coordination chain (`verify-chain`).
//!
//! A [`ChainBundle`] holds an anchor snapshot, a non-empty sequence of
//! [`ChainLink`]s, and any parent contracts and [`SplitEdge`]s that produced
//! them. [`verify_chain`] checks the whole bundle in one deterministic pass
//! without reading environment variables, files, or a database:
//!
//! - link-to-link causal continuity (`links[0].contract.base == anchor` and
//!   `links[k + 1].contract.base == links[k].result`);
//! - handoff binding (`Outcome::Done`, `handoff.task == contract.task`,
//!   `handoff.commit == result.commit`, and `handoff.contract == contract.digest()`);
//! - scope and protected-path containment (`contract.leases` non-empty, every
//!   `handoff.touched` path covered by a lease, zero `protected_paths`
//!   touched);
//! - independent verification (`Unverified` refused, strict ASCII printable
//!   principal identities, canonical self-review refused, machine `Acceptance`
//!   requires `Gate`);
//! - canonical proof and bundle digest integrity (`compute_proof_digest` binds
//!   contract, handoff, result, producer, attestation, and sources;
//!   `chain_digest` binds anchor, proofs, parents, splits, and protected paths);
//! - global split graph integrity and monotonicity (`1..=MAX_CHILDREN_PER_SPLIT`
//!   children, unique parent edges, single-parent tree with zero cycles,
//!   graph-derived `parent_depth + 1 <= MAX_FISSION_DEPTH`, lease containment,
//!   zero sibling lease conflict, and `child.invariants ⊇ parent.invariants`);
//! - fail-closed `ADR-013` static hygiene (`SPAWN_*_TEST*` env tokens forbidden
//!   in non-test production sources).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::contract::{Acceptance, BaseRef, Invariant, TaskContract};
use super::digest::Sha256;
use super::error::CoordError;
use super::fission::{MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, lease_subset_of};
use super::handoff::{HandoffPacket, Outcome};
use super::lease::{FileLockLease, leases_conflict};
use super::path::RepoPath;
use super::text::{NonEmpty, Text};
use super::wire::Canonical;
use crate::id::CommitId;

/// Role of a principal identity attached to a [`ChainLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    /// Worker/agent identity that produced the candidate link.
    Producer,
    /// Independent reviewer identity on a `Review` attestation.
    Reviewer,
}

/// Independent verification evidence attached to a [`ChainLink`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChainAttestation {
    /// Explicitly unverified; always refused by [`verify_chain`].
    Unverified,
    /// Verified by an independent gate/scenario runner outside the producer.
    Gate {
        /// Digest of the gate binary/harness that ran the check.
        verifier_digest: Sha256,
        /// Digest of the sealed gate log/verdict evidence.
        evidence_digest: Sha256,
    },
    /// Verified by an independent reviewer (`Review`-only acceptance).
    Review {
        /// Reviewer identity; must be valid printable ASCII and differ canonically from `producer`.
        reviewer: Text<200>,
        /// Digest of the sealed review record/notes.
        evidence_digest: Sha256,
    },
}

/// A touched source file supplied with a [`ChainLink`] for `ADR-013` checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductionSource {
    /// Repository-relative path of the touched file.
    pub path: RepoPath,
    /// Full UTF-8 contents of the file at the link's result snapshot.
    pub content: String,
}

/// One executed and sealed link of a verification chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainLink {
    /// Task contract governing this link.
    pub contract: TaskContract,
    /// Sealed handoff packet produced at the end of execution.
    pub handoff: HandoffPacket,
    /// Resulting commit and snapshot after this link applied cleanly.
    pub result: BaseRef,
    /// Producer identity (worker/agent/thread) that generated the candidate.
    pub producer: Text<200>,
    /// Independent verification attestation.
    pub attestation: ChainAttestation,
    /// Canonical `spawn-context-v1` digest computed by [`compute_proof_digest`].
    pub proof: Sha256,
    /// Optional source snapshots for touched paths checked against `ADR-013`.
    #[serde(default)]
    pub touched_production_sources: Vec<ProductionSource>,
}

/// One recursive split edge connecting a parent contract to its child tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitEdge {
    /// Digest of the parent [`TaskContract`].
    pub parent_contract: Sha256,
    /// Recursion depth of `parent_contract` (`0` for root).
    pub parent_depth: u8,
    /// Digests of the child [`TaskContract`]s produced by this split.
    pub children: Vec<Sha256>,
}

/// Complete, self-contained chain input checked by [`verify_chain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainBundle {
    /// Initial baseline commit and snapshot before link 0.
    pub anchor: BaseRef,
    /// Ordered sequence of executed links (`links[0].contract.base == anchor`).
    pub links: NonEmpty<Vec<ChainLink>>,
    /// Non-leaf parent contracts referenced by [`SplitEdge`]s.
    #[serde(default)]
    pub parent_contracts: Vec<TaskContract>,
    /// Split edges to verify for fan-out, depth, lease, graph, and invariant laws.
    #[serde(default)]
    pub splits: Vec<SplitEdge>,
    /// Protected repository paths that no link may touch.
    #[serde(default)]
    pub protected_paths: Vec<RepoPath>,
}

/// Deterministic receipt emitted when every link and split in a chain passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainReceipt {
    /// Verified initial anchor of the chain.
    pub anchor: BaseRef,
    /// Verified final head produced by the last link.
    pub head: BaseRef,
    /// Total number of links verified.
    pub link_count: usize,
    /// Deterministic canonical digest binding anchor, link proofs, parents, splits, and protected paths.
    pub chain_digest: Sha256,
}

/// Closed set of chain verification failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChainViolation {
    /// First link's base does not match the bundle's anchor.
    AnchorMismatch {
        /// Expected anchor from [`ChainBundle::anchor`].
        expected: BaseRef,
        /// Actual base recorded in `links[0].contract.base`.
        actual: BaseRef,
    },
    /// Link `index` does not start from the previous link's `result`.
    BrokenChainLink {
        /// Zero-based link index (`>= 1`).
        index: usize,
        /// Expected base (`links[index - 1].result`).
        expected_base: BaseRef,
        /// Actual base on `links[index].contract.base`.
        actual_base: BaseRef,
    },
    /// Contract at `index` cannot encode canonically.
    ContractEncoding {
        /// Zero-based link index.
        index: usize,
        /// Canonical encoding error description.
        reason: String,
    },
    /// Handoff at `index` cannot encode canonically.
    HandoffEncoding {
        /// Zero-based link index.
        index: usize,
        /// Canonical encoding error description.
        reason: String,
    },
    /// Parent contract at `index` in `parent_contracts` cannot encode canonically.
    ParentContractEncoding {
        /// Zero-based index inside `ChainBundle::parent_contracts`.
        index: usize,
        /// Canonical encoding error description.
        reason: String,
    },
    /// Handoff reports a different task ID than its contract.
    HandoffTaskMismatch {
        /// Zero-based link index.
        index: usize,
        /// Task ID recorded on `links[index].contract.task`.
        contract_task: i64,
        /// Task ID recorded on `links[index].handoff.task`.
        handoff_task: i64,
    },
    /// Handoff names a different contract digest than `links[index].contract`.
    ContractDigestMismatch {
        /// Zero-based link index.
        index: usize,
        /// Digest of `links[index].contract`.
        expected: Sha256,
        /// Digest recorded in `handoff.contract`.
        actual: Sha256,
    },
    /// Link handoff outcome is not [`Outcome::Done`].
    LinkNotDone {
        /// Zero-based link index.
        index: usize,
    },
    /// Handoff commit differs from `links[index].result.commit`.
    ResultCommitMismatch {
        /// Zero-based link index.
        index: usize,
        /// Commit sealed in `handoff.commit`.
        handoff_commit: CommitId,
        /// Commit claimed in `result.commit`.
        result_commit: CommitId,
    },
    /// Contract declares an empty lease set.
    EmptyScope {
        /// Zero-based link index.
        index: usize,
    },
    /// Sealed handoff touched a path outside all contract leases.
    TouchedOutsideScope {
        /// Zero-based link index.
        index: usize,
        /// Out-of-scope path from `handoff.touched`.
        path: RepoPath,
    },
    /// Sealed handoff touched a path listed in `protected_paths`.
    ProtectedPathTouched {
        /// Zero-based link index.
        index: usize,
        /// Protected path that was modified.
        path: RepoPath,
    },
    /// Link carries [`ChainAttestation::Unverified`].
    MissingIndependentVerification {
        /// Zero-based link index.
        index: usize,
    },
    /// Producer or reviewer identity contains non-printable, invisible, or untrimmed characters.
    InvalidPrincipalIdentity {
        /// Zero-based link index.
        index: usize,
        /// Role carrying the invalid identity.
        role: PrincipalRole,
        /// Offending identity value.
        identity: Text<200>,
    },
    /// Reviewer identity canonically matches producer identity.
    SelfVerification {
        /// Zero-based link index.
        index: usize,
        /// Producer identity that matched the reviewer.
        producer: Text<200>,
    },
    /// Contract requires machine acceptance (`Scenario`/`Check`/`Test`) but has only `Review`.
    MachineAcceptanceNotGated {
        /// Zero-based link index.
        index: usize,
    },
    /// Proof or bundle digest preimage failed canonical encoding.
    ProofEncoding {
        /// Zero-based link index.
        index: usize,
        /// Canonical encoding error description.
        reason: String,
    },
    /// Stored `proof` digest does not match [`compute_proof_digest`].
    ProofDigestMismatch {
        /// Zero-based link index.
        index: usize,
        /// Recomputed expected digest.
        expected: Sha256,
        /// Stored digest in `links[index].proof`.
        actual: Sha256,
    },
    /// Same parent contract digest appears in multiple [`SplitEdge`] entries.
    DuplicateSplitParent {
        /// Duplicated parent contract digest.
        parent: Sha256,
    },
    /// Same child contract digest appears under two distinct parent splits.
    SplitChildMultipleParents {
        /// Shared child contract digest.
        child: Sha256,
        /// First parent contract digest claiming `child`.
        first_parent: Sha256,
        /// Second parent contract digest claiming `child`.
        second_parent: Sha256,
    },
    /// Split edges contain a cycle involving `contract`.
    SplitCycle {
        /// Contract digest reached on an active cycle edge.
        contract: Sha256,
    },
    /// Split edge declares a `parent_depth` inconsistent with its graph ancestry.
    SplitDepthMismatch {
        /// Parent contract digest with dishonest depth.
        parent: Sha256,
        /// Depth declared on the [`SplitEdge`].
        declared_depth: u8,
        /// Depth derived by walking [`SplitEdge`] ancestors.
        derived_depth: u8,
    },
    /// Parent contract named by a [`SplitEdge`] is absent from the bundle.
    SplitParentMissing {
        /// Missing parent contract digest.
        parent: Sha256,
    },
    /// Child contract named by a [`SplitEdge`] is absent from the bundle.
    SplitChildMissing {
        /// Parent contract digest.
        parent: Sha256,
        /// Missing child contract digest.
        child: Sha256,
    },
    /// Same child contract digest appears twice in one [`SplitEdge`].
    DuplicateSplitChild {
        /// Parent contract digest.
        parent: Sha256,
        /// Repeated child contract digest.
        child: Sha256,
    },
    /// Child fan-out is outside `1..=MAX_CHILDREN_PER_SPLIT`.
    FanOutOutOfRange {
        /// Parent contract digest.
        parent: Sha256,
        /// Observed child count.
        count: usize,
        /// Inclusive minimum (`1`).
        min: usize,
        /// Inclusive maximum ([`MAX_CHILDREN_PER_SPLIT`]).
        max: usize,
    },
    /// Child split depth exceeds [`MAX_FISSION_DEPTH`].
    DepthLimitExceeded {
        /// Parent contract digest.
        parent: Sha256,
        /// Effective depth of the parent.
        parent_depth: u8,
        /// Maximum allowed child depth.
        max_depth: u8,
    },
    /// Child contract in a split has no leases.
    EmptyChildScope {
        /// Parent contract digest.
        parent: Sha256,
        /// Child contract digest with empty leases.
        child: Sha256,
    },
    /// Child lease is not contained inside any parent lease.
    LeaseNotContainedByParent {
        /// Parent contract digest.
        parent: Sha256,
        /// Child contract digest.
        child: Sha256,
        /// Offending child lease.
        lease: FileLockLease,
    },
    /// Two sibling contracts in one split hold conflicting leases.
    SiblingLeaseConflict {
        /// Parent contract digest.
        parent: Sha256,
        /// First conflicting child digest.
        left_child: Sha256,
        /// Second conflicting child digest.
        right_child: Sha256,
    },
    /// Child contract dropped a required parent [`Invariant`].
    InvariantWeakened {
        /// Parent contract digest.
        parent: Sha256,
        /// Child contract digest.
        child: Sha256,
        /// Parent invariant missing from child.
        missing: Invariant,
    },
    /// Non-test production source references a `SPAWN_*_TEST*` env variable (`ADR-013`).
    TestEnvInProduction {
        /// Zero-based link index.
        index: usize,
        /// Production path containing the forbidden token.
        path: RepoPath,
        /// Forbidden test-only environment token.
        variable: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceDigest {
    path: RepoPath,
    sha256: Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofPreimage {
    contract: Sha256,
    handoff: Sha256,
    result: BaseRef,
    producer: Text<200>,
    attestation: ChainAttestation,
    sources: Vec<SourceDigest>,
}

impl Canonical for ProofPreimage {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChainDigestPreimage {
    anchor: BaseRef,
    link_proofs: Vec<Sha256>,
    parent_contracts: Vec<Sha256>,
    splits: Vec<SplitEdge>,
    protected_paths: Vec<RepoPath>,
}

impl Canonical for ChainDigestPreimage {}

/// Compute the deterministic `spawn-context-v1` proof digest binding a link's
/// `contract_digest`, `handoff_digest`, `result`, `producer`, `attestation`,
/// and `touched_production_sources`.
pub fn compute_proof_digest(
    contract_digest: &Sha256,
    handoff_digest: &Sha256,
    result: &BaseRef,
    producer: &Text<200>,
    attestation: &ChainAttestation,
    touched_production_sources: &[ProductionSource],
) -> Result<Sha256, CoordError> {
    let sources = touched_production_sources
        .iter()
        .map(|source| SourceDigest {
            path: source.path.clone(),
            sha256: Sha256::of(source.content.as_bytes()),
        })
        .collect();
    ProofPreimage {
        contract: *contract_digest,
        handoff: *handoff_digest,
        result: result.clone(),
        producer: producer.clone(),
        attestation: attestation.clone(),
        sources,
    }
    .digest()
}

/// Verify every invariant of `bundle` without reading files, DB, or env.
pub fn verify_chain(bundle: &ChainBundle) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let mut violations = Vec::new();
    let mut contracts = BTreeMap::new();
    let mut parent_digests = Vec::with_capacity(bundle.parent_contracts.len());
    for (index, parent) in bundle.parent_contracts.iter().enumerate() {
        match parent.digest() {
            Ok(digest) => {
                parent_digests.push(digest);
                contracts.insert(digest, parent);
            }
            Err(error) => violations.push(ChainViolation::ParentContractEncoding {
                index,
                reason: error.to_string(),
            }),
        }
    }
    for link in bundle.links.iter() {
        if let Ok(digest) = link.contract.digest() {
            contracts.insert(digest, &link.contract);
        }
    }

    for (index, link) in bundle.links.iter().enumerate() {
        let prev_result = index.checked_sub(1).map(|prev| &bundle.links[prev].result);
        verify_link(
            index,
            link,
            &bundle.anchor,
            prev_result,
            &bundle.protected_paths,
            &mut violations,
        );
    }

    let effective_depths = verify_split_graph(&bundle.splits, &mut violations);
    for edge in &bundle.splits {
        let effective_depth = effective_depths
            .get(&edge.parent_contract)
            .copied()
            .unwrap_or(edge.parent_depth);
        verify_split(edge, effective_depth, &contracts, &mut violations);
    }

    if !violations.is_empty() {
        return Err(violations);
    }

    let chain_digest = ChainDigestPreimage {
        anchor: bundle.anchor.clone(),
        link_proofs: bundle.links.iter().map(|link| link.proof).collect(),
        parent_contracts: parent_digests,
        splits: bundle.splits.clone(),
        protected_paths: bundle.protected_paths.clone(),
    }
    .digest()
    .map_err(|error| {
        vec![ChainViolation::ProofEncoding {
            index: 0,
            reason: error.to_string(),
        }]
    })?;
    let last = &bundle.links[bundle.links.len() - 1];
    Ok(ChainReceipt {
        anchor: bundle.anchor.clone(),
        head: last.result.clone(),
        link_count: bundle.links.len(),
        chain_digest,
    })
}

fn verify_link(
    index: usize,
    link: &ChainLink,
    anchor: &BaseRef,
    prev_result: Option<&BaseRef>,
    protected_paths: &[RepoPath],
    violations: &mut Vec<ChainViolation>,
) {
    match prev_result {
        None => {
            if link.contract.base != *anchor {
                violations.push(ChainViolation::AnchorMismatch {
                    expected: anchor.clone(),
                    actual: link.contract.base.clone(),
                });
            }
        }
        Some(expected_base) => {
            if link.contract.base != *expected_base {
                violations.push(ChainViolation::BrokenChainLink {
                    index,
                    expected_base: expected_base.clone(),
                    actual_base: link.contract.base.clone(),
                });
            }
        }
    }

    if link.handoff.task != link.contract.task {
        violations.push(ChainViolation::HandoffTaskMismatch {
            index,
            contract_task: link.contract.task,
            handoff_task: link.handoff.task,
        });
    }
    if link.handoff.outcome != Outcome::Done {
        violations.push(ChainViolation::LinkNotDone { index });
    }
    if link.handoff.commit != link.result.commit {
        violations.push(ChainViolation::ResultCommitMismatch {
            index,
            handoff_commit: link.handoff.commit.clone(),
            result_commit: link.result.commit.clone(),
        });
    }

    if link.contract.leases.is_empty() {
        violations.push(ChainViolation::EmptyScope { index });
    }
    for touched in &link.handoff.touched {
        if !link
            .contract
            .leases
            .iter()
            .any(|lease| lease.path.covers(touched))
        {
            violations.push(ChainViolation::TouchedOutsideScope {
                index,
                path: touched.clone(),
            });
        }
        if protected_paths
            .iter()
            .any(|protected| touched.is_within(protected))
        {
            violations.push(ChainViolation::ProtectedPathTouched {
                index,
                path: touched.clone(),
            });
        }
    }

    verify_attestation(index, link, violations);
    verify_link_digests(index, link, violations);

    for source in &link.touched_production_sources {
        if let Some(variable) = find_test_env_in_production(&source.path, &source.content) {
            violations.push(ChainViolation::TestEnvInProduction {
                index,
                path: source.path.clone(),
                variable,
            });
        }
    }
}

fn verify_link_digests(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {
    let contract_digest = match link.contract.digest() {
        Ok(digest) => Some(digest),
        Err(error) => {
            violations.push(ChainViolation::ContractEncoding {
                index,
                reason: error.to_string(),
            });
            None
        }
    };
    let handoff_digest = match link.handoff.digest() {
        Ok(digest) => Some(digest),
        Err(error) => {
            violations.push(ChainViolation::HandoffEncoding {
                index,
                reason: error.to_string(),
            });
            None
        }
    };
    if let Some(contract_digest) = contract_digest
        && link.handoff.contract != contract_digest
    {
        violations.push(ChainViolation::ContractDigestMismatch {
            index,
            expected: contract_digest,
            actual: link.handoff.contract,
        });
    }
    if let (Some(contract_digest), Some(handoff_digest)) = (contract_digest, handoff_digest) {
        match compute_proof_digest(
            &contract_digest,
            &handoff_digest,
            &link.result,
            &link.producer,
            &link.attestation,
            &link.touched_production_sources,
        ) {
            Ok(expected) if expected != link.proof => {
                violations.push(ChainViolation::ProofDigestMismatch {
                    index,
                    expected,
                    actual: link.proof,
                });
            }
            Ok(_) => {}
            Err(error) => violations.push(ChainViolation::ProofEncoding {
                index,
                reason: error.to_string(),
            }),
        }
    }
}

fn is_valid_principal_identity(raw: &str) -> bool {
    !raw.is_empty() && raw == raw.trim() && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

fn is_ignorable_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFF}'
            | '\u{E0000}'..='\u{E01EF}'
    )
}

fn canonical_principal(raw: &str) -> String {
    let stripped: String = raw
        .chars()
        .filter(|&ch| !ch.is_control() && !is_ignorable_format_char(ch))
        .collect();
    stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn verify_attestation(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {
    if !is_valid_principal_identity(link.producer.as_str()) {
        violations.push(ChainViolation::InvalidPrincipalIdentity {
            index,
            role: PrincipalRole::Producer,
            identity: link.producer.clone(),
        });
    }
    match &link.attestation {
        ChainAttestation::Unverified => {
            violations.push(ChainViolation::MissingIndependentVerification { index });
        }
        ChainAttestation::Review { reviewer, .. } => {
            if !is_valid_principal_identity(reviewer.as_str()) {
                violations.push(ChainViolation::InvalidPrincipalIdentity {
                    index,
                    role: PrincipalRole::Reviewer,
                    identity: reviewer.clone(),
                });
            }
            if canonical_principal(reviewer.as_str()) == canonical_principal(link.producer.as_str())
            {
                violations.push(ChainViolation::SelfVerification {
                    index,
                    producer: link.producer.clone(),
                });
            }
            if link
                .contract
                .acceptance
                .iter()
                .any(|item| !matches!(item, Acceptance::Review))
            {
                violations.push(ChainViolation::MachineAcceptanceNotGated { index });
            }
        }
        ChainAttestation::Gate { .. } => {}
    }
}

fn verify_split_graph(
    splits: &[SplitEdge],
    violations: &mut Vec<ChainViolation>,
) -> BTreeMap<Sha256, u8> {
    let mut declared_depth = BTreeMap::new();
    let mut adjacency: BTreeMap<Sha256, Vec<Sha256>> = BTreeMap::new();
    let mut parent_of: BTreeMap<Sha256, Sha256> = BTreeMap::new();

    for edge in splits {
        if declared_depth.contains_key(&edge.parent_contract) {
            violations.push(ChainViolation::DuplicateSplitParent {
                parent: edge.parent_contract,
            });
            continue;
        }
        declared_depth.insert(edge.parent_contract, edge.parent_depth);
        let mut unique_children = Vec::with_capacity(edge.children.len());
        let mut edge_seen = BTreeSet::new();
        for &child in &edge.children {
            if !edge_seen.insert(child) {
                continue;
            }
            unique_children.push(child);
            match parent_of.get(&child) {
                Some(&first_parent) if first_parent != edge.parent_contract => {
                    violations.push(ChainViolation::SplitChildMultipleParents {
                        child,
                        first_parent,
                        second_parent: edge.parent_contract,
                    });
                }
                Some(_) => {}
                None => {
                    parent_of.insert(child, edge.parent_contract);
                }
            }
        }
        adjacency.insert(edge.parent_contract, unique_children);
    }

    detect_split_cycles(&adjacency, violations);

    let mut effective_depths = BTreeMap::new();
    for (&parent, &declared) in &declared_depth {
        if let Some((derived, hops)) = compute_ancestor_depth(parent, &parent_of, &declared_depth) {
            if hops > 0 && declared != derived {
                violations.push(ChainViolation::SplitDepthMismatch {
                    parent,
                    declared_depth: declared,
                    derived_depth: derived,
                });
            }
            effective_depths.insert(parent, derived.max(declared));
        } else {
            effective_depths.insert(parent, declared);
        }
    }
    effective_depths
}

fn detect_split_cycles(
    adjacency: &BTreeMap<Sha256, Vec<Sha256>>,
    violations: &mut Vec<ChainViolation>,
) {
    let mut state: BTreeMap<Sha256, u8> = BTreeMap::new();
    let mut reported = BTreeSet::new();
    let mut stack: Vec<(Sha256, usize)> = Vec::new();
    for &start in adjacency.keys() {
        if state.contains_key(&start) {
            continue;
        }
        state.insert(start, 1);
        stack.push((start, 0));
        while let Some((node, next_idx)) = stack.last_mut() {
            let cur = *node;
            let idx = *next_idx;
            let Some(children) = adjacency.get(&cur) else {
                state.insert(cur, 2);
                stack.pop();
                continue;
            };
            if idx >= children.len() {
                state.insert(cur, 2);
                stack.pop();
                continue;
            }
            *next_idx += 1;
            let child = children[idx];
            match state.get(&child).copied() {
                Some(1) if reported.insert(child) => {
                    violations.push(ChainViolation::SplitCycle { contract: child });
                }
                None => {
                    state.insert(child, 1);
                    stack.push((child, 0));
                }
                _ => {}
            }
        }
    }
}

fn compute_ancestor_depth(
    start: Sha256,
    parent_of: &BTreeMap<Sha256, Sha256>,
    declared_depth: &BTreeMap<Sha256, u8>,
) -> Option<(u8, usize)> {
    let mut current = start;
    let mut hops: usize = 0;
    let mut visited = BTreeSet::from([start]);
    while let Some(&parent) = parent_of.get(&current) {
        if !visited.insert(parent) {
            return None;
        }
        hops += 1;
        current = parent;
    }
    let root_depth = declared_depth.get(&current).copied().unwrap_or(0);
    let derived = root_depth.saturating_add(u8::try_from(hops).unwrap_or(u8::MAX));
    Some((derived, hops))
}

fn verify_split(
    edge: &SplitEdge,
    effective_depth: u8,
    contracts: &BTreeMap<Sha256, &TaskContract>,
    violations: &mut Vec<ChainViolation>,
) {
    let Some(&parent) = contracts.get(&edge.parent_contract) else {
        violations.push(ChainViolation::SplitParentMissing {
            parent: edge.parent_contract,
        });
        return;
    };

    if edge.children.is_empty() || edge.children.len() > MAX_CHILDREN_PER_SPLIT {
        violations.push(ChainViolation::FanOutOutOfRange {
            parent: edge.parent_contract,
            count: edge.children.len(),
            min: 1,
            max: MAX_CHILDREN_PER_SPLIT,
        });
    }
    if effective_depth
        .checked_add(1)
        .is_none_or(|next| next > MAX_FISSION_DEPTH)
    {
        violations.push(ChainViolation::DepthLimitExceeded {
            parent: edge.parent_contract,
            parent_depth: effective_depth,
            max_depth: MAX_FISSION_DEPTH,
        });
    }

    let mut seen = BTreeSet::new();
    let mut resolved: Vec<(Sha256, &TaskContract)> = Vec::with_capacity(edge.children.len());
    for &child_digest in &edge.children {
        if !seen.insert(child_digest) {
            violations.push(ChainViolation::DuplicateSplitChild {
                parent: edge.parent_contract,
                child: child_digest,
            });
            continue;
        }
        if let Some(&child) = contracts.get(&child_digest) {
            resolved.push((child_digest, child));
        } else {
            violations.push(ChainViolation::SplitChildMissing {
                parent: edge.parent_contract,
                child: child_digest,
            });
        }
    }

    verify_split_children(edge.parent_contract, parent, &resolved, violations);
}

fn verify_split_children(
    parent_digest: Sha256,
    parent: &TaskContract,
    resolved: &[(Sha256, &TaskContract)],
    violations: &mut Vec<ChainViolation>,
) {
    for &(child_digest, child) in resolved {
        if child.leases.is_empty() {
            violations.push(ChainViolation::EmptyChildScope {
                parent: parent_digest,
                child: child_digest,
            });
        }
        for lease in &child.leases {
            if !parent
                .leases
                .iter()
                .any(|parent_lease| lease_subset_of(lease, parent_lease))
            {
                violations.push(ChainViolation::LeaseNotContainedByParent {
                    parent: parent_digest,
                    child: child_digest,
                    lease: lease.clone(),
                });
            }
        }
        for invariant in &parent.invariants {
            if !child.invariants.contains(invariant) {
                violations.push(ChainViolation::InvariantWeakened {
                    parent: parent_digest,
                    child: child_digest,
                    missing: *invariant,
                });
            }
        }
    }

    for left_idx in 0..resolved.len() {
        for right_idx in (left_idx + 1)..resolved.len() {
            let (left_digest, left_contract) = resolved[left_idx];
            let (right_digest, right_contract) = resolved[right_idx];
            if leases_overlap_conflict(left_contract, right_contract) {
                violations.push(ChainViolation::SiblingLeaseConflict {
                    parent: parent_digest,
                    left_child: left_digest,
                    right_child: right_digest,
                });
            }
        }
    }
}

fn leases_overlap_conflict(left: &TaskContract, right: &TaskContract) -> bool {
    left.leases.iter().any(|left_lease| {
        right
            .leases
            .iter()
            .any(|right_lease| leases_conflict(left_lease, right_lease))
    })
}

/// Scan `content` of `path` for any `SPAWN_*_TEST*` environment token in
/// non-test production code (`ADR-013`).
///
/// Test-only files (`tests/`, `testdata/`, `*_test.rs`, `*_tests.rs`,
/// `*.test.ts*`, `test-*`, `rsi/scenarios/`, `#![cfg(test)]`),
/// non-executable documentation files (`.md`, `.markdown`, `.txt`, `.rst`,
/// `.adoc`), `#[cfg(test)]` items in Rust sources, and lexically valid
/// comments per file extension are ignored; executable scripts anywhere
/// (including under `docs/`) are still scanned, and unclosed comments or
/// attributes fail closed.
pub fn find_test_env_in_production(path: &RepoPath, content: &str) -> Option<String> {
    if is_test_only_path(path) || is_documentation_path(path) {
        return None;
    }
    let ext = std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("rs") => find_test_env_in_rust(content),
        Some("sh" | "bash") => {
            let prod = strip_shell_comments(content);
            first_test_env_token(&prod)
        }
        Some("ts" | "tsx" | "js" | "mjs") => {
            let prod = strip_js_comments(content);
            first_test_env_token(&prod)
        }
        Some("go") => {
            let prod = strip_go_comments(content);
            first_test_env_token(&prod)
        }
        Some("py") => {
            let prod = strip_python_comments(content);
            first_test_env_token(&prod)
        }
        _ => first_test_env_token(content),
    }
}

fn is_test_only_path(path: &RepoPath) -> bool {
    let raw = path.as_str();
    if raw == "rsi/scenarios" || raw.starts_with("rsi/scenarios/") {
        return true;
    }
    let mut file = "";
    for component in raw.split('/') {
        file = component;
        if matches!(component, "tests" | "testdata" | "test") {
            return true;
        }
    }
    file == "tests.rs"
        || file == "test.rs"
        || file.ends_with("_test.rs")
        || file.ends_with("_tests.rs")
        || file.ends_with(".test.ts")
        || file.ends_with(".test.tsx")
        || file.ends_with(".spec.ts")
        || file.starts_with("test-")
        || file.starts_with("test_")
}

fn is_documentation_path(path: &RepoPath) -> bool {
    std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "rst" | "adoc"
            )
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsDelim {
    Brace,
    Paren,
    Bracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsTokenKind {
    Ident,
    RawIdent,
    StringLit,
    Pound,
    Bang,
    Comma,
    Semi,
    Open(RsDelim),
    Close(RsDelim),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RsToken {
    kind: RsTokenKind,
    start: usize,
    end: usize,
}

impl RsToken {
    fn ident_name(self, src: &str) -> Option<&str> {
        match self.kind {
            RsTokenKind::Ident => Some(&src[self.start..self.end]),
            RsTokenKind::RawIdent => Some(&src[self.start + 2..self.end]),
            _ => None,
        }
    }

    fn is_kw(self, src: &str, expected: &str) -> bool {
        self.kind == RsTokenKind::Ident && &src[self.start..self.end] == expected
    }
}

fn find_test_env_in_rust(src: &str) -> Option<String> {
    let tokens = tokenize_rust(src);
    let prod = strip_rs_cfg_test_tokens(src, &tokens);
    for tok in prod {
        if let Some(found) = first_test_env_token(&src[tok.start..tok.end]) {
            return Some(found);
        }
    }
    None
}

fn skip_rs_block_comment(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn try_lex_rs_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let idx = if bytes[start..].starts_with(b"br") || bytes[start..].starts_with(b"cr") {
        start + 2
    } else if bytes[start] == b'r' {
        start + 1
    } else {
        return None;
    };
    let mut hashes = 0usize;
    while bytes.get(idx + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(idx + hashes) != Some(&b'"') {
        return None;
    }
    let mut i = idx + hashes + 1;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && i + 1 + hashes <= bytes.len()
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(bytes.len())
}

fn try_lex_rs_quoted_string(src: &str, bytes: &[u8], start: usize) -> Option<usize> {
    let idx = if bytes[start] == b'"' {
        start + 1
    } else if matches!(bytes.get(start), Some(b'b' | b'c')) && bytes.get(start + 1) == Some(&b'"') {
        start + 2
    } else {
        return None;
    };
    let mut i = idx;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = src
                    .get(i + 1..)
                    .and_then(|rest| rest.chars().next())
                    .map_or(bytes.len(), |ch| i + 1 + ch.len_utf8());
            }
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    Some(bytes.len())
}

fn try_lex_rs_char_or_lifetime(
    src: &str,
    bytes: &[u8],
    start: usize,
) -> Option<(RsTokenKind, usize)> {
    let (is_byte, q) = if bytes[start] == b'b' && bytes.get(start + 1) == Some(&b'\'') {
        (true, start + 1)
    } else if bytes[start] == b'\'' {
        (false, start)
    } else {
        return None;
    };
    let after = q + 1;
    if after >= bytes.len() {
        return None;
    }
    if bytes[after] == b'\\' {
        if after + 1 >= bytes.len() {
            return None;
        }
        let mut i = after + 2;
        while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i += 1;
        }
        return (bytes.get(i) == Some(&b'\'')).then_some((RsTokenKind::StringLit, i + 1));
    }
    if let Some(ch) = src[after..].chars().next()
        && ch != '\''
        && ch != '\n'
    {
        let next = after + ch.len_utf8();
        if bytes.get(next) == Some(&b'\'') {
            return Some((RsTokenKind::StringLit, next + 1));
        }
    }
    if !is_byte {
        let ch = src[after..].chars().next()?;
        if ch.is_alphabetic() || ch == '_' {
            let mut end = after + ch.len_utf8();
            for c in src[end..].chars() {
                if c.is_alphanumeric() || c == '_' {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            return Some((RsTokenKind::Other, end));
        }
    }
    None
}

fn try_lex_rs_ident(src: &str, bytes: &[u8], start: usize) -> Option<(RsTokenKind, usize)> {
    let (is_raw, ident_start) = if bytes[start..].starts_with(b"r#") {
        (true, start + 2)
    } else {
        (false, start)
    };
    let first = src.get(ident_start..)?.chars().next()?;
    if !first.is_alphabetic() && first != '_' {
        return None;
    }
    let mut end = ident_start + first.len_utf8();
    for ch in src[end..].chars() {
        if ch.is_alphanumeric() || ch == '_' {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    let kind = if is_raw {
        RsTokenKind::RawIdent
    } else {
        RsTokenKind::Ident
    };
    Some((kind, end))
}

fn lex_rs_punct(b: u8, start: usize) -> (RsTokenKind, usize) {
    let kind = match b {
        b'#' => RsTokenKind::Pound,
        b'!' => RsTokenKind::Bang,
        b',' => RsTokenKind::Comma,
        b';' => RsTokenKind::Semi,
        b'{' => RsTokenKind::Open(RsDelim::Brace),
        b'}' => RsTokenKind::Close(RsDelim::Brace),
        b'(' => RsTokenKind::Open(RsDelim::Paren),
        b')' => RsTokenKind::Close(RsDelim::Paren),
        b'[' => RsTokenKind::Open(RsDelim::Bracket),
        b']' => RsTokenKind::Close(RsDelim::Bracket),
        _ => RsTokenKind::Other,
    };
    (kind, start + 1)
}

fn tokenize_rust(src: &str) -> Vec<RsToken> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            if let Some(end) = skip_rs_block_comment(bytes, i + 2) {
                i = end;
            } else {
                out.push(RsToken {
                    kind: RsTokenKind::StringLit,
                    start: i,
                    end: bytes.len(),
                });
                i = bytes.len();
            }
        } else if let Some(end) =
            try_lex_rs_raw_string(bytes, i).or_else(|| try_lex_rs_quoted_string(src, bytes, i))
        {
            out.push(RsToken {
                kind: RsTokenKind::StringLit,
                start: i,
                end,
            });
            i = end;
        } else if let Some((kind, end)) =
            try_lex_rs_char_or_lifetime(src, bytes, i).or_else(|| try_lex_rs_ident(src, bytes, i))
        {
            out.push(RsToken {
                kind,
                start: i,
                end,
            });
            i = end;
        } else if !b.is_ascii() {
            let len = src[i..].chars().next().map_or(1, char::len_utf8);
            out.push(RsToken {
                kind: RsTokenKind::Other,
                start: i,
                end: i + len,
            });
            i += len;
        } else {
            let (kind, end) = lex_rs_punct(b, i);
            out.push(RsToken {
                kind,
                start: i,
                end,
            });
            i = end;
        }
    }
    out
}

fn matching_rs_close(tokens: &[RsToken], open_idx: usize) -> Option<usize> {
    let RsTokenKind::Open(open) = tokens.get(open_idx)?.kind else {
        return None;
    };
    let mut stack = vec![open];
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx + 1) {
        match tok.kind {
            RsTokenKind::Open(d) => stack.push(d),
            RsTokenKind::Close(d) => {
                if stack.pop() != Some(d) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_rs_top_level_commas(tokens: &[RsToken]) -> Vec<&[RsToken]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            RsTokenKind::Open(_) => depth += 1,
            RsTokenKind::Close(_) => depth = depth.saturating_sub(1),
            RsTokenKind::Comma if depth == 0 => {
                if start < idx {
                    parts.push(&tokens[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn is_cfg_test_pred(src: &str, tokens: &[RsToken]) -> bool {
    if tokens.len() == 1 {
        return tokens[0].ident_name(src) == Some("test");
    }
    if tokens.len() >= 3
        && tokens[1].kind == RsTokenKind::Open(RsDelim::Paren)
        && matching_rs_close(tokens, 1) == Some(tokens.len() - 1)
    {
        let args = split_rs_top_level_commas(&tokens[2..tokens.len() - 1]);
        if tokens[0].is_kw(src, "all") {
            return args.iter().any(|arg| is_cfg_test_pred(src, arg));
        }
        if tokens[0].is_kw(src, "any") {
            return !args.is_empty() && args.iter().all(|arg| is_cfg_test_pred(src, arg));
        }
    }
    false
}

fn is_cfg_test_attr(src: &str, inner: &[RsToken]) -> bool {
    inner.len() >= 3
        && inner[0].is_kw(src, "cfg")
        && inner[1].kind == RsTokenKind::Open(RsDelim::Paren)
        && matching_rs_close(inner, 1) == Some(inner.len() - 1)
        && is_cfg_test_pred(src, &inner[2..inner.len() - 1])
}

fn skip_rs_cfg_test_item(src: &str, tokens: &[RsToken], start: usize) -> Option<usize> {
    let mut has_cfg_test = false;
    let mut cursor = start;
    while tokens
        .get(cursor)
        .is_some_and(|t| t.kind == RsTokenKind::Pound)
        && tokens
            .get(cursor + 1)
            .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
    {
        let end_bracket = matching_rs_close(tokens, cursor + 1)?;
        if is_cfg_test_attr(src, &tokens[cursor + 2..end_bracket]) {
            has_cfg_test = true;
        }
        cursor = end_bracket + 1;
    }
    if !has_cfg_test {
        return None;
    }
    let mut j = cursor;
    while j < tokens.len() {
        match tokens[j].kind {
            RsTokenKind::Open(RsDelim::Paren | RsDelim::Bracket) => {
                j = matching_rs_close(tokens, j)? + 1;
            }
            RsTokenKind::Open(RsDelim::Brace) => {
                let close = matching_rs_close(tokens, j)?;
                if tokens
                    .get(close + 1)
                    .is_some_and(|t| t.kind == RsTokenKind::Semi)
                {
                    return Some(close + 2);
                }
                return Some(close + 1);
            }
            RsTokenKind::Semi => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

fn has_closing_brace(tokens: &[RsToken], start: usize, start_depth: usize) -> bool {
    let mut depth = start_depth;
    for tok in &tokens[start..] {
        match tok.kind {
            RsTokenKind::Open(RsDelim::Brace) => depth += 1,
            RsTokenKind::Close(RsDelim::Brace) => {
                if depth <= start_depth {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    false
}

fn strip_rs_cfg_test_tokens(src: &str, tokens: &[RsToken]) -> Vec<RsToken> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut inner_skip_target: Option<usize> = None;

    while i < tokens.len() {
        if let Some(target_depth) = inner_skip_target {
            match tokens[i].kind {
                RsTokenKind::Open(RsDelim::Brace) => brace_depth += 1,
                RsTokenKind::Close(RsDelim::Brace) => {
                    if brace_depth <= target_depth {
                        inner_skip_target = None;
                        continue;
                    }
                    brace_depth -= 1;
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        if tokens[i].kind == RsTokenKind::Pound
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == RsTokenKind::Bang)
            && tokens
                .get(i + 2)
                .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
            && let Some(end_bracket) = matching_rs_close(tokens, i + 2)
            && is_cfg_test_attr(src, &tokens[i + 3..end_bracket])
        {
            if brace_depth == 0 {
                break;
            }
            if has_closing_brace(tokens, end_bracket + 1, brace_depth) {
                inner_skip_target = Some(brace_depth);
                i = end_bracket + 1;
                continue;
            }
        }

        if tokens[i].kind == RsTokenKind::Pound
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
            && let Some(item_end) = skip_rs_cfg_test_item(src, tokens, i)
        {
            i = item_end;
            continue;
        }

        match tokens[i].kind {
            RsTokenKind::Open(RsDelim::Brace) => brace_depth += 1,
            RsTokenKind::Close(RsDelim::Brace) => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        out.push(tokens[i]);
        i += 1;
    }
    out
}

fn shell_comment_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0
        || matches!(
            bytes[idx - 1],
            b'\n' | b' ' | b'\t' | b';' | b'&' | b'|' | b'('
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ShellQuote {
    #[default]
    None,
    Single {
        ansi_c: bool,
    },
    Double,
    Backtick,
}

#[derive(Default)]
struct ShellState {
    quote: ShellQuote,
    escaped: bool,
    param_brace_depth: usize,
    arith_depth: usize,
}

impl ShellState {
    fn consume_quoted_byte(&mut self, b: u8) -> bool {
        if self.escaped {
            self.escaped = false;
            return true;
        }
        match self.quote {
            ShellQuote::Single { ansi_c } => {
                if ansi_c && b == b'\\' {
                    self.escaped = true;
                } else if b == b'\'' {
                    self.quote = ShellQuote::None;
                }
                true
            }
            ShellQuote::Double => {
                if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.quote = ShellQuote::None;
                }
                true
            }
            ShellQuote::Backtick => {
                if b == b'\\' {
                    self.escaped = true;
                } else if b == b'`' {
                    self.quote = ShellQuote::None;
                }
                true
            }
            ShellQuote::None => {
                if b == b'\\' {
                    self.escaped = true;
                    return true;
                }
                false
            }
        }
    }
}

fn parse_shell_heredoc(bytes: &[u8], mut i: usize) -> Option<(String, bool, usize)> {
    let mut strip_tabs = false;
    if bytes.get(i) == Some(&b'-') {
        strip_tabs = true;
        i += 1;
    }
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    let mut delim = Vec::new();
    let start = i;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(
            b,
            b'\n' | b'\r' | b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
        ) {
            break;
        }
        match b {
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    delim.push(bytes[i]);
                    i += 1;
                }
                if bytes.get(i) == Some(&b'\'') {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    delim.push(bytes[i]);
                    i += 1;
                }
                if bytes.get(i) == Some(&b'"') {
                    i += 1;
                }
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                delim.push(bytes[i]);
                i += 1;
            }
            _ => {
                delim.push(b);
                i += 1;
            }
        }
    }
    if i == start && delim.is_empty() {
        return None;
    }
    String::from_utf8(delim)
        .ok()
        .map(|word| (word, strip_tabs, i))
}

fn consume_shell_heredocs(
    bytes: &[u8],
    mut idx: usize,
    pending: &mut VecDeque<(String, bool)>,
) -> usize {
    while let Some((delim, strip_tabs)) = pending.pop_front() {
        while idx < bytes.len() {
            let line_start = idx;
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            let line_end = idx;
            if idx < bytes.len() && bytes[idx] == b'\n' {
                idx += 1;
            }
            let mut trimmed = &bytes[line_start..line_end];
            trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            if strip_tabs {
                while let Some(rest) = trimmed.strip_prefix(b"\t") {
                    trimmed = rest;
                }
            }
            if trimmed == delim.as_bytes() {
                break;
            }
        }
    }
    idx
}

fn strip_shell_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut state = ShellState::default();
    let mut pending_heredocs: VecDeque<(String, bool)> = VecDeque::new();
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if state.consume_quoted_byte(b) {
            idx += 1;
            continue;
        }
        match b {
            b'\n' if !pending_heredocs.is_empty() => {
                idx = consume_shell_heredocs(bytes, idx + 1, &mut pending_heredocs);
                continue;
            }
            b'$' if bytes.get(idx + 1) == Some(&b'\'') => {
                state.quote = ShellQuote::Single { ansi_c: true };
                idx += 2;
                continue;
            }
            b'$' if bytes[idx..].starts_with(b"$((") => {
                state.arith_depth += 1;
                idx += 3;
                continue;
            }
            b'$' if bytes.get(idx + 1) == Some(&b'{') => {
                state.param_brace_depth += 1;
                idx += 2;
                continue;
            }
            b')' if state.arith_depth > 0 && bytes[idx..].starts_with(b"))") => {
                state.arith_depth -= 1;
                idx += 2;
                continue;
            }
            b'\'' => state.quote = ShellQuote::Single { ansi_c: false },
            b'"' => state.quote = ShellQuote::Double,
            b'`' => state.quote = ShellQuote::Backtick,
            b'}' => state.param_brace_depth = state.param_brace_depth.saturating_sub(1),
            b'<' if state.arith_depth == 0
                && bytes[idx..].starts_with(b"<<")
                && bytes.get(idx + 2) != Some(&b'<') =>
            {
                if let Some((delim, strip_tabs, next_idx)) = parse_shell_heredoc(bytes, idx + 2) {
                    pending_heredocs.push_back((delim, strip_tabs));
                    idx = next_idx;
                    continue;
                }
            }
            b'#' if state.param_brace_depth == 0 && shell_comment_boundary(bytes, idx) => {
                out.push_str(&content[last_kept..idx]);
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    idx += 1;
                }
                last_kept = idx;
                continue;
            }
            _ => {}
        }
        idx += 1;
    }
    out.push_str(&content[last_kept..]);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsCtx {
    Template,
    TemplateExpr,
    Brace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsParen {
    Control,
    Expr,
}

struct JsLexerState {
    js_stack: Vec<JsCtx>,
    paren_stack: Vec<JsParen>,
    regex_allowed: bool,
    last_ident_is_control: bool,
}

impl JsLexerState {
    fn new() -> Self {
        Self {
            js_stack: Vec::new(),
            paren_stack: Vec::new(),
            regex_allowed: true,
            last_ident_is_control: false,
        }
    }

    fn step_template(&mut self, bytes: &[u8], idx: usize) -> usize {
        match bytes[idx] {
            b'\\' => (idx + 2).min(bytes.len()),
            b'$' if bytes.get(idx + 1) == Some(&b'{') => {
                self.js_stack.push(JsCtx::TemplateExpr);
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 2
            }
            b'`' => {
                self.js_stack.pop();
                self.regex_allowed = false;
                self.last_ident_is_control = false;
                idx + 1
            }
            _ => idx + 1,
        }
    }

    fn step_code_token(&mut self, content: &str, bytes: &[u8], idx: usize) -> usize {
        match bytes[idx] {
            b'+' | b'-' if bytes[idx..].starts_with(b"++") || bytes[idx..].starts_with(b"--") => {
                self.regex_allowed = false;
                self.last_ident_is_control = false;
                idx + 2
            }
            b'{' => {
                if !self.js_stack.is_empty() {
                    self.js_stack.push(JsCtx::Brace);
                }
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 1
            }
            b'}' => {
                if matches!(
                    self.js_stack.last(),
                    Some(JsCtx::Brace | JsCtx::TemplateExpr)
                ) {
                    self.js_stack.pop();
                }
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 1
            }
            b'(' => {
                self.paren_stack.push(if self.last_ident_is_control {
                    JsParen::Control
                } else {
                    JsParen::Expr
                });
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 1
            }
            b')' => {
                self.regex_allowed = self.paren_stack.pop() == Some(JsParen::Control);
                self.last_ident_is_control = false;
                idx + 1
            }
            b'\n' => {
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 1
            }
            b' ' | b'\t' | b'\r' => idx + 1,
            b']' | b'0'..=b'9' => {
                self.regex_allowed = false;
                self.last_ident_is_control = false;
                idx + 1
            }
            b if b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') => {
                let end = lex_js_ident(bytes, idx);
                let ident = &content[idx..end];
                self.last_ident_is_control = matches!(ident, "if" | "while" | "for" | "with");
                self.regex_allowed = js_ident_allows_regex(ident);
                end
            }
            b => {
                if b.is_ascii() {
                    self.regex_allowed = true;
                    self.last_ident_is_control = false;
                }
                idx + 1
            }
        }
    }
}

fn skip_js_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn try_lex_js_regex(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'/') {
        return None;
    }
    if matches!(bytes.get(start + 1), Some(b'/' | b'*' | b'\n') | None) {
        return None;
    }
    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            return None;
        }
        if b == b'\\' {
            if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                return None;
            }
            i += 2;
            continue;
        }
        if b == b'[' {
            in_class = true;
        } else if b == b']' {
            in_class = false;
        } else if b == b'/' && !in_class {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn js_ident_allows_regex(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "case"
            | "throw"
            | "in"
            | "of"
            | "instanceof"
            | "typeof"
            | "void"
            | "delete"
            | "yield"
            | "await"
            | "new"
            | "else"
            | "do"
            | "export"
            | "default"
    )
}

fn lex_js_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$')) {
        i += 1;
    }
    i
}

fn strip_js_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut state = JsLexerState::new();
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        if state.js_stack.last() == Some(&JsCtx::Template) {
            idx = state.step_template(bytes, idx);
            continue;
        }
        match bytes[idx] {
            b'"' | b'\'' => {
                idx = skip_js_quoted(bytes, idx, bytes[idx]);
                state.regex_allowed = false;
                state.last_ident_is_control = false;
            }
            b'`' => {
                state.js_stack.push(JsCtx::Template);
                state.last_ident_is_control = false;
                idx += 1;
            }
            b'/' if bytes[idx..].starts_with(b"//") => {
                out.push_str(&content[last_kept..idx]);
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    idx += 1;
                }
                last_kept = idx;
            }
            b'/' if bytes[idx..].starts_with(b"/*")
                && let Some(rel_end) = content[idx + 2..].find("*/") =>
            {
                out.push_str(&content[last_kept..idx]);
                out.push(' ');
                idx = idx + 2 + rel_end + 2;
                last_kept = idx;
            }
            b'/' if state.regex_allowed => {
                if let Some(end) = try_lex_js_regex(bytes, idx) {
                    idx = end;
                    state.regex_allowed = false;
                    state.last_ident_is_control = false;
                } else {
                    state.regex_allowed = true;
                    state.last_ident_is_control = false;
                    idx += 1;
                }
            }
            _ => idx = state.step_code_token(content, bytes, idx),
        }
    }
    out.push_str(&content[last_kept..]);
    out
}

fn strip_go_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' && q != b'`' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            idx += 1;
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            quote = Some(b);
            idx += 1;
            continue;
        }
        if bytes[idx..].starts_with(b"//") {
            out.push_str(&content[last_kept..idx]);
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            last_kept = idx;
            continue;
        }
        if bytes[idx..].starts_with(b"/*")
            && let Some(rel_end) = content[idx + 2..].find("*/")
        {
            out.push_str(&content[last_kept..idx]);
            out.push(' ');
            idx = idx + 2 + rel_end + 2;
            last_kept = idx;
            continue;
        }
        idx += 1;
    }
    out.push_str(&content[last_kept..]);
    out
}

fn strip_python_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut triple: Option<&[u8; 3]> = None;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if escaped {
            escaped = false;
            idx += 1;
            continue;
        }
        if let Some(delim) = triple {
            if b == b'\\' {
                escaped = true;
                idx += 1;
            } else if bytes[idx..].starts_with(delim) {
                triple = None;
                idx += 3;
            } else {
                idx += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if b == b'\\' {
                escaped = true;
            } else if b == q || b == b'\n' {
                quote = None;
            }
            idx += 1;
            continue;
        }
        if bytes[idx..].starts_with(b"\"\"\"") {
            triple = Some(b"\"\"\"");
            idx += 3;
        } else if bytes[idx..].starts_with(b"'''") {
            triple = Some(b"'''");
            idx += 3;
        } else if matches!(b, b'"' | b'\'') {
            quote = Some(b);
            idx += 1;
        } else if b == b'#' {
            out.push_str(&content[last_kept..idx]);
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            last_kept = idx;
        } else {
            idx += 1;
        }
    }
    out.push_str(&content[last_kept..]);
    out
}

fn first_test_env_token(text: &str) -> Option<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .find(|token| is_test_env_token(token))
        .map(str::to_string)
}

fn is_test_env_token(token: &str) -> bool {
    token.starts_with("SPAWN_")
        && (token.contains("_TEST_") || token.ends_with("_TEST"))
        && token
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}
