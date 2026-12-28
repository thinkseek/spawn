//! Multi-agent context coordination: the typed records that replace prose

mod baseline;
mod bundle;
mod chain;
mod classify;
mod contract;
mod digest;
mod drift;
mod env_hygiene;
mod error;
mod extend;
mod facts;
pub mod handoff;
mod intent;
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
    ProductionSource, ProofInputs, ResultMerge, ReviewAttestationStatement, TrustPolicy,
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
pub use handoff::{
    Artifact, Blocker, DraftFact, Evidence, EvidenceRef, Fact, Failure, HANDOFF_PATH, HandoffDraft,
    HandoffPacket, Outcome,
};
pub use intent::{
    IntentChain, IntentDrift, IntentReceipt, IntentSpec, IntentViolation, RefinementEdge,
    TightnessCheck, TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations,
    default_delivery_conservation_chain, delivery_conservation_metrics,
    evaluate_conservation_witnesses, format_intent_drift_summary, format_witness_dsl,
    parse_intent_document, parse_intent_dsl, render_adversarial_brief, render_worker_intent_brief,
    same_model_family, verify_intent_chain, verify_intent_node, verify_refinement_edge,
};
pub use lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict, leases_overlap};
pub use path::{REPO_PATH_CAP, RepoPath};
pub use protected::ProtectedList;
pub use text::{NonEmpty, Text};
pub use wire::{Canonical, DECISION_CAP, MAGIC, RECORD_CAP, WAKE_CAP};
