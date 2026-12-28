//! Stateless, IO-free verification of a coordination chain (`verify-chain`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::contract::{Acceptance, BaseRef, ContractSplitRef, Invariant, TaskContract};
use super::digest::Sha256;
use super::env_hygiene::{
    find_test_env_in_production, is_documentation_path, is_pure_binary_asset,
};
use super::error::CoordError;
use super::fission::{MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, lease_subset_of};
use super::handoff::{HandoffPacket, Outcome};
use super::intent::{IntentViolation, verify_link_intent, verify_split_intent};
use super::lease::FileLockLease;
use super::path::RepoPath;
use super::protected::ProtectedList;
use super::text::{NonEmpty, Text};
use super::wire::{Canonical, digest_canonical, encode_canonical};
use crate::id::CommitId;

const MERKLE_CHANGES_DOMAIN: &[u8] = b"spawn-merkle-changes-v1\n";

/// Role of a principal identity attached to a [`ChainLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    /// Worker/agent identity that produced the candidate link.
    Producer,
    /// Independent reviewer identity on a `Review` attestation.
    Reviewer,
    /// Independent machine gate identity on a `Gate` attestation.
    Verifier,
}

/// Independent verification evidence attached to a [`ChainLink`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChainAttestation {
    /// Explicitly unverified; always refused by [`verify_chain`].
    Unverified {},
    /// Verified by an independent gate/scenario runner outside the producer.
    Gate {
        /// Trusted verifier identity (`canonical_principal` must differ from `producer`).
        verifier: Text<200>,
        /// Digest of the gate binary/harness that ran the check.
        verifier_digest: Sha256,
        /// Digest of the sealed gate log/verdict evidence.
        evidence_digest: Sha256,
        /// Unpadded base64url 64-byte Ed25519 signature over canonical [`AttestationStatement`].
        signature: Text<128>,
    },
    /// Verified by an independent reviewer (`Review`-only acceptance).
    Review {
        /// Reviewer identity; must be valid printable ASCII and differ canonically from `producer`.
        reviewer: Text<200>,
        /// Digest of the sealed review record/notes.
        evidence_digest: Sha256,
        /// Unpadded base64url 64-byte Ed25519 signature over canonical [`AttestationStatement`].
        signature: Text<128>,
    },
    /// Verified by both an independent machine gate and an independent human/model reviewer
    GateAndReview {
        /// Trusted machine gate verifier identity (`canonical_principal` must differ from `producer`).
        verifier: Text<200>,
        /// Digest of the gate script and scenarios that judged the candidate.
        verifier_digest: Sha256,
        /// Digest of the sealed `task.gated` record.
        gate_evidence_digest: Sha256,
        /// Unpadded base64url 64-byte Ed25519 signature over canonical [`AttestationStatement`].
        gate_signature: Text<128>,
        /// Independent reviewer identity (`canonical_principal` must differ from `producer`).
        reviewer: Text<200>,
        /// Digest of the sealed `task.reviewed` record.
        review_evidence_digest: Sha256,
        /// Unpadded base64url 64-byte Ed25519 signature over canonical [`ReviewAttestationStatement`].
        review_signature: Text<128>,
    },
}

/// File permission mode tracked in D6 Merkle tree diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileMode {
    /// Regular non-executable file (`100644`).
    Regular,
    /// Executable file (`100755`).
    Executable,
}

/// One changed path in a link's base-to-result Merkle tree diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
pub enum MerkleFileChange {
    /// File created in `result` (absent in contract `base`).
    Added {
        /// Repository-relative path created.
        path: RepoPath,
        /// Digest of the blob in `result`.
        result_blob: Sha256,
    },
    /// Regular/executable file modified between contract `base` and `result`.
    Modified {
        /// Repository-relative path modified.
        path: RepoPath,
        /// Digest of the blob in contract `base`.
        base_blob: Sha256,
        /// Digest of the blob in `result`.
        result_blob: Sha256,
    },
    /// File permission bit changed (`100644 <-> 100755`) with identical blob contents.
    ModeChanged {
        /// Repository-relative path whose mode bit changed.
        path: RepoPath,
        /// Blob digest shared by contract `base` and `result`.
        blob: Sha256,
        /// File mode at baseline.
        base_mode: FileMode,
        /// File mode at `result`.
        result_mode: FileMode,
    },
    /// File removed in `result` (present in contract `base`).
    Deleted {
        /// Repository-relative path deleted.
        path: RepoPath,
        /// Digest of the blob in contract `base`.
        base_blob: Sha256,
    },
}

impl MerkleFileChange {
    /// Repository-relative path affected by this Merkle change.
    pub fn path(&self) -> &RepoPath {
        match self {
            Self::Added { path, .. }
            | Self::Modified { path, .. }
            | Self::ModeChanged { path, .. }
            | Self::Deleted { path, .. } => path,
        }
    }
}

/// Provenance binding a D6 merge candidate back to contract `base`, `judged_base`, and worker `handoff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeCandidateBinding {
    /// D6 snapshot digest of contract `base`.
    pub base_snapshot: Sha256,
    /// Actual chain baseline (`commit` + D6 `snapshot`) on which the gate judged and landed `handoff`.
    pub judged_base: BaseRef,
    /// Worker checkpoint commit OID carried in `handoff.commit`.
    pub handoff_commit: CommitId,
    /// D6 snapshot digest matching `handoff.commit`.
    pub handoff_snapshot: Sha256,
    /// Parent D6 snapshots recorded on `result.snapshot` (must include both `judged_base` and `handoff`).
    pub result_parents: NonEmpty<Vec<Sha256>>,
}

/// Relationship between `handoff.commit`, `judged_base`, and the landed `result` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultMerge {
    /// `result.commit == handoff.commit` on top of `contract.base`; no merge or wave rebase intervened.
    Direct {},
    /// `result.commit == handoff.commit` judged/rebased atop an advanced chain head `judged_base`.
    Rebased {
        /// Actual chain baseline (`commit` + D6 `snapshot`) on which this candidate was judged.
        judged_base: BaseRef,
    },
    /// `result.commit != handoff.commit`; D6 merged `judged_base` and worker `handoff`.
    Merged(MergeCandidateBinding),
}

/// Kind-specific evidence bound inside [`AttestationStatement`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttestationKind {
    /// Machine gate verdict binding harness and gate-record digests.
    Gate {
        /// Digest of the gate harness/scenarios that judged the candidate.
        verifier_digest: Sha256,
        /// Digest of the sealed `task.gated` record.
        evidence_digest: Sha256,
    },
    /// Independent human/model review verdict binding the sealed `task.reviewed` digest.
    Review {
        /// Digest of the sealed `task.reviewed` record.
        evidence_digest: Sha256,
    },
}

/// Canonical statement signed by a gate verifier or independent reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationStatement {
    /// Canonical digest of the governing [`TaskContract`].
    pub contract: Sha256,
    /// Canonical digest of the sealed [`HandoffPacket`].
    pub handoff: Sha256,
    /// Producer identity bound under the verifier/reviewer signature to prevent post-sign mutation.
    pub producer: Text<200>,
    /// Resulting commit and D6 snapshot attested by this verdict.
    pub result: BaseRef,
    /// Relationship between `handoff.commit` and `result`.
    pub result_merge: ResultMerge,
    /// Contract acceptance criteria attested by this verdict.
    pub acceptance: NonEmpty<Vec<Acceptance>>,
    /// Canonical digest over `merkle_changes` via [`merkle_changes_digest`].
    pub merkle_changes_digest: Sha256,
    /// Canonical verifier or reviewer identity signing this statement.
    pub signer: Text<200>,
    /// Gate or Review evidence digest payload.
    pub kind: AttestationKind,
}

impl Canonical for AttestationStatement {}

/// Canonical `spawn-context-v1` bytes signed by a gate verifier or reviewer.
pub fn attestation_statement_bytes(
    statement: &AttestationStatement,
) -> Result<Vec<u8>, CoordError> {
    statement.encode()
}

/// Canonical statement signed by an independent reviewer over a worker handoff
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewAttestationStatement {
    /// Canonical digest of the governing [`TaskContract`].
    pub contract: Sha256,
    /// Canonical digest of the sealed [`HandoffPacket`].
    pub handoff: Sha256,
    /// Producer identity bound under the reviewer signature to prevent post-sign mutation.
    pub producer: Text<200>,
    /// Sealed worker handoff baseline (`handoff.commit` + `handoff_snapshot`).
    pub handoff_ref: BaseRef,
    /// Contract acceptance criteria attested by this reviewer.
    pub acceptance: NonEmpty<Vec<Acceptance>>,
    /// Canonical reviewer identity signing this statement.
    pub reviewer: Text<200>,
    /// Digest of the sealed `task.reviewed` record.
    pub evidence_digest: Sha256,
}

impl Canonical for ReviewAttestationStatement {}

/// Canonical `spawn-context-v1` bytes signed by an independent reviewer over a handoff.
pub fn review_attestation_statement_bytes(
    statement: &ReviewAttestationStatement,
) -> Result<Vec<u8>, CoordError> {
    statement.encode()
}

/// Canonical domain-separated SHA-256 digest over a slice of [`MerkleFileChange`]s.
pub fn merkle_changes_digest(changes: &[MerkleFileChange]) -> Sha256 {
    let mut preimage = Vec::with_capacity(MERKLE_CHANGES_DOMAIN.len() + changes.len() * 160);
    preimage.extend_from_slice(MERKLE_CHANGES_DOMAIN);
    serde_json::to_writer(&mut preimage, changes)
        .expect("merkle_changes serialize: deterministic fields without floats or maps");
    Sha256::of(&preimage)
}

/// Out-of-bundle public-key and verifier-digest trust anchors required by [`verify_chain`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrustPolicy {
    /// Trusted Ed25519 verifying keys for machine gate verifiers (`canonical_principal` keys).
    pub gate_keys: BTreeMap<String, [u8; 32]>,
    /// Approved `verifier_digest` values per machine gate verifier (`canonical_principal` keys).
    pub gate_verifier_digests: BTreeMap<String, BTreeSet<Sha256>>,
    /// Trusted Ed25519 verifying keys for independent reviewers (`canonical_principal` keys).
    pub review_keys: BTreeMap<String, [u8; 32]>,
    /// Known Ed25519 public keys for producers (`canonical_principal` keys) to block key-reuse self-review.
    pub producer_keys: BTreeMap<String, [u8; 32]>,
}

impl TrustPolicy {
    /// Register a trusted machine gate verifier public key under normalized `identity`.
    pub fn insert_gate_key(&mut self, identity: &str, pubkey: [u8; 32]) {
        self.gate_keys.insert(canonical_principal(identity), pubkey);
    }

    /// Register an approved gate harness/scenarios digest (`verifier_digest`) under normalized `identity`.
    pub fn insert_gate_verifier_digest(&mut self, identity: &str, verifier_digest: Sha256) {
        self.gate_verifier_digests
            .entry(canonical_principal(identity))
            .or_default()
            .insert(verifier_digest);
    }

    /// Register a trusted independent reviewer public key under normalized `identity`.
    pub fn insert_review_key(&mut self, identity: &str, pubkey: [u8; 32]) {
        self.review_keys
            .insert(canonical_principal(identity), pubkey);
    }

    /// Register a known producer public key under normalized `identity` for self-review prevention.
    pub fn insert_producer_key(&mut self, identity: &str, pubkey: [u8; 32]) {
        self.producer_keys
            .insert(canonical_principal(identity), pubkey);
    }

    pub(super) fn trusted_gate_key(&self, identity: &str, digest: &Sha256) -> Option<&[u8; 32]> {
        Self::lookup_key(&self.gate_keys, identity)
            .filter(|_| self.is_trusted_verifier_digest(identity, digest))
    }

    fn lookup_canonical<'a, T>(map: &'a BTreeMap<String, T>, identity: &str) -> Option<&'a T> {
        let canonical = canonical_principal(identity);
        map.get(&canonical).or_else(|| {
            map.iter()
                .find_map(|(k, v)| (canonical_principal(k) == canonical).then_some(v))
        })
    }

    fn lookup_key<'a>(map: &'a BTreeMap<String, [u8; 32]>, identity: &str) -> Option<&'a [u8; 32]> {
        Self::lookup_canonical(map, identity)
    }

    fn is_trusted_verifier_digest(&self, identity: &str, verifier_digest: &Sha256) -> bool {
        Self::lookup_canonical(&self.gate_verifier_digests, identity)
            .is_some_and(|digests| digests.contains(verifier_digest))
    }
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
    /// Binding from `handoff` to `result` (`Direct {}` or D6 `Merged(...)`).
    pub result_merge: ResultMerge,
    /// Producer identity (worker/agent/thread) that generated the candidate.
    pub producer: Text<200>,
    /// Independent signed verification attestation.
    pub attestation: ChainAttestation,
    /// Canonical `spawn-context-v1` digest computed by [`compute_proof_digest`].
    pub proof: Sha256,
    /// Base-to-result Merkle file changes verified against `handoff.touched`, leases, and sources.
    pub merkle_changes: Vec<MerkleFileChange>,
    /// Source snapshots for non-documentation `Added`/`Modified`/`ModeChanged` paths checked against `ADR-013`.
    #[serde(default)]
    pub touched_production_sources: Vec<ProductionSource>,
}

impl ChainLink {
    /// Baseline (`commit` + D6 `snapshot`) against which this link's `result` was judged and applied.
    pub fn judged_base(&self) -> &BaseRef {
        match &self.result_merge {
            ResultMerge::Direct {} => &self.contract.base,
            ResultMerge::Rebased { judged_base } => judged_base,
            ResultMerge::Merged(binding) => &binding.judged_base,
        }
    }
}

/// One recursive split edge connecting a parent contract to its child tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitEdge {
    /// Digest of the parent [`TaskContract`].
    pub parent_contract: Sha256,
    /// Recursion depth of `parent_contract` (`0` for root).
    pub parent_depth: u8,
    /// Parent contract's allocated integer budget units.
    pub parent_budget: u64,
    /// Digests of the child [`TaskContract`]s produced by this split.
    pub children: Vec<Sha256>,
    /// Integer budget units assigned 1-to-1 to each child in `children`.
    pub child_budgets: Vec<u64>,
}

/// Complete, self-contained chain input checked by [`verify_chain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainBundle {
    /// Judged base of link 0 (`links[0].judged_base()`), not necessarily its `contract.base`.
    pub anchor: BaseRef,
    /// Ordered sequence of executed links (`links[0].judged_base() == anchor`).
    pub links: NonEmpty<Vec<ChainLink>>,
    /// Non-leaf parent contracts referenced by [`SplitEdge`]s.
    #[serde(default)]
    pub parent_contracts: Vec<TaskContract>,
    /// Split edges to verify for fan-out, depth, budget, lease, graph, and invariant laws.
    #[serde(default)]
    pub splits: Vec<SplitEdge>,
    /// Protected repository paths that no link may touch.
    #[serde(default)]
    pub protected_paths: Vec<RepoPath>,
    /// Raw protected-list payloads keyed by `Invariant::ProtectedPathsUntouched { list }` digest.
    #[serde(default)]
    pub protected_lists: BTreeMap<Sha256, String>,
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
    /// Deterministic canonical digest binding anchor, link proofs, parents, splits, and protected rules.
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
        /// Actual base recorded in `links[0].judged_base()`.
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
    /// Link handoff outcome is not [`Outcome::Done`] and the link carries no
    /// independent gate verdict accepting the candidate bound to that handoff.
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
    /// Contract requires human/model `Review` acceptance without a valid review attestation.
    ReviewAcceptanceNotReviewed {
        /// Zero-based link index.
        index: usize,
    },
    /// Same commit OID maps to two conflicting D6 snapshot digests within the chain.
    SnapshotEquivocation {
        /// Zero-based link index where the conflicting snapshot was observed.
        index: usize,
        /// Head role carrying the conflicting snapshot (`contract_base`, `judged_base`, `result`, `handoff`).
        role: String,
        /// Commit OID claimed across multiple snapshots.
        commit: CommitId,
        /// First D6 snapshot digest observed for `commit`.
        first_snapshot: Sha256,
        /// Second conflicting D6 snapshot digest observed for `commit`.
        second_snapshot: Sha256,
    },
    /// Contract binds a parent `split_from`, but no matching `SplitEdge` proving the split is in the bundle.
    MissingSplitProof {
        /// Digest of the child contract naming `split_from`.
        contract: Sha256,
        /// Parent contract digest claimed by `split_from.parent_contract`.
        parent_contract: Sha256,
    },
    /// `SplitEdge` and child `TaskContract::split_from` disagree on parent, depth, or allocated budget.
    SplitParentRefMismatch {
        /// Parent contract digest.
        parent: Sha256,
        /// Child contract digest.
        child: Sha256,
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
    /// Attestation signer identity is not present in the out-of-bundle [`TrustPolicy`].
    UntrustedAttestationSigner {
        /// Zero-based link index.
        index: usize,
        /// Signer role (`Verifier` or `Reviewer`).
        role: PrincipalRole,
        /// Untrusted signer identity.
        identity: Text<200>,
    },
    /// Gate attestation carries a `verifier_digest` not allowlisted for that verifier in [`TrustPolicy`].
    UntrustedVerifierDigest {
        /// Zero-based link index.
        index: usize,
        /// Gate verifier identity.
        verifier: Text<200>,
        /// Unapproved `verifier_digest` carried in the gate attestation.
        verifier_digest: Sha256,
    },
    /// Attestation Ed25519 signature encoding or cryptographic verification failed.
    InvalidAttestationSignature {
        /// Zero-based link index.
        index: usize,
        /// Signer role (`Verifier` or `Reviewer`).
        role: PrincipalRole,
        /// Signer identity whose signature failed.
        identity: Text<200>,
    },
    /// Link D6 merge provenance is missing, illegal for review, or inconsistent with `base`/`handoff`/`result`.
    InvalidMergeBinding {
        /// Zero-based link index.
        index: usize,
        /// Exact merge-binding violation description.
        reason: String,
    },
    /// Same repository path appears twice in `merkle_changes`.
    DuplicateMerkleChange {
        /// Zero-based link index.
        index: usize,
        /// Duplicated path.
        path: RepoPath,
    },
    /// Link's `merkle_changes` disagree with `handoff.touched` or record a no-op change.
    MerkleDiffMismatch {
        /// Zero-based link index.
        index: usize,
        /// Mismatched path.
        path: RepoPath,
    },
    /// Same repository path appears twice in `touched_production_sources`.
    DuplicateProductionSource {
        /// Zero-based link index.
        index: usize,
        /// Duplicated path.
        path: RepoPath,
    },
    /// Changed non-documentation `Added`/`Modified` file has no result-tree source snapshot.
    MissingProductionSource {
        /// Zero-based link index.
        index: usize,
        /// Missing production file path.
        path: RepoPath,
    },
    /// Link supplies a `ProductionSource` for a deleted or untouched path.
    UnexpectedProductionSource {
        /// Zero-based link index.
        index: usize,
        /// Unexpected path in `touched_production_sources`.
        path: RepoPath,
    },
    /// Supplied `ProductionSource` bytes do not match `merkle_changes` `result_blob` SHA-256.
    SourceBlobDigestMismatch {
        /// Zero-based link index.
        index: usize,
        /// Mismatched file path.
        path: RepoPath,
        /// Blob digest recorded in `merkle_changes`.
        expected: Sha256,
        /// Actual SHA-256 digest of supplied source content.
        actual: Sha256,
    },
    /// Contract names `Invariant::ProtectedPathsUntouched { list }`, absent from `bundle.protected_lists`.
    MissingProtectedList {
        /// Zero-based link index.
        index: usize,
        /// Missing protected-list digest.
        list: Sha256,
    },
    /// Supplied raw bytes in `bundle.protected_lists` do not hash to `list`.
    ProtectedListDigestMismatch {
        /// Zero-based link index.
        index: usize,
        /// Expected digest named by the contract.
        list: Sha256,
        /// Actual SHA-256 of supplied protected-list text.
        actual: Sha256,
    },
    /// Supplied `protected_lists` payload is malformed (e.g., invalid UTF-8 rules).
    InvalidProtectedList {
        /// Zero-based link index.
        index: usize,
        /// Protected-list digest.
        list: Sha256,
        /// Parser refusal reason.
        reason: String,
    },
    /// Split edge `child_budgets` length differs from `children` length.
    SplitBudgetCountMismatch {
        /// Parent contract digest.
        parent: Sha256,
        /// Number of declared children.
        children: usize,
        /// Number of declared child budget entries.
        budgets: usize,
    },
    /// Child in a split edge was allocated a zero budget.
    SplitBudgetZero {
        /// Parent contract digest.
        parent: Sha256,
        /// Child contract digest assigned zero budget.
        child: Sha256,
    },
    /// Sum of `child_budgets` overflows or exceeds `parent_budget`.
    SplitBudgetExceeded {
        /// Parent contract digest.
        parent: Sha256,
        /// Parent's declared integer budget cap.
        parent_budget: u64,
    },
    /// Multi-level child split claims more `parent_budget` than its ancestor allocated to it.
    SplitBudgetParentMismatch {
        /// Intermediate parent contract digest.
        parent: Sha256,
        /// `parent_budget` declared on the child split edge.
        declared_budget: u64,
        /// Maximum budget allocated to this contract by its ancestor split edge.
        allocated_budget: u64,
    },
    /// Contract `intent` specification or witness-to-acceptance anchoring failed.
    IntentViolation {
        /// Zero-based link index.
        index: usize,
        /// Underlying intent violation.
        violation: IntentViolation,
    },
    /// Parent-to-child split violated intent refinement laws.
    SplitIntentViolation {
        /// Parent contract digest.
        parent: Sha256,
        /// Underlying intent refinement violation.
        violation: IntentViolation,
    },
}

/// Borrowed inputs hashed into [`ChainLink::proof`] by [`compute_proof_digest`].
#[derive(Debug, Clone, Copy)]
pub struct ProofInputs<'a> {
    /// Canonical digest of `contract`.
    pub contract: &'a Sha256,
    /// Canonical digest of `handoff`.
    pub handoff: &'a Sha256,
    /// Resulting commit and D6 snapshot (`ChainLink::result`).
    pub result: &'a BaseRef,
    /// Direct or merged handoff-to-result binding (`ChainLink::result_merge`).
    pub result_merge: &'a ResultMerge,
    /// Producer identity (`ChainLink::producer`).
    pub producer: &'a Text<200>,
    /// Independent attestation (`ChainLink::attestation`).
    pub attestation: &'a ChainAttestation,
    /// Merkle tree diff (`ChainLink::merkle_changes`).
    pub merkle_changes: &'a [MerkleFileChange],
    /// Non-documentation result-tree source snapshots (`ChainLink::touched_production_sources`).
    pub sources: &'a [ProductionSource],
}

#[derive(Serialize)]
struct SourceDigest<'a> {
    path: &'a RepoPath,
    sha256: Sha256,
}

#[derive(Serialize)]
struct ProofPreimage<'a> {
    contract: Sha256,
    handoff: Sha256,
    result: &'a BaseRef,
    result_merge: &'a ResultMerge,
    producer: &'a Text<200>,
    attestation: &'a ChainAttestation,
    merkle_changes_digest: Sha256,
    sources: &'a [SourceDigest<'a>],
}

#[derive(Serialize)]
struct ChainDigestPreimage<'a> {
    anchor: &'a BaseRef,
    link_proofs: Vec<Sha256>,
    parent_contracts: Vec<Sha256>,
    splits: &'a [SplitEdge],
    protected_paths: &'a [RepoPath],
    protected_lists: Vec<Sha256>,
}

#[derive(Serialize)]
struct AttestationStatementRef<'a> {
    contract: Sha256,
    handoff: Sha256,
    producer: &'a Text<200>,
    result: &'a BaseRef,
    result_merge: &'a ResultMerge,
    acceptance: &'a NonEmpty<Vec<Acceptance>>,
    merkle_changes_digest: Sha256,
    signer: &'a Text<200>,
    kind: AttestationKind,
}

#[derive(Serialize)]
struct ReviewAttestationStatementRef<'a> {
    contract: Sha256,
    handoff: Sha256,
    producer: &'a Text<200>,
    handoff_ref: &'a BaseRef,
    acceptance: &'a NonEmpty<Vec<Acceptance>>,
    reviewer: &'a Text<200>,
    evidence_digest: Sha256,
}

fn compute_proof_digest_precomputed(
    contract: Sha256,
    handoff: Sha256,
    link: &ChainLink,
    merkle_digest: Sha256,
    sources: &[SourceDigest<'_>],
) -> Result<Sha256, CoordError> {
    digest_canonical(&ProofPreimage {
        contract,
        handoff,
        result: &link.result,
        result_merge: &link.result_merge,
        producer: &link.producer,
        attestation: &link.attestation,
        merkle_changes_digest: merkle_digest,
        sources,
    })
}

/// Compute the deterministic `spawn-context-v1` proof digest binding a link's
pub fn compute_proof_digest(input: &ProofInputs<'_>) -> Result<Sha256, CoordError> {
    let sources: Vec<SourceDigest<'_>> = input
        .sources
        .iter()
        .map(|source| SourceDigest {
            path: &source.path,
            sha256: Sha256::of(source.content.as_bytes()),
        })
        .collect();
    digest_canonical(&ProofPreimage {
        contract: *input.contract,
        handoff: *input.handoff,
        result: input.result,
        result_merge: input.result_merge,
        producer: input.producer,
        attestation: input.attestation,
        merkle_changes_digest: merkle_changes_digest(input.merkle_changes),
        sources: &sources,
    })
}

enum PreparedProtectedList {
    Valid(ProtectedList),
    DigestMismatch(Sha256),
    Invalid(String),
}

struct ChainVerifyCtx<'a, F> {
    bundle: &'a ChainBundle,
    trust: &'a TrustPolicy,
    verify_ed25519: &'a F,
    protected_cache: BTreeMap<Sha256, PreparedProtectedList>,
}

/// Verify every invariant of `bundle` against out-of-bundle `trust` anchors
pub fn verify_chain<F>(
    bundle: &ChainBundle,
    trust: &TrustPolicy,
    verify_ed25519: F,
) -> Result<ChainReceipt, Vec<ChainViolation>>
where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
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
    let mut link_contract_digests = Vec::with_capacity(bundle.links.len());
    for link in bundle.links.iter() {
        let digest = link.contract.digest();
        if let Ok(d) = digest {
            contracts.insert(d, &link.contract);
        }
        link_contract_digests.push(digest);
    }

    let mut ctx = ChainVerifyCtx {
        bundle,
        trust,
        verify_ed25519: &verify_ed25519,
        protected_cache: BTreeMap::new(),
    };
    let mut seen_heads = BTreeMap::new();
    seen_heads.insert(
        bundle.anchor.commit.as_str().to_owned(),
        bundle.anchor.snapshot,
    );
    for (index, (link, contract_digest)) in
        bundle.links.iter().zip(link_contract_digests).enumerate()
    {
        let continuity = LinkContinuity {
            prev_result: index.checked_sub(1).map(|prev| &bundle.links[prev].result),
            seen_heads: &seen_heads,
        };
        verify_link(
            &mut ctx,
            index,
            link,
            contract_digest,
            &continuity,
            &mut violations,
        );
        record_link_heads(index, link, &mut seen_heads, &mut violations);
    }

    verify_all_splits(&bundle.splits, &contracts, &mut violations);

    if !violations.is_empty() {
        return Err(violations);
    }

    let chain_digest = digest_canonical(&ChainDigestPreimage {
        anchor: &bundle.anchor,
        link_proofs: bundle.links.iter().map(|link| link.proof).collect(),
        parent_contracts: parent_digests,
        splits: &bundle.splits,
        protected_paths: &bundle.protected_paths,
        protected_lists: bundle.protected_lists.keys().copied().collect(),
    })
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

fn check_head_snapshot(
    index: usize,
    role: &str,
    base: &BaseRef,
    seen_heads: &BTreeMap<String, Sha256>,
    violations: &mut Vec<ChainViolation>,
) {
    if let Some(&first_snapshot) = seen_heads.get(base.commit.as_str())
        && first_snapshot != base.snapshot
    {
        violations.push(ChainViolation::SnapshotEquivocation {
            index,
            role: role.to_owned(),
            commit: base.commit.clone(),
            first_snapshot,
            second_snapshot: base.snapshot,
        });
    }
}

fn record_head_snapshot(
    index: usize,
    role: &str,
    base: &BaseRef,
    seen_heads: &mut BTreeMap<String, Sha256>,
    violations: &mut Vec<ChainViolation>,
) {
    check_head_snapshot(index, role, base, seen_heads, violations);
    seen_heads
        .entry(base.commit.as_str().to_owned())
        .or_insert(base.snapshot);
}

fn record_link_heads(
    index: usize,
    link: &ChainLink,
    seen_heads: &mut BTreeMap<String, Sha256>,
    violations: &mut Vec<ChainViolation>,
) {
    if index == 0 {
        seen_heads
            .entry(link.contract.base.commit.as_str().to_owned())
            .or_insert(link.contract.base.snapshot);
    }
    record_head_snapshot(index, "result", &link.result, seen_heads, violations);
    if let ResultMerge::Merged(binding) = &link.result_merge {
        let handoff_ref = BaseRef {
            commit: binding.handoff_commit.clone(),
            snapshot: binding.handoff_snapshot,
        };
        record_head_snapshot(index, "handoff", &handoff_ref, seen_heads, violations);
    }
}

struct LinkContinuity<'a> {
    prev_result: Option<&'a BaseRef>,
    seen_heads: &'a BTreeMap<String, Sha256>,
}

fn verify_link<F>(
    ctx: &mut ChainVerifyCtx<'_, F>,
    index: usize,
    link: &ChainLink,
    contract_digest: Result<Sha256, CoordError>,
    continuity: &LinkContinuity<'_>,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    verify_link_continuity(index, link, &ctx.bundle.anchor, continuity, violations);
    verify_merge_binding(index, link, violations);

    let merkle_map = verify_merkle_and_protected(
        index,
        link,
        &ctx.bundle.protected_paths,
        &ctx.bundle.protected_lists,
        &mut ctx.protected_cache,
        violations,
    );
    let source_digests = verify_production_sources(index, link, &merkle_map, violations);
    let merkle_digest = merkle_changes_digest(&link.merkle_changes);

    let digests = verify_link_digests(
        index,
        link,
        contract_digest,
        merkle_digest,
        &source_digests,
        violations,
    );
    verify_attestation(
        &AttestationCtx {
            index,
            link,
            digests,
            merkle_digest,
            trust: ctx.trust,
            verify_ed25519: ctx.verify_ed25519,
        },
        violations,
    );
    verify_link_intent(index, &link.contract, &link.producer, violations);
}

fn verify_link_continuity(
    index: usize,
    link: &ChainLink,
    anchor: &BaseRef,
    continuity: &LinkContinuity<'_>,
    violations: &mut Vec<ChainViolation>,
) {
    check_head_snapshot(
        index,
        "contract_base",
        &link.contract.base,
        continuity.seen_heads,
        violations,
    );
    if link.judged_base() != &link.contract.base {
        check_head_snapshot(
            index,
            "judged_base",
            link.judged_base(),
            continuity.seen_heads,
            violations,
        );
    }
    match continuity.prev_result {
        None => {
            if link.judged_base() != anchor {
                violations.push(ChainViolation::AnchorMismatch {
                    expected: anchor.clone(),
                    actual: link.judged_base().clone(),
                });
            }
            if link.contract.base != *anchor && !is_gate_attestation(&link.attestation) {
                violations.push(ChainViolation::InvalidMergeBinding {
                    index,
                    reason: "link 0 advanced judged_base requires a Gate attestation".into(),
                });
            }
        }
        Some(expected_base) => {
            let actual_base = if link.judged_base() != expected_base {
                Some(link.judged_base().clone())
            } else if continuity
                .seen_heads
                .get(link.contract.base.commit.as_str())
                != Some(&link.contract.base.snapshot)
            {
                Some(link.contract.base.clone())
            } else {
                None
            };
            if let Some(actual_base) = actual_base {
                violations.push(ChainViolation::BrokenChainLink {
                    index,
                    expected_base: expected_base.clone(),
                    actual_base,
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
    // The worker's sealed outcome is its own account of the turn. A `blocked`
    // seal can be conservative (e.g. a `Lease` blocker naming paths the turn
    // never touched and did not need); the independent gate's accepted verdict
    // is the contract's authoritative acceptance and signs a statement over the
    // exact handoff digest, outcome included. When such a gate attestation is
    // present, the outcome label alone must not refuse the link. The
    // attestation's signature, signer trust, and verifier digest are checked
    // separately below and still fail closed, so a forged or untrusted gate
    // cannot use this exemption. Without a gate verdict the worker's `done`
    // claim remains mandatory.
    if link.handoff.outcome != (Outcome::Done {}) && !is_gate_attestation(&link.attestation) {
        violations.push(ChainViolation::LinkNotDone { index });
    }
}

fn is_gate_attestation(att: &ChainAttestation) -> bool {
    matches!(
        att,
        ChainAttestation::Gate { .. } | ChainAttestation::GateAndReview { .. }
    )
}

fn verify_merge_binding(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {
    let invalid = |v: &mut Vec<ChainViolation>, cond: bool, reason: &str| {
        if cond {
            v.push(ChainViolation::InvalidMergeBinding {
                index,
                reason: reason.into(),
            });
        }
    };
    match &link.result_merge {
        ResultMerge::Direct {} | ResultMerge::Rebased { .. } => {
            if link.handoff.commit != link.result.commit {
                violations.push(ChainViolation::ResultCommitMismatch {
                    index,
                    handoff_commit: link.handoff.commit.clone(),
                    result_commit: link.result.commit.clone(),
                });
            }
            invalid(
                violations,
                matches!(&link.result_merge, ResultMerge::Rebased { judged_base } if judged_base == &link.contract.base),
                "rebased result binding requires judged_base distinct from contract.base",
            );
        }
        ResultMerge::Merged(b) => {
            invalid(
                violations,
                !is_gate_attestation(&link.attestation),
                "merge candidate binding is valid only on a Gate attestation",
            );
            invalid(
                violations,
                link.handoff.commit == link.result.commit,
                "merged result binding must differ from handoff commit",
            );
            invalid(
                violations,
                b.base_snapshot != link.contract.base.snapshot,
                "merge binding base_snapshot differs from contract.base.snapshot",
            );
            invalid(
                violations,
                b.handoff_commit != link.handoff.commit,
                "merge binding handoff_commit differs from handoff.commit",
            );
            invalid(
                violations,
                !b.result_parents.contains(&b.judged_base.snapshot)
                    || !b.result_parents.contains(&b.handoff_snapshot),
                "merge binding result_parents must include both judged_base.snapshot and handoff_snapshot",
            );
        }
    }
}

fn prepare_protected_list(expected: Sha256, raw: &str) -> PreparedProtectedList {
    let actual = Sha256::of(raw.as_bytes());
    if actual != expected {
        return PreparedProtectedList::DigestMismatch(actual);
    }
    match ProtectedList::parse(raw.as_bytes()) {
        Ok(pl) => PreparedProtectedList::Valid(pl),
        Err(reason) => PreparedProtectedList::Invalid(reason),
    }
}

fn collect_protected_list_keys(
    index: usize,
    link: &ChainLink,
    protected_lists: &BTreeMap<Sha256, String>,
    protected_cache: &mut BTreeMap<Sha256, PreparedProtectedList>,
    violations: &mut Vec<ChainViolation>,
) -> Vec<Sha256> {
    let mut valid_keys = Vec::new();
    for invariant in &link.contract.invariants {
        let Invariant::ProtectedPathsUntouched { list } = invariant else {
            continue;
        };
        let Some(raw) = protected_lists.get(list) else {
            violations.push(ChainViolation::MissingProtectedList { index, list: *list });
            continue;
        };
        let prepared = protected_cache
            .entry(*list)
            .or_insert_with(|| prepare_protected_list(*list, raw));
        match prepared {
            PreparedProtectedList::Valid(_) => valid_keys.push(*list),
            PreparedProtectedList::DigestMismatch(actual) => {
                violations.push(ChainViolation::ProtectedListDigestMismatch {
                    index,
                    list: *list,
                    actual: *actual,
                });
            }
            PreparedProtectedList::Invalid(reason) => {
                violations.push(ChainViolation::InvalidProtectedList {
                    index,
                    list: *list,
                    reason: reason.clone(),
                });
            }
        }
    }
    valid_keys
}

fn verify_merkle_and_protected<'a>(
    index: usize,
    link: &'a ChainLink,
    protected_paths: &[RepoPath],
    protected_lists: &BTreeMap<Sha256, String>,
    protected_cache: &mut BTreeMap<Sha256, PreparedProtectedList>,
    violations: &mut Vec<ChainViolation>,
) -> BTreeMap<&'a RepoPath, &'a MerkleFileChange> {
    if link.contract.leases.is_empty() {
        violations.push(ChainViolation::EmptyScope { index });
    }
    let valid_list_keys =
        collect_protected_list_keys(index, link, protected_lists, protected_cache, violations);
    let parsed_lists: Vec<&ProtectedList> = valid_list_keys
        .iter()
        .filter_map(|k| match protected_cache.get(k) {
            Some(PreparedProtectedList::Valid(pl)) => Some(pl),
            _ => None,
        })
        .collect();
    let mut by_path = BTreeMap::new();
    for change in &link.merkle_changes {
        let path = change.path();
        if by_path.insert(path, change).is_some() {
            violations.push(ChainViolation::DuplicateMerkleChange {
                index,
                path: path.clone(),
            });
            continue;
        }
        let noop_change = match change {
            MerkleFileChange::Modified {
                base_blob,
                result_blob,
                ..
            } => base_blob == result_blob,
            MerkleFileChange::ModeChanged {
                base_mode,
                result_mode,
                ..
            } => base_mode == result_mode,
            _ => false,
        };
        if noop_change {
            violations.push(ChainViolation::MerkleDiffMismatch {
                index,
                path: path.clone(),
            });
        }
        check_path_scope_and_protection(
            index,
            path,
            link,
            protected_paths,
            &parsed_lists,
            violations,
        );
    }
    let touched_set: BTreeSet<&RepoPath> = link.handoff.touched.iter().collect();
    for path in link
        .handoff
        .touched
        .iter()
        .filter(|p| !by_path.contains_key(*p))
        .chain(by_path.keys().copied().filter(|p| !touched_set.contains(p)))
    {
        violations.push(ChainViolation::MerkleDiffMismatch {
            index,
            path: path.clone(),
        });
    }
    by_path
}

fn check_path_scope_and_protection(
    index: usize,
    path: &RepoPath,
    link: &ChainLink,
    protected_paths: &[RepoPath],
    parsed_lists: &[&ProtectedList],
    violations: &mut Vec<ChainViolation>,
) {
    if !link
        .contract
        .leases
        .iter()
        .any(|lease| lease.path.covers(path))
    {
        violations.push(ChainViolation::TouchedOutsideScope {
            index,
            path: path.clone(),
        });
    }
    let list_protected = parsed_lists.iter().any(|pl| pl.protects(path.as_str()));
    if list_protected
        || protected_paths
            .iter()
            .any(|protected| path.is_within(protected))
    {
        violations.push(ChainViolation::ProtectedPathTouched {
            index,
            path: path.clone(),
        });
    }
}

fn verify_production_sources<'a>(
    index: usize,
    link: &'a ChainLink,
    merkle_map: &BTreeMap<&RepoPath, &MerkleFileChange>,
    violations: &mut Vec<ChainViolation>,
) -> Vec<SourceDigest<'a>> {
    let mut source_digests = Vec::with_capacity(link.touched_production_sources.len());
    let mut by_path: BTreeMap<&RepoPath, (&str, Sha256)> = BTreeMap::new();
    for source in &link.touched_production_sources {
        let sha256 = Sha256::of(source.content.as_bytes());
        source_digests.push(SourceDigest {
            path: &source.path,
            sha256,
        });
        if by_path
            .insert(&source.path, (source.content.as_str(), sha256))
            .is_some()
        {
            violations.push(ChainViolation::DuplicateProductionSource {
                index,
                path: source.path.clone(),
            });
        }
    }
    for (path, (content, _)) in &by_path {
        if !matches!(
            merkle_map.get(path),
            Some(
                MerkleFileChange::Added { .. }
                    | MerkleFileChange::Modified { .. }
                    | MerkleFileChange::ModeChanged { .. }
            )
        ) {
            violations.push(ChainViolation::UnexpectedProductionSource {
                index,
                path: (*path).clone(),
            });
        }
        if let Some(variable) = find_test_env_in_production(path, content) {
            violations.push(ChainViolation::TestEnvInProduction {
                index,
                path: (*path).clone(),
                variable,
            });
        }
    }
    for (&path, &change) in merkle_map {
        let result_blob = match change {
            MerkleFileChange::Added { result_blob, .. }
            | MerkleFileChange::Modified { result_blob, .. }
            | MerkleFileChange::ModeChanged {
                blob: result_blob, ..
            } => result_blob,
            MerkleFileChange::Deleted { .. } => continue,
        };
        if let Some(&(_, actual)) = by_path.get(path) {
            if actual != *result_blob {
                violations.push(ChainViolation::SourceBlobDigestMismatch {
                    index,
                    path: path.clone(),
                    expected: *result_blob,
                    actual,
                });
            }
        } else if !is_documentation_path(path) && !is_pure_binary_asset(path) {
            violations.push(ChainViolation::MissingProductionSource {
                index,
                path: path.clone(),
            });
        }
    }
    source_digests
}

fn verify_link_digests(
    index: usize,
    link: &ChainLink,
    contract_digest: Result<Sha256, CoordError>,
    merkle_digest: Sha256,
    source_digests: &[SourceDigest<'_>],
    violations: &mut Vec<ChainViolation>,
) -> Option<(Sha256, Sha256)> {
    let contract_digest = match contract_digest {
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
        match compute_proof_digest_precomputed(
            contract_digest,
            handoff_digest,
            link,
            merkle_digest,
            source_digests,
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
    contract_digest.zip(handoff_digest)
}

fn is_valid_principal_identity(raw: &str) -> bool {
    !raw.is_empty() && raw == raw.trim() && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

fn is_ignorable_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFF}' | '\u{E0000}'..='\u{E01EF}'
    )
}

pub(super) fn canonical_principal(raw: &str) -> String {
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

struct AttestationCtx<'a, F> {
    index: usize,
    link: &'a ChainLink,
    digests: Option<(Sha256, Sha256)>,
    merkle_digest: Sha256,
    trust: &'a TrustPolicy,
    verify_ed25519: &'a F,
}

impl<F: Fn(&[u8; 32], &[u8], &[u8]) -> bool> AttestationCtx<'_, F> {
    fn verify_signed(
        &self,
        role: PrincipalRole,
        signer: &Text<200>,
        signature: &Text<128>,
        violations: &mut Vec<ChainViolation>,
        cap_msg: &str,
        encode: impl FnOnce(Sha256, Sha256) -> Result<Vec<u8>, CoordError>,
    ) {
        let Some((signer_pk, sig_bytes)) = verify_signer_and_decode_sig(
            self.index,
            &self.link.producer,
            role,
            signer,
            signature,
            self.trust,
            violations,
        ) else {
            return;
        };
        let Some((contract, handoff)) = self.digests else {
            return;
        };
        let Ok(message) = encode(contract, handoff) else {
            violations.push(ChainViolation::ProofEncoding {
                index: self.index,
                reason: cap_msg.to_string(),
            });
            return;
        };
        if !(self.verify_ed25519)(signer_pk, &message, &sig_bytes) {
            violations.push(ChainViolation::InvalidAttestationSignature {
                index: self.index,
                role,
                identity: signer.clone(),
            });
        }
    }

    fn verify_statement(
        &self,
        role: PrincipalRole,
        signer: &Text<200>,
        signature: &Text<128>,
        kind: AttestationKind,
        violations: &mut Vec<ChainViolation>,
    ) {
        if let AttestationKind::Gate {
            verifier_digest, ..
        } = &kind
            && !self
                .trust
                .is_trusted_verifier_digest(signer.as_str(), verifier_digest)
        {
            violations.push(ChainViolation::UntrustedVerifierDigest {
                index: self.index,
                verifier: signer.clone(),
                verifier_digest: *verifier_digest,
            });
        }
        self.verify_signed(
            role,
            signer,
            signature,
            violations,
            "attestation statement exceeds canonical cap",
            |contract, handoff| {
                encode_canonical(&AttestationStatementRef {
                    contract,
                    handoff,
                    producer: &self.link.producer,
                    result: &self.link.result,
                    result_merge: &self.link.result_merge,
                    acceptance: &self.link.contract.acceptance,
                    merkle_changes_digest: self.merkle_digest,
                    signer,
                    kind,
                })
            },
        );
    }

    fn verify_review_handoff(
        &self,
        reviewer: &Text<200>,
        evidence_digest: Sha256,
        signature: &Text<128>,
        violations: &mut Vec<ChainViolation>,
    ) {
        let merged_handoff_ref;
        let handoff_ref = match &self.link.result_merge {
            ResultMerge::Merged(binding) => {
                merged_handoff_ref = BaseRef {
                    commit: binding.handoff_commit.clone(),
                    snapshot: binding.handoff_snapshot,
                };
                &merged_handoff_ref
            }
            ResultMerge::Direct {} | ResultMerge::Rebased { .. } => &self.link.result,
        };
        self.verify_signed(
            PrincipalRole::Reviewer,
            reviewer,
            signature,
            violations,
            "review attestation statement exceeds canonical cap",
            |contract, handoff| {
                encode_canonical(&ReviewAttestationStatementRef {
                    contract,
                    handoff,
                    producer: &self.link.producer,
                    handoff_ref,
                    acceptance: &self.link.contract.acceptance,
                    reviewer,
                    evidence_digest,
                })
            },
        );
    }
}

fn verify_attestation<F>(ctx: &AttestationCtx<'_, F>, violations: &mut Vec<ChainViolation>)
where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    let index = ctx.index;
    let link = ctx.link;
    if !is_valid_principal_identity(link.producer.as_str()) {
        violations.push(ChainViolation::InvalidPrincipalIdentity {
            index,
            role: PrincipalRole::Producer,
            identity: link.producer.clone(),
        });
    }
    let has_machine = link
        .contract
        .acceptance
        .iter()
        .any(|item| !matches!(item, Acceptance::Review {}));
    let has_review = link
        .contract
        .acceptance
        .iter()
        .any(|item| matches!(item, Acceptance::Review {}));
    match &link.attestation {
        ChainAttestation::Unverified {} => {
            violations.push(ChainViolation::MissingIndependentVerification { index });
        }
        ChainAttestation::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        } => {
            if has_review {
                violations.push(ChainViolation::ReviewAcceptanceNotReviewed { index });
            }
            ctx.verify_statement(
                PrincipalRole::Verifier,
                verifier,
                signature,
                AttestationKind::Gate {
                    verifier_digest: *verifier_digest,
                    evidence_digest: *evidence_digest,
                },
                violations,
            );
        }
        ChainAttestation::Review {
            reviewer,
            evidence_digest,
            signature,
        } => {
            if has_machine {
                violations.push(ChainViolation::MachineAcceptanceNotGated { index });
            }
            ctx.verify_statement(
                PrincipalRole::Reviewer,
                reviewer,
                signature,
                AttestationKind::Review {
                    evidence_digest: *evidence_digest,
                },
                violations,
            );
        }
        ChainAttestation::GateAndReview {
            verifier,
            verifier_digest,
            gate_evidence_digest,
            gate_signature,
            reviewer,
            review_evidence_digest,
            review_signature,
        } => {
            ctx.verify_statement(
                PrincipalRole::Verifier,
                verifier,
                gate_signature,
                AttestationKind::Gate {
                    verifier_digest: *verifier_digest,
                    evidence_digest: *gate_evidence_digest,
                },
                violations,
            );
            ctx.verify_review_handoff(
                reviewer,
                *review_evidence_digest,
                review_signature,
                violations,
            );
        }
    }
}

fn verify_signer_and_decode_sig<'a>(
    index: usize,
    producer: &Text<200>,
    role: PrincipalRole,
    signer: &Text<200>,
    signature: &Text<128>,
    trust: &'a TrustPolicy,
    violations: &mut Vec<ChainViolation>,
) -> Option<(&'a [u8; 32], [u8; 64])> {
    if !is_valid_principal_identity(signer.as_str()) {
        violations.push(ChainViolation::InvalidPrincipalIdentity {
            index,
            role,
            identity: signer.clone(),
        });
    }
    if canonical_principal(signer.as_str()) == canonical_principal(producer.as_str()) {
        violations.push(ChainViolation::SelfVerification {
            index,
            producer: producer.clone(),
        });
    }
    let trusted_map = match role {
        PrincipalRole::Verifier => &trust.gate_keys,
        PrincipalRole::Reviewer => &trust.review_keys,
        PrincipalRole::Producer => &trust.producer_keys,
    };
    let Some(signer_pk) = TrustPolicy::lookup_key(trusted_map, signer.as_str()) else {
        violations.push(ChainViolation::UntrustedAttestationSigner {
            index,
            role,
            identity: signer.clone(),
        });
        return None;
    };
    if let Some(producer_pk) = TrustPolicy::lookup_key(&trust.producer_keys, producer.as_str())
        && producer_pk == signer_pk
    {
        violations.push(ChainViolation::SelfVerification {
            index,
            producer: producer.clone(),
        });
        return None;
    }
    let Some(sig_bytes) = decode_b64u_64(signature.as_str()) else {
        violations.push(ChainViolation::InvalidAttestationSignature {
            index,
            role,
            identity: signer.clone(),
        });
        return None;
    };
    Some((signer_pk, sig_bytes))
}

fn b64u_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

pub(super) fn decode_b64u_64(raw: &str) -> Option<[u8; 64]> {
    let bytes = raw.as_bytes();
    if bytes.len() != 86 {
        return None;
    }
    let mut vals = [0u8; 86];
    for (idx, &ch) in bytes.iter().enumerate() {
        vals[idx] = b64u_val(ch)?;
    }
    if vals[85] & 0x0f != 0 {
        return None;
    }
    let mut out = [0u8; 64];
    for group in 0..21 {
        let base = group * 4;
        let v0 = vals[base];
        let v1 = vals[base + 1];
        let v2 = vals[base + 2];
        let v3 = vals[base + 3];
        out[group * 3] = (v0 << 2) | (v1 >> 4);
        out[group * 3 + 1] = (v1 << 4) | (v2 >> 2);
        out[group * 3 + 2] = (v2 << 6) | v3;
    }
    out[63] = (vals[84] << 2) | (vals[85] >> 4);
    Some(out)
}

fn contract_matches_split_edge(
    child_digest: Sha256,
    split_ref: &ContractSplitRef,
    edge: &SplitEdge,
) -> bool {
    let Some(pos) = edge
        .children
        .iter()
        .position(|child| *child == child_digest)
    else {
        return false;
    };
    split_ref.allocated_budget > 0
        && split_ref.parent_depth == edge.parent_depth
        && split_ref.parent_budget == edge.parent_budget
        && edge.child_budgets.get(pos).copied() == Some(split_ref.allocated_budget)
}

fn verify_contract_split_refs(
    contracts: &BTreeMap<Sha256, &TaskContract>,
    split_by_parent: &BTreeMap<Sha256, &SplitEdge>,
    mismatch_reported: &mut BTreeSet<(Sha256, Sha256)>,
    violations: &mut Vec<ChainViolation>,
) {
    for (&contract_digest, &contract) in contracts {
        let Some(split_ref) = &contract.split_from else {
            continue;
        };
        let Some(edge) = split_by_parent
            .get(&split_ref.parent_contract)
            .filter(|edge| edge.children.contains(&contract_digest))
        else {
            violations.push(ChainViolation::MissingSplitProof {
                contract: contract_digest,
                parent_contract: split_ref.parent_contract,
            });
            continue;
        };
        if !contract_matches_split_edge(contract_digest, split_ref, edge)
            && mismatch_reported.insert((split_ref.parent_contract, contract_digest))
        {
            violations.push(ChainViolation::SplitParentRefMismatch {
                parent: split_ref.parent_contract,
                child: contract_digest,
            });
        }
    }
}

fn verify_all_splits(
    splits: &[SplitEdge],
    contracts: &BTreeMap<Sha256, &TaskContract>,
    violations: &mut Vec<ChainViolation>,
) {
    let effective_depths = verify_split_graph(splits, violations);
    verify_split_budgets(splits, violations);
    let mut split_by_parent: BTreeMap<Sha256, &SplitEdge> = BTreeMap::new();
    for edge in splits {
        split_by_parent.entry(edge.parent_contract).or_insert(edge);
    }
    let mut mismatch_reported = BTreeSet::new();
    verify_contract_split_refs(
        contracts,
        &split_by_parent,
        &mut mismatch_reported,
        violations,
    );
    for edge in splits {
        let effective_depth = effective_depths
            .get(&edge.parent_contract)
            .copied()
            .unwrap_or(edge.parent_depth);
        verify_split(
            edge,
            effective_depth,
            contracts,
            &mut mismatch_reported,
            violations,
        );
    }
}

fn verify_split_budgets(splits: &[SplitEdge], violations: &mut Vec<ChainViolation>) {
    let mut child_allocs: BTreeMap<Sha256, u64> = BTreeMap::new();
    for edge in splits {
        if edge.child_budgets.len() != edge.children.len() {
            violations.push(ChainViolation::SplitBudgetCountMismatch {
                parent: edge.parent_contract,
                children: edge.children.len(),
                budgets: edge.child_budgets.len(),
            });
            continue;
        }
        let mut total: u64 = 0;
        let mut overflow = false;
        for (&child, &budget) in edge.children.iter().zip(&edge.child_budgets) {
            if budget == 0 {
                violations.push(ChainViolation::SplitBudgetZero {
                    parent: edge.parent_contract,
                    child,
                });
            }
            match total.checked_add(budget) {
                Some(sum) => total = sum,
                None => overflow = true,
            }
            child_allocs.entry(child).or_insert(budget);
        }
        if overflow || total > edge.parent_budget {
            violations.push(ChainViolation::SplitBudgetExceeded {
                parent: edge.parent_contract,
                parent_budget: edge.parent_budget,
            });
        }
    }
    for edge in splits {
        if let Some(&allocated_budget) = child_allocs.get(&edge.parent_contract)
            && edge.parent_budget > allocated_budget
        {
            violations.push(ChainViolation::SplitBudgetParentMismatch {
                parent: edge.parent_contract,
                declared_budget: edge.parent_budget,
                allocated_budget,
            });
        }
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

    for contract in find_cycles(&adjacency) {
        violations.push(ChainViolation::SplitCycle { contract });
    }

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

pub(super) fn find_cycles<K: Ord + Copy>(adj: &BTreeMap<K, Vec<K>>) -> Vec<K> {
    let (mut st, mut rep, mut stack, mut out) =
        (BTreeMap::new(), BTreeSet::new(), Vec::new(), Vec::new());
    for &start in adj.keys() {
        if st.contains_key(&start) {
            continue;
        }
        st.insert(start, 1u8);
        stack.push((start, 0usize));
        while let Some((cur, idx)) = stack.last_mut() {
            let Some(cs) = adj.get(cur).filter(|cs| *idx < cs.len()) else {
                st.insert(*cur, 2);
                stack.pop();
                continue;
            };
            let child = cs[*idx];
            *idx += 1;
            match st.get(&child).copied() {
                Some(1) if rep.insert(child) => out.push(child),
                None => {
                    st.insert(child, 1);
                    stack.push((child, 0));
                }
                _ => {}
            }
        }
    }
    out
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
    mismatch_reported: &mut BTreeSet<(Sha256, Sha256)>,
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

    verify_split_children(edge, parent, &resolved, mismatch_reported, violations);
}

fn verify_split_children(
    edge: &SplitEdge,
    parent: &TaskContract,
    resolved: &[(Sha256, &TaskContract)],
    mismatch_reported: &mut BTreeSet<(Sha256, Sha256)>,
    violations: &mut Vec<ChainViolation>,
) {
    let parent_digest = edge.parent_contract;
    for &(child_digest, child) in resolved {
        let matches_edge = child.split_from.as_ref().is_some_and(|split_ref| {
            split_ref.parent_contract == parent_digest
                && contract_matches_split_edge(child_digest, split_ref, edge)
        });
        if !matches_edge && mismatch_reported.insert((parent_digest, child_digest)) {
            violations.push(ChainViolation::SplitParentRefMismatch {
                parent: parent_digest,
                child: child_digest,
            });
        }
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
    if let Some(parent_spec) = &parent.intent {
        verify_split_intent(parent_digest, parent_spec, resolved, violations);
    }
}

fn leases_overlap_conflict(left: &TaskContract, right: &TaskContract) -> bool {
    left.leases.iter().any(|left_lease| {
        right
            .leases
            .iter()
            .any(|right_lease| left_lease.path.overlaps(&right_lease.path))
    })
}
