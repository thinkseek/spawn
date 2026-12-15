//! Multi-agent context coordination: the typed records that replace prose

mod baseline;
mod bundle;
mod chain;
mod classify;
mod contract;
pub mod dag;
mod digest;
mod drift;
mod env_hygiene;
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
    attestation_statement_bytes, compute_proof_digest, merkle_changes_digest,
    review_attestation_statement_bytes, verify_chain,
};
pub use classify::classify;
pub use contract::{Acceptance, BaseRef, ContextRef, ContractSplitRef, Invariant, TaskContract};
pub use digest::Sha256;
pub use drift::{DriftAction, DriftCause, DriftRecord, Replan};
pub use env_hygiene::{find_test_env_in_production, is_documentation_path, is_pure_binary_asset};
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
