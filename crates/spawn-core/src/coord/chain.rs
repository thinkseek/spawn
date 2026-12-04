//! Stateless, IO-free verification of a coordination chain (`verify-chain`).
//!
//! A [`ChainBundle`] holds an anchor snapshot, a non-empty sequence of
//! [`ChainLink`]s, and any parent contracts and [`SplitEdge`]s that produced
//! them. [`verify_chain`] checks the whole bundle in one deterministic pass
//! without reading environment variables, files, or a database:
//!
//! - link-to-link causal continuity (`links[0].contract.base == anchor` and
//!   `links[k + 1].contract.base == links[k].result`);
//! - handoff binding (`Outcome::Done`, `handoff.commit == result.commit`, and
//!   `handoff.contract == contract.digest()`);
//! - scope and protected-path containment (`contract.leases` non-empty, every
//!   `handoff.touched` path covered by a lease, zero `protected_paths`
//!   touched);
//! - independent verification (`Unverified` refused, self-review
//!   `reviewer == producer` refused, machine `Acceptance` requires `Gate`);
//! - canonical proof digest integrity (`compute_proof_digest`);
//! - monotonic split edges (`1..=MAX_CHILDREN_PER_SPLIT` children,
//!   `parent_depth + 1 <= MAX_FISSION_DEPTH`, lease containment, zero sibling
//!   lease conflict, and `child.invariants ⊇ parent.invariants`);
//! - `ADR-013` static hygiene (`SPAWN_*_TEST*` env tokens forbidden in
//!   non-test production sources).

use std::collections::{BTreeMap, BTreeSet};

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
        /// Reviewer identity; must differ from the link's `producer`.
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
    /// Split edges to verify for fan-out, depth, lease, and invariant laws.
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
    /// Deterministic digest over the anchor and every link proof.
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
    /// Reviewer identity matches producer identity.
    SelfVerification {
        /// Zero-based link index.
        index: usize,
        /// Shared producer/reviewer identity.
        producer: Text<200>,
    },
    /// Contract requires machine acceptance (`Scenario`/`Check`/`Test`) but has only `Review`.
    MachineAcceptanceNotGated {
        /// Zero-based link index.
        index: usize,
    },
    /// Proof preimage failed canonical encoding.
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
        /// Depth of the parent.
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
struct ProofPreimage {
    base: BaseRef,
    contract: Sha256,
    result: BaseRef,
    attestation: ChainAttestation,
}

impl Canonical for ProofPreimage {}

/// Compute the deterministic `spawn-context-v1` proof digest binding a link's
/// `base`, `contract_digest`, `result`, and `attestation`.
pub fn compute_proof_digest(
    base: &BaseRef,
    contract_digest: &Sha256,
    result: &BaseRef,
    attestation: &ChainAttestation,
) -> Result<Sha256, CoordError> {
    ProofPreimage {
        base: base.clone(),
        contract: *contract_digest,
        result: result.clone(),
        attestation: attestation.clone(),
    }
    .digest()
}

/// Verify every invariant of `bundle` without reading files, DB, or env.
pub fn verify_chain(bundle: &ChainBundle) -> Result<ChainReceipt, Vec<ChainViolation>> {
    let mut violations = Vec::new();
    let mut contracts = BTreeMap::new();
    for parent in &bundle.parent_contracts {
        if let Ok(digest) = parent.digest() {
            contracts.insert(digest, parent);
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

    for edge in &bundle.splits {
        verify_split(edge, &contracts, &mut violations);
    }

    if !violations.is_empty() {
        return Err(violations);
    }

    let mut chain_bytes = Vec::new();
    chain_bytes.extend_from_slice(b"spawn-chain-v1\n");
    chain_bytes.extend_from_slice(bundle.anchor.commit.as_str().as_bytes());
    chain_bytes.push(b'\n');
    chain_bytes.extend_from_slice(bundle.anchor.snapshot.as_bytes());
    for link in bundle.links.iter() {
        chain_bytes.extend_from_slice(link.proof.as_bytes());
    }
    let last = &bundle.links[bundle.links.len() - 1];
    Ok(ChainReceipt {
        anchor: bundle.anchor.clone(),
        head: last.result.clone(),
        link_count: bundle.links.len(),
        chain_digest: Sha256::of(&chain_bytes),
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

    match link.contract.digest() {
        Ok(contract_digest) => {
            if link.handoff.contract != contract_digest {
                violations.push(ChainViolation::ContractDigestMismatch {
                    index,
                    expected: contract_digest,
                    actual: link.handoff.contract,
                });
            }
            match compute_proof_digest(
                &link.contract.base,
                &contract_digest,
                &link.result,
                &link.attestation,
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
        Err(error) => violations.push(ChainViolation::ContractEncoding {
            index,
            reason: error.to_string(),
        }),
    }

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

fn verify_attestation(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {
    match &link.attestation {
        ChainAttestation::Unverified => {
            violations.push(ChainViolation::MissingIndependentVerification { index });
        }
        ChainAttestation::Review { reviewer, .. } => {
            if reviewer.as_str() == link.producer.as_str() {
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

fn verify_split(
    edge: &SplitEdge,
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
    if edge
        .parent_depth
        .checked_add(1)
        .is_none_or(|next| next > MAX_FISSION_DEPTH)
    {
        violations.push(ChainViolation::DepthLimitExceeded {
            parent: edge.parent_contract,
            parent_depth: edge.parent_depth,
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

    for &(child_digest, child) in &resolved {
        if child.leases.is_empty() {
            violations.push(ChainViolation::EmptyChildScope {
                parent: edge.parent_contract,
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
                    parent: edge.parent_contract,
                    child: child_digest,
                    lease: lease.clone(),
                });
            }
        }
        for invariant in &parent.invariants {
            if !child.invariants.contains(invariant) {
                violations.push(ChainViolation::InvariantWeakened {
                    parent: edge.parent_contract,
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
                    parent: edge.parent_contract,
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
/// `*.test.ts*`, `test-*`, `rsi/scenarios/`, `#![cfg(test)]`), `#[cfg(test)]`
/// items in Rust sources, and line comments (`//` or `#`) are ignored.
pub fn find_test_env_in_production(path: &RepoPath, content: &str) -> Option<String> {
    if is_test_only_path(path) {
        return None;
    }
    let ext = std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("rs") {
        let prod = extract_rust_production_lines(content)?;
        return first_test_env_token(&prod);
    }
    let comment_prefix = match ext.as_deref() {
        Some("sh" | "py") => "#",
        Some("ts" | "tsx" | "js" | "mjs" | "go") => "//",
        _ => "",
    };
    let mut stripped = String::with_capacity(content.len());
    for line in content.lines() {
        let kept = if comment_prefix.is_empty() {
            line
        } else {
            strip_line_comment(line, comment_prefix)
        };
        stripped.push_str(kept);
        stripped.push('\n');
    }
    first_test_env_token(&stripped)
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

fn strip_line_comment<'a>(line: &'a str, marker: &str) -> &'a str {
    let bytes = line.as_bytes();
    let marker_bytes = marker.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut idx = 0;
    while idx < bytes.len() {
        let ch = bytes[idx];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            idx += 1;
            continue;
        }
        if bytes[idx..].starts_with(marker_bytes) {
            return &line[..idx];
        }
        if ch == b'"' || ch == b'\'' {
            quote = Some(ch);
        }
        idx += 1;
    }
    line
}

fn extract_rust_production_lines(content: &str) -> Option<String> {
    let mut out = String::with_capacity(content.len());
    let mut pending_cfg_test = false;
    let mut brace_depth: usize = 0;

    for raw_line in content.lines() {
        let line = strip_line_comment(raw_line, "//");
        if line.trim() == "#![cfg(test)]" {
            return None;
        }
        if brace_depth > 0 {
            advance_cfg_test_skip(line, &mut pending_cfg_test, &mut brace_depth);
            continue;
        }
        if pending_cfg_test {
            advance_cfg_test_skip(line, &mut pending_cfg_test, &mut brace_depth);
            continue;
        }
        if let Some(pos) = line.find("#[cfg(test)]") {
            out.push_str(&line[..pos]);
            out.push('\n');
            pending_cfg_test = true;
            advance_cfg_test_skip(
                &line[pos + "#[cfg(test)]".len()..],
                &mut pending_cfg_test,
                &mut brace_depth,
            );
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

fn advance_cfg_test_skip(fragment: &str, pending_cfg_test: &mut bool, brace_depth: &mut usize) {
    let mut in_string = false;
    let mut escaped = false;
    for ch in fragment.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                *brace_depth += 1;
                *pending_cfg_test = false;
            }
            '}' => {
                *brace_depth = brace_depth.saturating_sub(1);
                if *brace_depth == 0 {
                    *pending_cfg_test = false;
                }
            }
            ';' if *brace_depth == 0 => {
                *pending_cfg_test = false;
            }
            _ => {}
        }
    }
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
