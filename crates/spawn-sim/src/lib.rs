//! Deterministic cross-loop causal-invariant chaos simulator (`#382`,
//! `docs/design.md` §14).
//!
//! Exercises interleaved Bridge, Observer, Dispatcher, Integrator, and Owner
//! ticks under injected crashes, failed commands, pre-checkpoint reports,
//! concurrent `main` moves, and clock skew. All five §14 invariants are checked
//! from the append-only event log, command queue, parent-pointer commit DAG,
//! and a live-producer registry — never from tautological bug flags.
//!
//! The crate is deliberately dependency-light (only `serde` and
//! `serde_json`), forbids unsafe code, and documents every public item.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod faults;
pub mod invariants;
pub mod rng;
pub mod runner;
pub mod shrink;
pub mod world;

pub use faults::{FaultConfig, FaultEvent};
pub use invariants::{
    InvariantId, InvariantViolation, LIVE_PRODUCER_EVENTS, ProducerInfo, RETIRED_PRODUCER_EVENTS,
    check_all_invariants, is_live_producer_event,
};
pub use rng::SimRng;
pub use runner::{BugCase, InjectedBug, SimConfig, SimReport, Simulation, TraceStep, bug_cases};
pub use shrink::{ShrunkCounterexample, find_failing_seed, shrink_to_minimal_steps};
pub use world::{
    CasLanding, CommandKind, CommandStatus, GateRecord, LoopRole, SimCommand, SimEvent,
    StopLifecycle, WorldState,
};
