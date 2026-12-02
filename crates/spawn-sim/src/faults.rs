//! Fault injection configuration and recorded chaos events.

use serde::{Deserialize, Serialize};

/// Probabilities (0..=100) controlling fault injection per simulation tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultConfig {
    /// Chance Integrator crashes right after git CAS push before logging `TaskLanded`.
    pub crash_after_cas_pct: u8,
    /// Chance a queued Bridge command (`Start`/`Input`/`Stop`) finishes `Failed`.
    pub failed_command_pct: u8,
    /// Chance an agent writes a report before its turn's checkpoint is recorded.
    pub pre_checkpoint_report_pct: u8,
    /// Chance the Owner lands a commit directly onto `main` concurrently.
    pub concurrent_owner_push_pct: u8,
    /// Maximum simulated wall-clock skew relative to DB clock (milliseconds).
    pub max_clock_skew_ms: i64,
    /// Chance a `LISTEN spawn_events` wakeup hint is dropped.
    pub dropped_notify_pct: u8,
}

impl Default for FaultConfig {
    fn default() -> Self {
        Self {
            crash_after_cas_pct: 25,
            failed_command_pct: 25,
            pre_checkpoint_report_pct: 25,
            concurrent_owner_push_pct: 20,
            max_clock_skew_ms: 5_000,
            dropped_notify_pct: 30,
        }
    }
}

/// One fault event injected during simulation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultEvent {
    /// Step index where the fault occurred.
    pub step: usize,
    /// Short fault description.
    pub detail: String,
}
