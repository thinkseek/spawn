//! Handoffs: what a worker says it did, and what the dispatcher records.
//!
//! The worker writes a [`HandoffDraft`]; only the dispatcher-sealed
//! [`HandoffPacket`] can be recorded. Sealing fills the commit from the
//! checkpoint read with the turn's end, reads every artifact and evidence
//! blob digest from that commit's tree and computes `touched` by Merkle
//! diff, so nothing on record rests on the worker's word. A packet's
//! [`Outcome`] is closed: there is no "in progress" handoff.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::digest::Sha256;
use super::path::RepoPath;
use super::text::{NonEmpty, Text};
use super::wire::Canonical;
use crate::id::CommitId;

/// Workspace-relative path of the contracted task handoff draft.
pub const HANDOFF_PATH: &str = ".spawn/handoff.json";

/// A worker's account of its turn (`.spawn/handoff.json`), unsealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffDraft {
    /// The digest of the contract the worker worked under.
    pub contract: Sha256,
    /// How the turn ended.
    pub outcome: Outcome,
    /// What was done, for the supervisor.
    pub summary: Text<2048>,
    /// What the worker established, each with what shows it.
    pub facts: Vec<DraftFact>,
    /// The files it produced.
    pub artifacts: Vec<RepoPath>,
    /// What is left open.
    pub open: Vec<Blocker>,
}

impl Canonical for HandoffDraft {}

/// A claim of a draft and the evidence the worker cites for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftFact {
    /// The claim.
    pub claim: Text<300>,
    /// What the worker cites.
    pub evidence: EvidenceRef,
}

/// A handoff as recorded on `task.reported`: the draft, sealed against the
/// commit the turn ended on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffPacket {
    /// The task reported on.
    pub task: i64,
    /// The digest of the contract it worked under.
    pub contract: Sha256,
    /// The checkpoint read with the turn's end.
    pub commit: CommitId,
    /// How the turn ended.
    pub outcome: Outcome,
    /// What was done.
    pub summary: Text<2048>,
    /// What was established, with sealed evidence.
    pub facts: Vec<Fact>,
    /// The files produced, with their blob digests at `commit`.
    pub artifacts: Vec<Artifact>,
    /// Every path the task changed from its effective base, by Merkle diff.
    pub touched: BTreeSet<RepoPath>,
    /// What is left open.
    pub open: Vec<Blocker>,
}

impl Canonical for HandoffPacket {}

/// A produced file at the sealed commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// The file.
    pub path: RepoPath,
    /// Its blob digest at the packet's commit.
    pub blob: Sha256,
}

/// A sealed claim. Facts are records of their own: bundles and drift
/// records name them by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    /// The claim.
    pub claim: Text<300>,
    /// What shows it, resolved by the dispatcher.
    pub evidence: Evidence,
}

impl Canonical for Fact {}

/// How a turn ended. Closed: done, blocked or failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// The goal is met.
    Done {},
    /// Work cannot go on until each blocker is cleared.
    Blocked {
        /// What blocks it.
        on: NonEmpty<Vec<Blocker>>,
    },
    /// The goal will not be met.
    Failed {
        /// Why.
        failure: Failure,
    },
}

/// Something a task waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Blocker {
    /// A question only the supervisor or the owner can answer.
    Decision {
        /// The question.
        question: Text<512>,
    },
    /// Paths outside the task's leases that another task holds.
    Lease {
        /// The paths.
        paths: NonEmpty<BTreeSet<RepoPath>>,
    },
    /// Another task that must land first.
    Dependency {
        /// That task.
        task: i64,
    },
    /// Something the environment lacks.
    Environment {
        /// What is missing.
        what: Text<512>,
    },
}

/// Why a task will not meet its goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Failure {
    /// The goal cannot be met as stated.
    Infeasible {
        /// Why not.
        why: Text<1024>,
    },
    /// The task ran out of budget.
    Budget {},
    /// The engine failed.
    Engine {
        /// Its error.
        error: Text<512>,
    },
}

/// The evidence a worker cites in a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceRef {
    /// A file in the turn's commit.
    Blob {
        /// The file.
        path: RepoPath,
    },
    /// A test the worker ran.
    Test {
        /// The test.
        name: Text<200>,
        /// Whether it passed.
        passed: bool,
    },
    /// A check the worker ran.
    Check {
        /// The check.
        name: Text<200>,
        /// Whether it passed.
        passed: bool,
    },
}

/// Evidence as sealed, bound to what it was read from: a cited file carries
/// the blob digest the dispatcher read from the packet's commit, and a test
/// or check names the commit it ran on (the packet's). A [`Fact`] is a
/// record of its own that bundles name by digest, apart from its packet, so
/// the evidence itself has to say what it verified: the same test passing
/// on two commits is two facts, with two digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Evidence {
    /// A file at the packet's commit.
    Blob {
        /// The file.
        path: RepoPath,
        /// Its blob digest there.
        blob: Sha256,
    },
    /// A test the worker ran.
    Test {
        /// The test.
        name: Text<200>,
        /// The commit it ran on.
        commit: CommitId,
        /// Whether it passed.
        passed: bool,
    },
    /// A check the worker ran.
    Check {
        /// The check.
        name: Text<200>,
        /// The commit it ran on.
        commit: CommitId,
        /// Whether it passed.
        passed: bool,
    },
}
