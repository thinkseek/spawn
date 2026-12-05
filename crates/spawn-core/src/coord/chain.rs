//! Stateless, IO-free verification of a coordination chain (`verify-chain`).
//!
//! A [`ChainBundle`] holds an anchor snapshot, a non-empty sequence of
//! [`ChainLink`]s, and any parent contracts, [`SplitEdge`]s, and protected-path
//! lists that produced them. [`verify_chain`] checks the whole bundle against an
//! out-of-bundle [`TrustPolicy`] and Ed25519 signature verifier in one
//! deterministic pass without reading environment variables, files, or a
//! database:
//!
//! - link-to-link causal continuity (`links[0].contract.base == anchor` and
//!   `links[k + 1].contract.base == links[k].result`);
//! - handoff & D6 merge binding (`Outcome::Done {}`, `handoff.task ==
//!   contract.task`, `handoff.contract == contract.digest()`, and either
//!   [`ResultMerge::Direct`] with `result.commit == handoff.commit` or a gate-
//!   verified [`ResultMerge::Merged`] binding `base.snapshot` and
//!   `handoff.snapshot` to `result_parents`);
//! - Merkle diff, scope, protected-path, and fail-closed source completeness
//!   (`contract.leases` non-empty, `merkle_changes == handoff.touched`, every
//!   changed file within leases and outside `protected_paths`/`protected_lists`,
//!   and every non-doc `Added`/`Modified` file accompanied by its digest-
//!   matched UTF-8 snapshot);
//! - independent Ed25519 verification (`Unverified {}` refused, strict ASCII
//!   printable principal identities, canonical identity and producer-key
//!   self-verification refused, signer trusted in out-of-bundle [`TrustPolicy`],
//!   valid Ed25519 signature over canonical [`AttestationStatement`], machine
//!   `Acceptance` requires `Gate`);
//! - canonical proof and bundle digest integrity (`compute_proof_digest` binds
//!   contract, handoff, result, result_merge, producer, attestation,
//!   merkle_changes, and sources; `chain_digest` binds anchor, proofs, parents,
//!   splits, protected paths, and protected lists);
//! - global split graph integrity and monotonicity (`1..=MAX_CHILDREN_PER_SPLIT`
//!   children, unique parent edges, single-parent tree with zero cycles,
//!   graph-derived `parent_depth + 1 <= MAX_FISSION_DEPTH`, checked integer
//!   budget conservation, lease containment, direct sibling path non-overlap,
//!   and `child.invariants ⊇ parent.invariants`);
//! - fail-closed `ADR-013` static hygiene (`SPAWN_*_TEST*` env tokens forbidden
//!   in non-test production sources, including decoded Rust string escapes).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::contract::{Acceptance, BaseRef, ContractSplitRef, Invariant, TaskContract};
use super::digest::Sha256;
use super::error::CoordError;
use super::fission::{MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, lease_subset_of};
use super::handoff::{HandoffPacket, Outcome};
use super::lease::FileLockLease;
use super::path::RepoPath;
use super::protected::ProtectedList;
use super::text::{NonEmpty, Text};
use super::wire::Canonical;
use crate::id::CommitId;

/// Domain prefix for hashing serialized [`MerkleFileChange`] slices.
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
    /// (for contracts combining machine criteria and `Acceptance::Review {}`).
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
/// for [`ChainAttestation::GateAndReview`].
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
    let mut preimage = Vec::from(MERKLE_CHANGES_DOMAIN);
    let encoded = serde_json::to_vec(changes)
        .expect("merkle_changes serialize: deterministic fields without floats or maps");
    preimage.extend_from_slice(&encoded);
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

    fn lookup_key<'a>(map: &'a BTreeMap<String, [u8; 32]>, identity: &str) -> Option<&'a [u8; 32]> {
        let canonical = canonical_principal(identity);
        map.get(&canonical).or_else(|| {
            map.iter()
                .find_map(|(k, pk)| (canonical_principal(k) == canonical).then_some(pk))
        })
    }

    fn is_trusted_verifier_digest(&self, identity: &str, verifier_digest: &Sha256) -> bool {
        let canonical = canonical_principal(identity);
        self.gate_verifier_digests
            .get(&canonical)
            .or_else(|| {
                self.gate_verifier_digests.iter().find_map(|(k, digests)| {
                    (canonical_principal(k) == canonical).then_some(digests)
                })
            })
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
    /// Initial baseline commit and snapshot before link 0.
    pub anchor: BaseRef,
    /// Ordered sequence of executed links (`links[0].contract.base == anchor`).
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
    result_merge: ResultMerge,
    producer: Text<200>,
    attestation: ChainAttestation,
    merkle_changes_digest: Sha256,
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
    protected_lists: Vec<Sha256>,
}

impl Canonical for ChainDigestPreimage {}

/// Compute the deterministic `spawn-context-v1` proof digest binding a link's
/// `contract`, `handoff`, `result`, `result_merge`, `producer`, `attestation`,
/// `merkle_changes`, and `sources`.
pub fn compute_proof_digest(input: &ProofInputs<'_>) -> Result<Sha256, CoordError> {
    let sources = input
        .sources
        .iter()
        .map(|source| SourceDigest {
            path: source.path.clone(),
            sha256: Sha256::of(source.content.as_bytes()),
        })
        .collect();
    ProofPreimage {
        contract: *input.contract,
        handoff: *input.handoff,
        result: input.result.clone(),
        result_merge: input.result_merge.clone(),
        producer: input.producer.clone(),
        attestation: input.attestation.clone(),
        merkle_changes_digest: merkle_changes_digest(input.merkle_changes),
        sources,
    }
    .digest()
}

/// Verify every invariant of `bundle` against out-of-bundle `trust` anchors
/// and Ed25519 signature predicate `verify_ed25519` without reading files, DB, or env.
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
    for link in bundle.links.iter() {
        if let Ok(digest) = link.contract.digest() {
            contracts.insert(digest, &link.contract);
        }
    }

    let mut seen_heads = BTreeMap::new();
    seen_heads.insert(
        bundle.anchor.commit.as_str().to_owned(),
        bundle.anchor.snapshot,
    );
    for (index, link) in bundle.links.iter().enumerate() {
        let continuity = LinkContinuity {
            prev_result: index.checked_sub(1).map(|prev| &bundle.links[prev].result),
            seen_heads: &seen_heads,
        };
        verify_link(
            index,
            link,
            bundle,
            &continuity,
            trust,
            &verify_ed25519,
            &mut violations,
        );
        record_link_heads(index, link, &mut seen_heads, &mut violations);
    }

    verify_all_splits(&bundle.splits, &contracts, &mut violations);

    if !violations.is_empty() {
        return Err(violations);
    }

    let chain_digest = ChainDigestPreimage {
        anchor: bundle.anchor.clone(),
        link_proofs: bundle.links.iter().map(|link| link.proof).collect(),
        parent_contracts: parent_digests,
        splits: bundle.splits.clone(),
        protected_paths: bundle.protected_paths.clone(),
        protected_lists: bundle.protected_lists.keys().copied().collect(),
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
    match seen_heads.get(base.commit.as_str()) {
        Some(&first_snapshot) if first_snapshot != base.snapshot => {
            violations.push(ChainViolation::SnapshotEquivocation {
                index,
                role: role.to_owned(),
                commit: base.commit.clone(),
                first_snapshot,
                second_snapshot: base.snapshot,
            });
        }
        Some(_) => {}
        None => {
            seen_heads.insert(base.commit.as_str().to_owned(), base.snapshot);
        }
    }
}

fn record_link_heads(
    index: usize,
    link: &ChainLink,
    seen_heads: &mut BTreeMap<String, Sha256>,
    violations: &mut Vec<ChainViolation>,
) {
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
    index: usize,
    link: &ChainLink,
    bundle: &ChainBundle,
    continuity: &LinkContinuity<'_>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    verify_link_continuity(index, link, &bundle.anchor, continuity, violations);
    verify_merge_binding(index, link, violations);

    let merkle_map = verify_merkle_and_protected(
        index,
        link,
        &bundle.protected_paths,
        &bundle.protected_lists,
        violations,
    );
    verify_production_sources(index, link, &merkle_map, violations);

    let (contract_digest, handoff_digest) = verify_link_digests(index, link, violations);
    verify_attestation(
        index,
        link,
        contract_digest,
        handoff_digest,
        trust,
        verify_ed25519,
        violations,
    );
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
            if link.contract.base != *anchor {
                violations.push(ChainViolation::AnchorMismatch {
                    expected: anchor.clone(),
                    actual: link.contract.base.clone(),
                });
            }
            if link.judged_base() != anchor {
                violations.push(ChainViolation::InvalidMergeBinding {
                    index,
                    reason: "link 0 judged_base must match bundle anchor".to_string(),
                });
            }
        }
        Some(expected_base) => {
            if link.judged_base() != expected_base {
                violations.push(ChainViolation::BrokenChainLink {
                    index,
                    expected_base: expected_base.clone(),
                    actual_base: link.judged_base().clone(),
                });
            } else if continuity
                .seen_heads
                .get(link.contract.base.commit.as_str())
                != Some(&link.contract.base.snapshot)
            {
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
    if link.handoff.outcome != (Outcome::Done {}) {
        violations.push(ChainViolation::LinkNotDone { index });
    }
}

fn verify_merge_binding(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) {
    let invalid = |reason: String| ChainViolation::InvalidMergeBinding { index, reason };
    match &link.result_merge {
        ResultMerge::Direct {} => {
            if link.handoff.commit != link.result.commit {
                violations.push(ChainViolation::ResultCommitMismatch {
                    index,
                    handoff_commit: link.handoff.commit.clone(),
                    result_commit: link.result.commit.clone(),
                });
            }
        }
        ResultMerge::Rebased { judged_base } => {
            if link.handoff.commit != link.result.commit {
                violations.push(ChainViolation::ResultCommitMismatch {
                    index,
                    handoff_commit: link.handoff.commit.clone(),
                    result_commit: link.result.commit.clone(),
                });
            }
            if judged_base == &link.contract.base {
                violations.push(invalid(
                    "rebased result binding requires judged_base distinct from contract.base"
                        .to_string(),
                ));
            }
        }
        ResultMerge::Merged(binding) => {
            if !matches!(
                link.attestation,
                ChainAttestation::Gate { .. } | ChainAttestation::GateAndReview { .. }
            ) {
                violations.push(invalid(
                    "merge candidate binding is valid only on a Gate attestation".to_string(),
                ));
            }
            if link.handoff.commit == link.result.commit {
                violations.push(invalid(
                    "merged result binding must differ from handoff commit".to_string(),
                ));
            }
            if binding.base_snapshot != link.contract.base.snapshot {
                violations.push(invalid(
                    "merge binding base_snapshot differs from contract.base.snapshot".to_string(),
                ));
            }
            if binding.handoff_commit != link.handoff.commit {
                violations.push(invalid(
                    "merge binding handoff_commit differs from handoff.commit".to_string(),
                ));
            }
            let has_base = binding
                .result_parents
                .contains(&binding.judged_base.snapshot);
            let has_handoff = binding.result_parents.contains(&binding.handoff_snapshot);
            if !has_base || !has_handoff {
                violations.push(invalid(
                    "merge binding result_parents must include both judged_base.snapshot and handoff_snapshot".to_string(),
                ));
            }
        }
    }
}

fn collect_protected_lists(
    index: usize,
    link: &ChainLink,
    protected_lists: &BTreeMap<Sha256, String>,
    violations: &mut Vec<ChainViolation>,
) -> Vec<ProtectedList> {
    let mut parsed = Vec::new();
    for invariant in &link.contract.invariants {
        let Invariant::ProtectedPathsUntouched { list } = invariant else {
            continue;
        };
        let Some(raw) = protected_lists.get(list) else {
            violations.push(ChainViolation::MissingProtectedList { index, list: *list });
            continue;
        };
        let actual = Sha256::of(raw.as_bytes());
        if actual != *list {
            violations.push(ChainViolation::ProtectedListDigestMismatch {
                index,
                list: *list,
                actual,
            });
            continue;
        }
        match ProtectedList::parse(raw.as_bytes()) {
            Ok(pl) => parsed.push(pl),
            Err(reason) => violations.push(ChainViolation::InvalidProtectedList {
                index,
                list: *list,
                reason,
            }),
        }
    }
    parsed
}

fn verify_merkle_and_protected<'a>(
    index: usize,
    link: &'a ChainLink,
    protected_paths: &[RepoPath],
    protected_lists: &BTreeMap<Sha256, String>,
    violations: &mut Vec<ChainViolation>,
) -> BTreeMap<&'a RepoPath, &'a MerkleFileChange> {
    if link.contract.leases.is_empty() {
        violations.push(ChainViolation::EmptyScope { index });
    }
    let parsed_lists = collect_protected_lists(index, link, protected_lists, violations);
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
        match change {
            MerkleFileChange::Modified {
                base_blob,
                result_blob,
                ..
            } if base_blob == result_blob => {
                violations.push(ChainViolation::MerkleDiffMismatch {
                    index,
                    path: path.clone(),
                });
            }
            MerkleFileChange::ModeChanged {
                base_mode,
                result_mode,
                ..
            } if base_mode == result_mode => {
                violations.push(ChainViolation::MerkleDiffMismatch {
                    index,
                    path: path.clone(),
                });
            }
            _ => {}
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
    for touched in &link.handoff.touched {
        if !by_path.contains_key(touched) {
            violations.push(ChainViolation::MerkleDiffMismatch {
                index,
                path: touched.clone(),
            });
        }
    }
    for path in by_path.keys() {
        if !link.handoff.touched.contains(*path) {
            violations.push(ChainViolation::MerkleDiffMismatch {
                index,
                path: (*path).clone(),
            });
        }
    }
    by_path
}

fn check_path_scope_and_protection(
    index: usize,
    path: &RepoPath,
    link: &ChainLink,
    protected_paths: &[RepoPath],
    parsed_lists: &[ProtectedList],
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

fn verify_production_sources(
    index: usize,
    link: &ChainLink,
    merkle_map: &BTreeMap<&RepoPath, &MerkleFileChange>,
    violations: &mut Vec<ChainViolation>,
) {
    let mut by_path: BTreeMap<&RepoPath, &str> = BTreeMap::new();
    for source in &link.touched_production_sources {
        if by_path.insert(&source.path, &source.content).is_some() {
            violations.push(ChainViolation::DuplicateProductionSource {
                index,
                path: source.path.clone(),
            });
        }
    }
    for (path, content) in &by_path {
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
        if let Some(&content) = by_path.get(path) {
            let actual = Sha256::of(content.as_bytes());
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
}

fn verify_link_digests(
    index: usize,
    link: &ChainLink,
    violations: &mut Vec<ChainViolation>,
) -> (Option<Sha256>, Option<Sha256>) {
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
        let proof_inputs = ProofInputs {
            contract: &contract_digest,
            handoff: &handoff_digest,
            result: &link.result,
            result_merge: &link.result_merge,
            producer: &link.producer,
            attestation: &link.attestation,
            merkle_changes: &link.merkle_changes,
            sources: &link.touched_production_sources,
        };
        match compute_proof_digest(&proof_inputs) {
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
    (contract_digest, handoff_digest)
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

struct SignedAttestationCheck<'a> {
    link: &'a ChainLink,
    role: PrincipalRole,
    signer: &'a Text<200>,
    signature: &'a Text<128>,
    kind: AttestationKind,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
}

#[allow(clippy::too_many_arguments)]
fn verify_gate_portion<F>(
    index: usize,
    link: &ChainLink,
    verifier: &Text<200>,
    verifier_digest: &Sha256,
    evidence_digest: &Sha256,
    signature: &Text<128>,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    if !trust.is_trusted_verifier_digest(verifier.as_str(), verifier_digest) {
        violations.push(ChainViolation::UntrustedVerifierDigest {
            index,
            verifier: verifier.clone(),
            verifier_digest: *verifier_digest,
        });
    }
    let check = SignedAttestationCheck {
        link,
        role: PrincipalRole::Verifier,
        signer: verifier,
        signature,
        kind: AttestationKind::Gate {
            verifier_digest: *verifier_digest,
            evidence_digest: *evidence_digest,
        },
        contract_digest,
        handoff_digest,
    };
    verify_signed_statement(index, &check, trust, verify_ed25519, violations);
}

fn handoff_ref_for_link(link: &ChainLink) -> BaseRef {
    match &link.result_merge {
        ResultMerge::Merged(binding) => BaseRef {
            commit: binding.handoff_commit.clone(),
            snapshot: binding.handoff_snapshot,
        },
        ResultMerge::Direct {} | ResultMerge::Rebased { .. } => link.result.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_signed_review_statement<F>(
    index: usize,
    link: &ChainLink,
    reviewer: &Text<200>,
    evidence_digest: Sha256,
    signature: &Text<128>,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    let Some((signer_pk, sig_bytes)) = verify_signer_and_decode_sig(
        index,
        &link.producer,
        PrincipalRole::Reviewer,
        reviewer,
        signature,
        trust,
        violations,
    ) else {
        return;
    };
    let (Some(contract), Some(handoff)) = (contract_digest, handoff_digest) else {
        return;
    };
    let statement = ReviewAttestationStatement {
        contract,
        handoff,
        producer: link.producer.clone(),
        handoff_ref: handoff_ref_for_link(link),
        acceptance: link.contract.acceptance.clone(),
        reviewer: reviewer.clone(),
        evidence_digest,
    };
    let Ok(message) = review_attestation_statement_bytes(&statement) else {
        violations.push(ChainViolation::ProofEncoding {
            index,
            reason: "review attestation statement exceeds canonical cap".to_string(),
        });
        return;
    };
    if !verify_ed25519(signer_pk, &message, &sig_bytes) {
        violations.push(ChainViolation::InvalidAttestationSignature {
            index,
            role: PrincipalRole::Reviewer,
            identity: reviewer.clone(),
        });
    }
}

struct ReviewAttestationCheck<'a> {
    link: &'a ChainLink,
    signer: &'a Text<200>,
    evidence_digest: Sha256,
    signature: &'a Text<128>,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
}

fn verify_review_portion<F>(
    index: usize,
    review: &ReviewAttestationCheck<'_>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    let check = SignedAttestationCheck {
        link: review.link,
        role: PrincipalRole::Reviewer,
        signer: review.signer,
        signature: review.signature,
        kind: AttestationKind::Review {
            evidence_digest: review.evidence_digest,
        },
        contract_digest: review.contract_digest,
        handoff_digest: review.handoff_digest,
    };
    verify_signed_statement(index, &check, trust, verify_ed25519, violations);
}

fn verify_gate_and_review_portion<F>(
    index: usize,
    link: &ChainLink,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    let ChainAttestation::GateAndReview {
        verifier,
        verifier_digest,
        gate_evidence_digest,
        gate_signature,
        reviewer,
        review_evidence_digest,
        review_signature,
    } = &link.attestation
    else {
        return;
    };
    verify_gate_portion(
        index,
        link,
        verifier,
        verifier_digest,
        gate_evidence_digest,
        gate_signature,
        contract_digest,
        handoff_digest,
        trust,
        verify_ed25519,
        violations,
    );
    verify_signed_review_statement(
        index,
        link,
        reviewer,
        *review_evidence_digest,
        review_signature,
        contract_digest,
        handoff_digest,
        trust,
        verify_ed25519,
        violations,
    );
}

fn verify_attestation<F>(
    index: usize,
    link: &ChainLink,
    contract_digest: Option<Sha256>,
    handoff_digest: Option<Sha256>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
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
            verify_gate_portion(
                index,
                link,
                verifier,
                verifier_digest,
                evidence_digest,
                signature,
                contract_digest,
                handoff_digest,
                trust,
                verify_ed25519,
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
            let review = ReviewAttestationCheck {
                link,
                signer: reviewer,
                evidence_digest: *evidence_digest,
                signature,
                contract_digest,
                handoff_digest,
            };
            verify_review_portion(index, &review, trust, verify_ed25519, violations);
        }
        ChainAttestation::GateAndReview { .. } => {
            verify_gate_and_review_portion(
                index,
                link,
                contract_digest,
                handoff_digest,
                trust,
                verify_ed25519,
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

fn verify_signed_statement<F>(
    index: usize,
    check: &SignedAttestationCheck<'_>,
    trust: &TrustPolicy,
    verify_ed25519: &F,
    violations: &mut Vec<ChainViolation>,
) where
    F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
{
    let Some((signer_pk, sig_bytes)) = verify_signer_and_decode_sig(
        index,
        &check.link.producer,
        check.role,
        check.signer,
        check.signature,
        trust,
        violations,
    ) else {
        return;
    };
    let (Some(contract), Some(handoff)) = (check.contract_digest, check.handoff_digest) else {
        return;
    };
    let statement = AttestationStatement {
        contract,
        handoff,
        producer: check.link.producer.clone(),
        result: check.link.result.clone(),
        result_merge: check.link.result_merge.clone(),
        acceptance: check.link.contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&check.link.merkle_changes),
        signer: check.signer.clone(),
        kind: check.kind.clone(),
    };
    let Ok(message) = attestation_statement_bytes(&statement) else {
        violations.push(ChainViolation::ProofEncoding {
            index,
            reason: "attestation statement exceeds canonical cap".to_string(),
        });
        return;
    };
    if !verify_ed25519(signer_pk, &message, &sig_bytes) {
        violations.push(ChainViolation::InvalidAttestationSignature {
            index,
            role: check.role,
            identity: check.signer.clone(),
        });
    }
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

fn decode_b64u_64(raw: &str) -> Option<[u8; 64]> {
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
        let Some(edge) = split_by_parent.get(&split_ref.parent_contract) else {
            violations.push(ChainViolation::MissingSplitProof {
                contract: contract_digest,
                parent_contract: split_ref.parent_contract,
            });
            continue;
        };
        if !edge.children.contains(&contract_digest) {
            violations.push(ChainViolation::MissingSplitProof {
                contract: contract_digest,
                parent_contract: split_ref.parent_contract,
            });
            continue;
        }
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
}

fn leases_overlap_conflict(left: &TaskContract, right: &TaskContract) -> bool {
    left.leases.iter().any(|left_lease| {
        right
            .leases
            .iter()
            .any(|right_lease| left_lease.path.overlaps(&right_lease.path))
    })
}

/// Scan `content` of `path` for any `SPAWN_*_TEST*` environment token in
/// non-test production code (`ADR-013`).
///
/// Structural test directories outside `src/` (such as integration `tests/`,
/// `testdata/`, `test/`, and `rsi/scenarios/`), non-`.rs` test directories,
/// JS/TS/shell test files (`*.test.ts*`, `*.spec.ts`, `test-*.sh`),
/// non-executable documentation files (`.md`, `.markdown`, `.txt`, `.rst`,
/// `.adoc`), `#![cfg(test)]` / `#[cfg(test)]` Rust items, and lexically valid
/// comments per file extension are ignored; `.rs` files under `src/` (even
/// under `src/tests/` or `*_tests.rs`) are never path-exempt without
/// `#![cfg(test)]`/`#[cfg(test)]`, decoded Rust string escapes are scanned
/// strictly, and unclosed comments or unclosed/malformed strings fail closed.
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
    let ext_is_rs = std::path::Path::new(raw)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
    if ext_is_rs && raw.split('/').any(|component| component == "src") {
        return false;
    }
    let mut file = "";
    for component in raw.split('/') {
        file = component;
        if matches!(component, "tests" | "testdata" | "test") {
            return true;
        }
    }
    file.ends_with(".test.ts")
        || file.ends_with(".test.tsx")
        || file.ends_with(".spec.ts")
        || (file.starts_with("test-")
            && std::path::Path::new(file)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sh")))
}

/// Whether `path` is a non-executable documentation path exempt from production
/// `touched_production_sources` snapshot requirements in [`verify_chain`].
pub fn is_documentation_path(path: &RepoPath) -> bool {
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

/// Whether `path` is a known non-UTF-8 binary asset exempt from UTF-8
/// `touched_production_sources` snapshots (still hash-verified in Merkle diffs
/// and scope-checked against contract leases).
pub fn is_pure_binary_asset(path: &RepoPath) -> bool {
    let Some(ext) = std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
    else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "bmp"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "pdf"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsDelim {
    Brace,
    Paren,
    Bracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RsStrFlavor {
    allow_high_hex: bool,
    allow_unicode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsTokenKind {
    Ident,
    RawIdent,
    QuotedString { flavor: RsStrFlavor, closed: bool },
    RawStringLit,
    CharLit,
    UnclosedComment,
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

fn hex_value(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'f' => Some(u32::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(b - b'A' + 10)),
        _ => None,
    }
}

fn decode_rs_unicode_escape(
    bytes: &[u8],
    start: usize,
    flavor: RsStrFlavor,
) -> Result<(char, usize), ()> {
    if !flavor.allow_unicode || bytes.get(start) != Some(&b'{') {
        return Err(());
    }
    let mut idx = start + 1;
    let mut digits = 0usize;
    let mut value = 0u32;
    while let Some(&b) = bytes.get(idx) {
        if b == b'}' {
            if digits == 0 {
                return Err(());
            }
            let ch = char::from_u32(value).ok_or(())?;
            return Ok((ch, idx + 1));
        }
        if b == b'_' {
            idx += 1;
            continue;
        }
        let digit = hex_value(b).ok_or(())?;
        if digits >= 6 {
            return Err(());
        }
        value = (value << 4) | digit;
        digits += 1;
        idx += 1;
    }
    Err(())
}

fn decode_rs_escape(
    bytes: &[u8],
    after_slash: usize,
    flavor: RsStrFlavor,
) -> Result<(Option<char>, usize), ()> {
    let Some(&esc) = bytes.get(after_slash) else {
        return Err(());
    };
    match esc {
        b'\\' => Ok((Some('\\'), after_slash + 1)),
        b'"' => Ok((Some('"'), after_slash + 1)),
        b'\'' => Ok((Some('\''), after_slash + 1)),
        b'n' => Ok((Some('\n'), after_slash + 1)),
        b'r' => Ok((Some('\r'), after_slash + 1)),
        b't' => Ok((Some('\t'), after_slash + 1)),
        b'0' => Ok((Some('\0'), after_slash + 1)),
        b'\n' | b'\r' => {
            let mut idx = after_slash;
            if bytes[idx] == b'\r' {
                if bytes.get(idx + 1) != Some(&b'\n') {
                    return Err(());
                }
                idx += 2;
            } else {
                idx += 1;
            }
            while matches!(bytes.get(idx), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                idx += 1;
            }
            Ok((None, idx))
        }
        b'x' => {
            let hi = bytes
                .get(after_slash + 1)
                .copied()
                .and_then(hex_value)
                .ok_or(())?;
            let lo = bytes
                .get(after_slash + 2)
                .copied()
                .and_then(hex_value)
                .ok_or(())?;
            let val = u8::try_from((hi << 4) | lo).map_err(|_| ())?;
            if !flavor.allow_high_hex && val > 0x7f {
                return Err(());
            }
            let ch = if val <= 0x7f {
                char::from(val)
            } else {
                '\u{FFFD}'
            };
            Ok((Some(ch), after_slash + 3))
        }
        b'u' => {
            let (ch, next) = decode_rs_unicode_escape(bytes, after_slash + 1, flavor)?;
            Ok((Some(ch), next))
        }
        _ => Err(()),
    }
}

fn decode_rs_quoted_string(raw: &str, flavor: RsStrFlavor) -> Result<String, ()> {
    let body = raw
        .strip_prefix("b\"")
        .or_else(|| raw.strip_prefix("c\""))
        .or_else(|| raw.strip_prefix('"'))
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or(())?;
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let (decoded, next) = decode_rs_escape(bytes, i + 1, flavor)?;
            if let Some(ch) = decoded {
                out.push(ch);
            }
            i = next;
        } else {
            let ch = body[i..].chars().next().ok_or(())?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn find_test_env_in_rust(src: &str) -> Option<String> {
    let tokens = tokenize_rust(src);
    let prod = strip_rs_cfg_test_tokens(src, &tokens);
    for tok in prod {
        let slice = &src[tok.start..tok.end];
        if let RsTokenKind::QuotedString { flavor, closed } = tok.kind {
            if let Some(found) = first_test_env_token(slice) {
                return Some(found);
            }
            if !closed {
                return Some("<unclosed_rust_string>".to_string());
            }
            match decode_rs_quoted_string(slice, flavor) {
                Ok(decoded) => {
                    if let Some(found) = first_test_env_token(&decoded) {
                        return Some(found);
                    }
                }
                Err(()) => return Some("<malformed_rust_string_escape>".to_string()),
            }
        } else if let Some(found) = first_test_env_token(slice) {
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

fn try_lex_rs_quoted_string(
    src: &str,
    bytes: &[u8],
    start: usize,
) -> Option<(RsStrFlavor, bool, usize)> {
    let (flavor, idx) = if bytes[start] == b'"' {
        (
            RsStrFlavor {
                allow_high_hex: false,
                allow_unicode: true,
            },
            start + 1,
        )
    } else if bytes.get(start) == Some(&b'b') && bytes.get(start + 1) == Some(&b'"') {
        (
            RsStrFlavor {
                allow_high_hex: true,
                allow_unicode: false,
            },
            start + 2,
        )
    } else if bytes.get(start) == Some(&b'c') && bytes.get(start + 1) == Some(&b'"') {
        (
            RsStrFlavor {
                allow_high_hex: true,
                allow_unicode: true,
            },
            start + 2,
        )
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
            b'"' => return Some((flavor, true, i + 1)),
            _ => i += 1,
        }
    }
    Some((flavor, false, bytes.len()))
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
        return (bytes.get(i) == Some(&b'\'')).then_some((RsTokenKind::CharLit, i + 1));
    }
    if let Some(ch) = src[after..].chars().next()
        && ch != '\''
        && ch != '\n'
    {
        let next = after + ch.len_utf8();
        if bytes.get(next) == Some(&b'\'') {
            return Some((RsTokenKind::CharLit, next + 1));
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
                    kind: RsTokenKind::UnclosedComment,
                    start: i,
                    end: bytes.len(),
                });
                i = bytes.len();
            }
        } else if let Some(end) = try_lex_rs_raw_string(bytes, i) {
            out.push(RsToken {
                kind: RsTokenKind::RawStringLit,
                start: i,
                end,
            });
            i = end;
        } else if let Some((flavor, closed, end)) = try_lex_rs_quoted_string(src, bytes, i) {
            out.push(RsToken {
                kind: RsTokenKind::QuotedString { flavor, closed },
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
