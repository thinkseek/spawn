//! Unified execution recovery: interruption classification, backoff/wait scheduling, and revival submission.

mod facts;
mod plan;
mod prompts;
mod step;
#[cfg(test)]
mod tests;

#[cfg(test)]
use self::facts as config;
#[cfg(test)]
use self::facts as credentials;
#[cfg(test)]
use self::facts as names;
#[cfg(test)]
use self::facts as records;
#[cfg(test)]
use self::facts as rows;
#[cfg(test)]
use self::facts as state;
#[cfg(test)]
use self::plan as classify;
#[cfg(test)]
use self::plan as pending;
#[cfg(test)]
use self::plan as schedule;
#[cfg(test)]
use self::step as one;
#[cfg(test)]
use self::step as revive;

pub(crate) use facts::{Config, Recovery};
pub(crate) use plan::counts_as_failure;
pub(crate) use spawn_core::control::{InterruptionCause as Cause, RecoveryPath as Path};
pub(crate) use step::{World, step};

pub(crate) const RESUME_ATTEMPTS: u32 = 3;
pub(crate) const YOUNG_MS: i64 = 60_000;
const RESUME_CAP: u32 = 64;
const MODEL_CAP: u32 = 4;
pub(crate) const RECOVERER: &str = "spawn-liveness";
const KEY_PREFIX: &str = "recover-";
