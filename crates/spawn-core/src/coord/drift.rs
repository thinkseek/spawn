//! Drift records (`task.drifted`): what a move under an open task means for
//! it, decided when the move happens rather than at the task's gate.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::digest::Sha256;
use super::error::CoordError;
use super::path::RepoPath;
use super::text::NonEmpty;
use super::wire::Canonical;
use crate::id::CommitId;

/// One task's drift: what moved, and what the dispatcher is to do about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriftRecord {
    /// The open task that drifted.
    pub task: i64,
    /// The digest of the contract it works under.
    pub contract: Sha256,
    /// What moved.
    pub cause: DriftCause,
    /// What the dispatcher does.
    pub action: DriftAction,
}

impl Canonical for DriftRecord {}

/// What moved under a task. Each cause names the event that triggered it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DriftCause {
    /// Main moved: a landing (`task.landed`) or the owner (`source.moved`).
    MainMoved {
        /// Main before.
        from: CommitId,
        /// Main after.
        to: CommitId,
        /// The event that moved it.
        event: i64,
    },
    /// A sibling task checkpointed a path the task leases or touched.
    SiblingTouched {
        /// The sibling.
        task: i64,
        /// Its checkpoint.
        commit: CommitId,
        /// The checkpoint's `artifact.committed` event.
        event: i64,
    },
}

/// What a drift asks of the dispatcher, from least to most disruptive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DriftAction {
    /// Only files the task's facts cite changed: name the new bundle.
    RefreshFacts {
        /// The digests of the facts whose cited file changed.
        stale: NonEmpty<BTreeSet<Sha256>>,
    },
    /// Leased or touched paths changed and every one merges cleanly: merge
    /// main at the next idle prompt.
    Rebase {
        /// The overlapping paths.
        paths: NonEmpty<BTreeSet<RepoPath>>,
    },
    /// An overlapping path conflicts, or falls under an exclusive lease: type
    /// nothing more and ask the supervisor for a new revision or a cancel.
    Replan(Replan),
}

/// The paths a replan names: the overlapping ones, and those of them that
/// conflict or are held exclusively. Its fields are private and every way
/// in, the wire included, goes through [`Replan::new`], so `conflicts` is
/// always a subset of `paths`. On the wire it is the variant's two fields,
/// `paths` and `conflicts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ReplanFields")]
pub struct Replan {
    paths: NonEmpty<BTreeSet<RepoPath>>,
    conflicts: NonEmpty<BTreeSet<RepoPath>>,
}

impl Replan {
    /// The replan of the overlapping `paths`, naming `conflicts` among them;
    /// refused when a conflict is not one of `paths`.
    pub fn new(
        paths: NonEmpty<BTreeSet<RepoPath>>,
        conflicts: NonEmpty<BTreeSet<RepoPath>>,
    ) -> Result<Self, CoordError> {
        if !conflicts.is_subset(&paths) {
            return Err(CoordError::Invalid {
                what: "replan",
                reason: "a conflict that is not one of its overlapping paths",
            });
        }
        Ok(Self { paths, conflicts })
    }

    /// The overlapping paths.
    pub fn paths(&self) -> &NonEmpty<BTreeSet<RepoPath>> {
        &self.paths
    }

    /// Those of them that conflict or are held exclusively.
    pub fn conflicts(&self) -> &NonEmpty<BTreeSet<RepoPath>> {
        &self.conflicts
    }
}

/// A [`Replan`] as parsed, before [`Replan::new`] checks it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplanFields {
    paths: NonEmpty<BTreeSet<RepoPath>>,
    conflicts: NonEmpty<BTreeSet<RepoPath>>,
}

impl TryFrom<ReplanFields> for Replan {
    type Error = CoordError;

    fn try_from(fields: ReplanFields) -> Result<Self, CoordError> {
        Self::new(fields.paths, fields.conflicts)
    }
}
