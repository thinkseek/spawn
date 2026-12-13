//! Decisions and context bundles: the shared, verified knowledge a worker
//! is handed instead of rediscovering it.
//!
//! A [`DecisionRecord`] (`decision.recorded`) makes a supervisor's or the
//! owner's decision a record a handoff can rebuild, not a transcript line.
//! A [`ContextBundle`] is a projection: a pure function of the control log
//! up to `through_event` and immutable D6 trees, so anyone can check its
//! digest by folding it again. Bundles name their items by digest, so a
//! worker that holds one bundle needs only the items the next one adds.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::contract::Invariant;
use super::digest::Sha256;
use super::lease::FileLockLease;
use super::text::Text;
use super::wire::{Canonical, DECISION_CAP};

/// A decision, as the supervisor or the owner records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    /// What it decides about.
    pub about: Subject,
    /// The decision, at most [`DECISION_CAP`] bytes.
    pub text: Text<DECISION_CAP>,
    /// The decision it replaces, if any.
    pub supersedes: Supersedes,
}

impl Canonical for DecisionRecord {}

/// What a decision is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Subject {
    /// One mission.
    Mission {
        /// The mission.
        id: i64,
    },
    /// One task.
    Task {
        /// The task.
        id: i64,
    },
    /// The whole fleet.
    Fleet {},
}

/// The decision a new one replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Supersedes {
    /// It replaces none.
    Nothing {},
    /// It replaces this one.
    Decision {
        /// The replaced decision's digest.
        digest: Sha256,
    },
}

/// The shared context of a mission, folded from the control log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBundle {
    /// The mission.
    pub mission: i64,
    /// The last control-log event folded.
    pub through_event: i64,
    /// The digest of the mission's goal.
    pub goal: Sha256,
    /// The mission's invariants.
    pub invariants: BTreeSet<Invariant>,
    /// The digests of the facts established so far.
    pub facts: BTreeSet<Sha256>,
    /// The digests of the decisions in force (none superseded).
    pub decisions: BTreeSet<Sha256>,
    /// The leases other open tasks of the mission hold, so each worker knows
    /// who else edits a shared path.
    pub siblings: BTreeSet<Sibling>,
}

impl Canonical for ContextBundle {}

/// A lease another open task holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sibling {
    /// The task holding it.
    pub task: i64,
    /// The lease.
    pub lease: FileLockLease,
}
