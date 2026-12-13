//! Multi-agent context coordination: the typed records that replace prose
//! briefs and reports between the supervisor, the dispatcher and workers,
//! and the pure algebra over them. No IO: callers read D6 trees and the
//! control log, and hand this module values.
//!
//! Three rules shape it:
//! - **The log is the truth; the CAS is for distribution.** Every record has
//!   one canonical `spawn-context-v1` encoding ([`Canonical`]), stored inline
//!   in its control record; the same bytes go into the `context` CAS
//!   namespace, where workers and nodes fetch them by digest without
//!   touching the database, and from where they may be evicted and rebuilt.
//! - **Projections, not new truths.** Leases, bundles and the coordinator
//!   view are folds over the log, as the `mission_*` tables are.
//! - **Every record names what it covers** (a contract digest, `from`/`to`
//!   commits, the triggering event), so it can be checked and replayed.
//!
//! Modules, lowest first: [`CoordError`]; the values records are built from
//! ([`Text`], [`NonEmpty`], [`RepoPath`], [`Sha256`]); the wire format
//! ([`Canonical`]); leases and their algebra ([`leases_conflict`]); the
//! records ([`TaskContract`], [`HandoffDraft`] and the sealed
//! [`HandoffPacket`], [`DecisionRecord`], [`ContextBundle`],
//! [`DriftRecord`]); drift classification ([`classify()`]); the facts a
//! mission's sealed handoffs established, as a bundle names them
//! ([`fact_digests`]) and as drift reads the files they cite ([`cited`]);
//! what a checkpoint does to its task's leases ([`extension`]); and
//! stateless verification of a chain bundle ([`verify_chain`]).

mod baseline;
mod bundle;
mod chain;
mod classify;
mod contract;
pub mod dag;
mod digest;
mod drift;
mod error;
mod extend;
mod facts;
mod feature_proof;
pub mod fission;
pub mod handoff;
mod lease;
mod path;
mod protected;
mod text;
mod wire;

#[cfg(test)]
mod tests;

pub use baseline::{
    BaselineAttestationStatement, BaselineCheckResult, baseline_check_digest, is_commit_sha,
};
pub use bundle::{ContextBundle, DecisionRecord, Sibling, Subject, Supersedes};
pub use chain::{
    AttestationKind, AttestationStatement, ChainAttestation, ChainBundle, ChainLink, ChainReceipt,
    ChainViolation, FileMode, MergeCandidateBinding, MerkleFileChange, PrincipalRole,
    ProductionSource, ProofInputs, ResultMerge, ReviewAttestationStatement, SplitEdge, TrustPolicy,
    attestation_statement_bytes, compute_proof_digest, find_test_env_in_production,
    is_documentation_path, is_pure_binary_asset, merkle_changes_digest,
    review_attestation_statement_bytes, verify_chain,
};
pub use classify::classify;
pub use contract::{Acceptance, BaseRef, ContextRef, ContractSplitRef, Invariant, TaskContract};
pub use digest::Sha256;
pub use drift::{DriftAction, DriftCause, DriftRecord, Replan};
pub use error::CoordError;
pub use extend::{Extension, extension};
pub use facts::{cited, fact_digests};
pub use feature_proof::{
    FeatureChainNodeInput, FeatureChainStatus, LeafChainProof, compute_feature_tree_chain_proofs,
    compute_leaf_proof_hash, compute_mission_root_proof_hash, compute_rollup_proof_hash,
};
pub use fission::{
    AdmittedSplit, BudgetField, CONFLICT_TRAILER, FissionContext, Lineage,
    MAX_ACTIVE_SUBTASKS_PER_RESIDENT, MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, RESIDENT_ID_CAP,
    SPLIT_BRIEF_CAP, SPLIT_TITLE_CAP, SplitError, SplitProposal, SplitRejection, SubTaskProposal,
    admit_split, lease_subset_of, parse_split_json,
};
pub use handoff::{
    Artifact, Blocker, DraftFact, Evidence, EvidenceRef, Fact, Failure, HANDOFF_PATH, HandoffDraft,
    HandoffPacket, Outcome,
};
pub use lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict};
pub use path::{REPO_PATH_CAP, RepoPath};
pub use protected::ProtectedList;
pub use text::{NonEmpty, Text};
pub use wire::{Canonical, DECISION_CAP, MAGIC, RECORD_CAP, WAKE_CAP};
