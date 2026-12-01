//! Typed Rust implementation of Spawn's black-box gate (`#386`).
//!
//! Replaces the shell state machine in `scripts/rsi/gate.sh` with strongly
//! typed protected-path policy evaluation, AST/lint static checks via
//! `spawn-check`, unified sandbox planning via `spawn-sandbox`, deterministic
//! SHA-256 base cache keys, and v1 JSON verdicts compatible with
//! `crates/spawn-cli/src/gate/decision.rs`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cache;
pub mod protected;
pub mod runner;
pub mod static_checks;
pub mod verdict;

pub use cache::BaseCacheKey;
pub use protected::{
    ProtectedError, ProtectedRules, ProtectedViolation, check_protected_and_build,
};
pub use runner::{
    BaseCacheResult, GateOutcome, GateRequest, ProcessExecutor, RunOutcome, RunTree,
    ScenarioExecutor, ScenarioHeader, ScenarioKind, ScenarioSpec, run_gate,
};
pub use static_checks::{StaticCheckInput, StaticCheckStage, StaticRejection, run_static_checks};
pub use verdict::{
    CannotJudgeFact, EXIT_BASE_DISAGREES, EXIT_HOST_FAULT, EXIT_NO_ROOM, EXIT_OK, GateFact,
    GateVerdict, HostFaultFact, LoadSensitiveEntry, NoRoomFact, RedFailure, VerdictKind,
    extract_metric_line,
};
