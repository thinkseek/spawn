//! Deterministic cross-loop causal-invariant chaos simulator (`#382`,
//! `docs/design.md` §14).
//!
//! Exercises interleaved Bridge, Observer, Dispatcher, Integrator, and Owner
//! ticks under injected crashes, failed commands, pre-checkpoint reports,
//! concurrent `main` moves, and clock skew against all five §14 invariants.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod faults;
pub mod invariants;
pub mod rng;
pub mod runner;
pub mod world;

pub use faults::{FaultConfig, FaultEvent};
pub use invariants::{InvariantId, InvariantViolation, check_all_invariants};
pub use rng::SimRng;
pub use runner::{InjectedBug, SimConfig, SimReport, Simulation, TraceStep};
pub use world::{
    CommandKind, CommandStatus, LoopRole, SimCommand, SimEvent, StopLifecycle, WorldState,
};
