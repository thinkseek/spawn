//! Observer: turns stored facts into semantic state, in two tiers.

use std::time::Duration;

mod classify;
mod judge;
mod observer;
pub mod reply;
mod snapshot;

pub use classify::{RulesVerdict, attention_reason, narrow, rules, wait_reason};
pub use judge::{ExecutionPhase, JudgeError, JudgeInput, Judgement, StateJudge, TurnFact};
pub use observer::{
    CertainVerdict, ModelVerdict, NO_JUDGE, ObservationContext, Observer, Shown, human_question,
    resolve_certain_verdict, resolve_model_verdict,
};

pub(crate) const QUIET_AFTER: Duration = Duration::from_mins(2);

pub(crate) const RECHECK_EVERY: Duration = Duration::from_secs(30);

/// A session with no new fact for this long has settled: if its latest
pub const SETTLE: Duration = Duration::from_secs(2);

pub(crate) const LONG_TOOL: Duration = Duration::from_mins(10);

pub(crate) const SCREEN_STALE: Duration = QUIET_AFTER;

pub(crate) const RETRY_BASE: Duration = Duration::from_secs(30);

/// Longest pause between retries of an unavailable judge.
pub const RETRY_MAX: Duration = Duration::from_mins(10);

pub(crate) const CONFIDENT: f64 = 0.6;

/// At or above this probability `needs_human` or `stuck` asks for attention.
pub const LIKELY: f64 = 0.5;
