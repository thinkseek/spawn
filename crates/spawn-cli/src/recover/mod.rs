//! The recovery: one rule for every way an execution ends
//! (docs/fleet-architecture.md §3.1, "the recovery"; docs/design.md §14).
//!
//! Spawn's core is one agent that runs forever; the fleet is a client of it.
//! An execution ends in many ways, and none of them may throw the work away:
//! every end, every turn the model failed and every outage of Spawn's own
//! database that a running execution lived through is **one interruption**,
//! recorded once with the facts it was told from, and given one of four ways
//! back:
//!
//! - `resume` (exited, crashed, memory_limit, host_restart): resume the same
//!   native session. The first resume of a run is due at once; the k-th of a
//!   run after `SPAWN_RECOVER_BACKOFF_SECS` (default 10) x 2^(k-1) seconds,
//!   capped at 64 x the base. A resume that dies within a minute before it
//!   makes any progress (no tool call completed, no turn ended) is a failed
//!   one; after [`RESUME_ATTEMPTS`] of them in a row the next interruption
//!   takes the handoff path.
//! - `handoff` (context_exhausted, budget): stop the execution if it still
//!   runs (its Stop's final checkpoint), then start a new native session in
//!   the same Spawn session, workspace and branch, told what is in the
//!   workspace to continue, not to redo.
//! - `wait` (model_unavailable, model_auth, database_unavailable,
//!   disk_full): no revival while the cause holds. A wait clears on a
//!   recorded observation, never on time alone: a model answer to a retried
//!   turn, a changed credentials file, the loop's first pass that reaches the
//!   database, a free-space reading at or above the floor. Clearing is one
//!   `execution.cleared` record and then the revival — an `input` into the
//!   live engine, or a resume if the execution ended. A wait never counts
//!   toward the handoff. A model wait whose engine *ended* is resumed at
//!   most `SPAWN_RECOVER_MODEL_RETRIES` (3) times in a row with no model
//!   answer between ([`model_resumes`](schedule::model_resumes)); its next such end is recorded
//!   `model_unavailable` on the `final` path, with `retries` in its
//!   evidence.
//! - `final` (stopped, model_error): never revived. `model_error` is the
//!   engine's own end after a request the model refused for good (a 400
//!   that is not an exhausted context, a 404, a 413), with no progress
//!   since ([`refused`](pending::refused)). The dispatcher tells the supervisor of every
//!   final model record once (`dispatch::digest::model_finals`).
//!
//! The cause is read from recorded facts, in this precedence: stopped,
//! budget, memory_limit, host_restart, disk_full, database_unavailable,
//! model_auth, model_unavailable, context_exhausted, model_error, crashed,
//! exited. Each
//! is named in the record's evidence ([`classify`](classify::classify),
//! [`Turn::cause`](facts::Turn::cause)).
//! A host restart is the terminal server that ran the execution gone: none
//! answers, or the one that answers is another, told by the identity the
//! Bridge recorded when the execution's terminal started
//! (`execution.terminal_started`), not by whether something answers when the
//! end is read: the first resume after a reboot starts a new server, and the
//! ends read after it are the restart's all the same ([`server_gone`](classify::server_gone)).
//!
//! Every revival is one command keyed `recover-<execution>-<attempt>`, the
//! interruption it answers, submitted no earlier than its `due_ms`; its
//! outcome is read back from the command queue. Because the attempt, the
//! facts and the keys all come from the log, a restarted loop records
//! nothing twice and revives nothing twice ([`Facts`](facts::Facts) is read from
//! `spawn_postgres::RECOVERY_FACTS`).
//!
//! One rule for every agent: the supervisor, the residents, and the
//! ephemeral workers that hold a delivered task ([`kept`](step::kept)). It replaces
//! `supervise.rs`'s `decide` and the dispatcher's one-resume rule, which
//! give way to it where it has recorded an interruption
//! (`supervise::revive` and `crate::dispatch::worker`).

mod classify;
mod config;
mod credentials;
mod facts;
mod interrupt;
mod names;
mod one;
mod pending;
mod plan;
mod prompts;
mod records;
mod revive;
mod rows;
mod schedule;
mod state;
mod step;

#[cfg(test)]
mod tests;

pub(crate) use config::Config;
pub(crate) use schedule::counts_as_failure;
pub(crate) use spawn_core::control::{InterruptionCause as Cause, RecoveryPath as Path};
pub(crate) use state::Recovery;
pub(crate) use step::{World, step};

/// Failed resumes in a row after which the next interruption hands off
/// instead of resuming (today's `supervise::RESUME_ATTEMPTS`).
pub(crate) const RESUME_ATTEMPTS: u32 = 3;

/// A resume whose execution ends within this of its start, before it made
/// progress, failed.
pub(crate) const YOUNG_MS: i64 = 60_000;

/// Most times a resume's backoff doubles (64 x the base: 640 s by default).
const RESUME_CAP: u32 = 64;

/// Most times a model retry's backoff doubles (4 x the base: 4 minutes by
/// default: a failed retry costs one refused request, and the cap bounds the
/// time to resume once the API is back).
const MODEL_CAP: u32 = 4;

/// Principal the recovery submits as (Spawn's own loop: its inputs do not
/// wait for a turn, they retry on the loop's schedule). The Bridge's
/// workspace hook trusts its starts and resumes as the dispatcher's.
pub(crate) const RECOVERER: &str = "spawn-liveness";

/// Prefix of every command the recovery submits: its own stops and retries
/// are told from anyone else's by it, and a stop that is part of a revival
/// is no interruption of its own.
const KEY_PREFIX: &str = "recover-";
