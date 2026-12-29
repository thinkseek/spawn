//! The task contract (`task.contracted`): what a task starts from, what it

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::digest::Sha256;
use super::intent::IntentSpec;
use super::lease::FileLockLease;
use super::text::{NonEmpty, Text};
use super::wire::Canonical;
use crate::id::CommitId;

/// Signed parent-split provenance binding a child contract to its parent contract
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ContractSplitRefWire")]
pub struct ContractSplitRef {
    /// Canonical digest of the parent [`TaskContract`] that spawned this task.
    pub parent_contract: Sha256,
    /// Zero-based fission depth of `parent_contract` (`0` for root tasks).
    pub parent_depth: u8,
    /// Positive integer budget held by `parent_contract` when splitting.
    pub parent_budget: u64,
    /// Positive integer budget allocated to this child (`1..=parent_budget`).
    pub allocated_budget: u64,
}

impl ContractSplitRef {
    /// Validate budget invariants: `parent_budget > 0` and `1 <= allocated_budget <= parent_budget`.
    pub fn validate(&self) -> Result<(), String> {
        if self.parent_budget == 0 {
            return Err("parent_budget must be positive".to_string());
        }
        if self.allocated_budget == 0 || self.allocated_budget > self.parent_budget {
            return Err(format!(
                "allocated_budget {} must be in 1..={}",
                self.allocated_budget, self.parent_budget
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContractSplitRefWire {
    parent_contract: Sha256,
    parent_depth: u8,
    parent_budget: u64,
    allocated_budget: u64,
}

impl TryFrom<ContractSplitRefWire> for ContractSplitRef {
    type Error = String;

    fn try_from(wire: ContractSplitRefWire) -> Result<Self, Self::Error> {
        let split = Self {
            parent_contract: wire.parent_contract,
            parent_depth: wire.parent_depth,
            parent_budget: wire.parent_budget,
            allocated_budget: wire.allocated_budget,
        };
        split.validate()?;
        Ok(split)
    }
}

/// A task's contract. Written by the owner or the supervisor when the task
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskContract {
    /// The task it binds.
    pub task: i64,
    /// Its revision; each extension or rewrite is the next one.
    pub revision: u32,
    /// The task's mission.
    pub mission: i64,
    /// The source (repository) the task works on. Leases are checked per
    pub source: Text<200>,
    /// What the task starts from.
    pub base: BaseRef,
    /// What the task is for.
    pub goal: Text<4096>,
    /// What it must not do.
    pub non_goals: Vec<Text<200>>,
    /// The paths it may change.
    pub leases: BTreeSet<FileLockLease>,
    /// What every candidate must keep.
    pub invariants: BTreeSet<Invariant>,
    /// How it is accepted, in order.
    pub acceptance: NonEmpty<Vec<Acceptance>>,
    /// The shared context it was given.
    pub context: ContextRef,
    /// Optional signed parent-split provenance when this task was created via fission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_from: Option<ContractSplitRef>,
    /// Optional structured intent specification verified alongside the contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<IntentSpec>,
}

impl Canonical for TaskContract {}

/// The commit a task starts from, pinned when the task is assigned rather
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseRef {
    /// The commit.
    pub commit: CommitId,
    /// The D6 snapshot that holds it.
    pub snapshot: Sha256,
}

/// The shared context a contract was written against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRef {
    /// The [`ContextBundle`](super::ContextBundle)'s digest.
    pub bundle: Sha256,
    /// The last control-log event the bundle folds.
    pub through_event: i64,
}

/// What every candidate of the task must keep, checked on paths before any
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Invariant {
    /// No path of a protected list changes.
    ProtectedPathsUntouched {
        /// The digest of the protected list.
        list: Sha256,
    },
    /// Every added file is entered in the feature registry.
    RegistryCoversFiles {},
    /// No base test is dropped or renamed.
    BaseTestsKept {},
    /// No build-time code (`build.rs`, `.cargo/`).
    NoBuildTimeCode {},
    /// No path changes outside the task's leases.
    LeasesRespected {},
}

/// One way the task is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Acceptance {
    /// A gate scenario passes.
    Scenario {
        /// The scenario.
        name: Text<200>,
    },
    /// A gate check passes.
    Check {
        /// The check.
        name: Text<200>,
    },
    /// A named test passes.
    Test {
        /// The test.
        name: Text<200>,
    },
    /// A reviewer accepts it.
    Review {},
}

impl Acceptance {
    /// The gate script file names that can give this acceptance's evidence,
    #[must_use]
    pub fn gate_scripts(&self) -> Vec<String> {
        let stem = |name: &Text<200>| {
            let name = name.as_str().trim();
            name.strip_suffix(".sh").unwrap_or(name).to_string()
        };
        match self {
            Self::Scenario { name } => vec![format!("{}.sh", stem(name))],
            Self::Check { name } => {
                let stem = stem(name);
                if stem.starts_with("check-") {
                    vec![format!("{stem}.sh")]
                } else {
                    vec![format!("check-{stem}.sh"), format!("{stem}.sh")]
                }
            }
            Self::Test { .. } => vec!["check-tests.sh".to_string()],
            Self::Review {} => Vec::new(),
        }
    }
}
