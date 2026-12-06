//! Pure admission rules for splitting one resident task into subtasks.
//!
//! A split is proposed as `.spawn/split.json`; this module never reads that
//! file or the database. Callers parse the proposal and fold the parent's
//! lineage, leases, live siblings and daily budget into [`FissionContext`].
//! Admission is deliberately deterministic and fail-closed: any malformed
//! input, uncovered lease, collision or non-finite budget value refuses the
//! whole split.

use serde::{Deserialize, Serialize};

use super::lease::{FileLockLease, LeaseMode, LeasePath, leases_conflict};
use super::text::Text;

/// Maximum number of parent-to-child rounds below a root resident.
pub const MAX_FISSION_DEPTH: u8 = 2;
/// Maximum number of children in one split proposal.
pub const MAX_CHILDREN_PER_SPLIT: usize = 4;
/// Maximum number of live subtasks attributed to one root resident.
pub const MAX_ACTIVE_SUBTASKS_PER_RESIDENT: usize = 8;
/// Exact commit-message line that records an unresolved remote merge.
pub const CONFLICT_TRAILER: &str = "Spawn-Remote-Merge: conflicted";

/// Bytes allowed for a resident identifier.
pub const RESIDENT_ID_CAP: usize = 200;
/// Bytes allowed for a proposed subtask title.
pub const SPLIT_TITLE_CAP: usize = 200;
/// Bytes allowed for a proposed subtask brief.
pub const SPLIT_BRIEF_CAP: usize = 4096;

/// The lineages a task can have. A root has no parent task or split round;
/// those facts exist only once a task is a subtask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Lineage {
    /// The original task owned by a persistent resident.
    Root {
        /// The root resident's stable identifier.
        resident_id: Text<RESIDENT_ID_CAP>,
    },
    /// A task created by splitting its parent.
    SubTask {
        /// The task this subtask was split from.
        parent_task_id: u64,
        /// The root resident at the top of this split tree.
        root_resident_id: Text<RESIDENT_ID_CAP>,
        /// Distance from the root; the first split produces depth 1.
        depth: u8,
        /// The parent's split round.
        split_round: u32,
    },
}

impl Lineage {
    /// Distance from the root resident.
    pub fn depth(&self) -> u8 {
        match self {
            Self::Root { .. } => 0,
            Self::SubTask { depth, .. } => *depth,
        }
    }

    /// The root resident shared by every task in this split tree.
    pub fn root_resident_id(&self) -> &Text<RESIDENT_ID_CAP> {
        match self {
            Self::Root { resident_id } => resident_id,
            Self::SubTask {
                root_resident_id, ..
            } => root_resident_id,
        }
    }
}

/// The strict `.spawn/split.json` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitProposal {
    /// Estimated cost of executing all proposed children, in USD.
    pub estimated_cost_usd: f64,
    /// The proposed subtasks. Parsing requires at least one child; admission
    /// enforces the 1–4 child cap.
    pub children: Vec<SubTaskProposal>,
}

/// One child in a split proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubTaskProposal {
    /// Short task title.
    pub title: Text<SPLIT_TITLE_CAP>,
    /// Self-contained task brief.
    pub brief: Text<SPLIT_BRIEF_CAP>,
    /// Leases the child needs. Every child requires at least one.
    pub leases: Vec<FileLockLease>,
}

/// Why a split proposal could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SplitError {
    /// Malformed JSON, an unknown field, a wrong type, or an invalid bounded
    /// string or repository path.
    #[error("split proposal JSON refused: {0}")]
    Parse(String),
    /// `children` was empty.
    #[error("split proposal must contain at least one child")]
    EmptyChildren,
    /// One child had no leases; the index is zero-based.
    #[error("child {child} in split proposal has no leases")]
    EmptyLeases {
        /// Zero-based child index.
        child: usize,
    },
    /// The estimated cost was NaN, infinite or negative.
    #[error("estimated cost must be finite and non-negative")]
    InvalidEstimatedCost,
}

/// The folded facts admission reads. The caller is responsible for taking a
/// consistent snapshot; this type owns no handles and performs no IO.
#[derive(Debug, Clone, PartialEq)]
pub struct FissionContext {
    /// The splitting task's lineage.
    pub lineage: Lineage,
    /// The splitting task's parent commit message.
    pub parent_commit_message: String,
    /// Leases held by the parent task; every child lease must fit inside one.
    pub parent_leases: Vec<FileLockLease>,
    /// Leases held by other live tasks that may still be running.
    pub active_sibling_leases: Vec<FileLockLease>,
    /// Number of live subtasks already attributed to the root resident.
    pub active_subtasks_for_resident: usize,
    /// The resident or mission's positive daily budget in USD.
    pub daily_budget_usd: f64,
    /// Amount already spent today in USD.
    pub daily_spend_usd: f64,
}

/// A split that passed every admission invariant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmittedSplit {
    /// Depth each newly created child will have.
    pub next_depth: u8,
    /// The admitted children, in proposal order.
    pub children: Vec<SubTaskProposal>,
    /// The proposal's total estimated cost in USD.
    pub estimated_cost_usd: f64,
    /// Existing spend plus this proposal's estimate.
    pub projected_daily_spend_usd: f64,
}

/// A budget field that failed finite/non-negative validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetField {
    /// `FissionContext::daily_budget_usd`.
    DailyBudget,
    /// `FissionContext::daily_spend_usd`.
    DailySpend,
    /// `SplitProposal::estimated_cost_usd`.
    EstimatedCost,
}

/// Why a split was refused. Each variant identifies the failing invariant and
/// carries enough indexes and leases to produce a precise operator message.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitRejection {
    /// Invariant 1: the parent carries an unresolved-conflict trailer line.
    ParentMergeConflicted,
    /// Invariant 2: the next depth would overflow or exceed the cap.
    DepthLimitExceeded {
        /// The parent's current depth.
        current_depth: u8,
        /// The maximum permitted depth.
        max_depth: u8,
    },
    /// Invariant 3: the proposal had zero or more than four children.
    ChildCountOutOfRange {
        /// Proposed child count.
        count: usize,
        /// Inclusive minimum (one).
        min: usize,
        /// Inclusive maximum ([`MAX_CHILDREN_PER_SPLIT`]).
        max: usize,
    },
    /// Invariant 4: existing live subtasks plus this split exceed the cap.
    ResidentSubtaskCapExceeded {
        /// Existing live subtask count.
        active: usize,
        /// Children requested by this proposal.
        requested: usize,
        /// Maximum live subtasks per resident.
        max: usize,
    },
    /// Invariant 5: a proposed child had an empty lease list.
    EmptyChildLeases {
        /// Zero-based child index.
        child: usize,
    },
    /// Invariant 5: no parent lease covers and permits this child lease.
    UncoveredChildLease {
        /// Zero-based child index.
        child: usize,
        /// The rejected child lease.
        lease: FileLockLease,
    },
    /// Invariant 6: leases belonging to two different proposed children
    /// conflict. Two leases of one child are intentionally not compared.
    CrossChildLeaseConflict {
        /// Lower zero-based child index.
        left_child: usize,
        /// Higher zero-based child index.
        right_child: usize,
        /// The lower-index child's conflicting lease.
        left_lease: FileLockLease,
        /// The higher-index child's conflicting lease.
        right_lease: FileLockLease,
    },
    /// Invariant 6: a proposed child lease conflicts with an existing live
    /// sibling lease.
    ActiveSiblingLeaseConflict {
        /// Zero-based proposed child index.
        child: usize,
        /// The proposed lease.
        child_lease: FileLockLease,
        /// The already-active lease.
        sibling_lease: FileLockLease,
    },
    /// Invariant 7: a budget amount was NaN or infinite.
    NonFiniteBudget {
        /// Which amount was invalid.
        field: BudgetField,
    },
    /// Invariant 7: a budget amount was negative.
    NegativeBudget {
        /// Which amount was invalid.
        field: BudgetField,
    },
    /// Invariant 7: the daily budget is not a positive finite amount. The
    /// sign/finite pass above already rejects NaN/infinity as
    /// [`SplitRejection::NonFiniteBudget`] and every negative value,
    /// including negative zero `-0.0` (`f64::is_sign_negative`), as
    /// [`SplitRejection::NegativeBudget`]; this arm therefore fires for
    /// positive zero `+0.0` (and any non-negative value `<= 0.0` that
    /// survives that pass). A smallest positive subnormal
    /// (`f64::from_bits(1)`) is strictly greater than `0.0` and is a valid
    /// (if tiny) budget.
    DailyBudgetNotPositive {
        /// The supplied daily budget.
        budget_usd: f64,
    },
    /// Invariant 7: existing spend plus the estimate exceeds the budget.
    BudgetExceeded {
        /// The daily budget in USD.
        budget_usd: f64,
        /// Amount already spent in USD.
        spend_usd: f64,
        /// Proposed additional cost in USD.
        estimated_cost_usd: f64,
        /// `spend_usd + estimated_cost_usd`.
        projected_spend_usd: f64,
    },
}

/// Parse strict `.spawn/split.json` bytes. The input is a UTF-8 Rust string;
/// serde rejects malformed JSON and every unknown field. Semantic checks here
/// cover empty children, empty child lease lists and the estimated-cost
/// boundary. The four-child cap remains an admission invariant so callers
/// can distinguish an oversized but otherwise parseable proposal.
pub fn parse_split_json(raw: &str) -> Result<SplitProposal, SplitError> {
    let proposal: SplitProposal =
        serde_json::from_str(raw).map_err(|error| SplitError::Parse(error.to_string()))?;

    if proposal.children.is_empty() {
        return Err(SplitError::EmptyChildren);
    }
    for (child, proposal) in proposal.children.iter().enumerate() {
        if proposal.leases.is_empty() {
            return Err(SplitError::EmptyLeases { child });
        }
    }
    if !proposal.estimated_cost_usd.is_finite() || proposal.estimated_cost_usd.is_sign_negative() {
        return Err(SplitError::InvalidEstimatedCost);
    }
    Ok(proposal)
}

/// Whether `child` is fully contained by `parent` and its mode is no stronger.
///
/// A directory parent covers files and nested directories. A file parent
/// covers only the same file and can never cover a directory child, even when
/// both roots have the same [`RepoPath`](super::path::RepoPath). An exclusive
/// child needs an exclusive parent; shared children fit either parent mode.
pub fn lease_subset_of(child: &FileLockLease, parent: &FileLockLease) -> bool {
    let path_covered = parent.path.covers(child.path.root())
        && !matches!(
            (&parent.path, &child.path),
            (LeasePath::File(_), LeasePath::Dir(_))
        );
    let mode_covered = child.mode == LeaseMode::Shared || parent.mode == LeaseMode::Exclusive;
    path_covered && mode_covered
}

/// Admit a split if all seven safety invariants hold, in their listed order.
/// No state is changed and no IDs are allocated; the returned value is an
/// owned admission receipt for the caller's persistence step.
pub fn admit_split(
    ctx: &FissionContext,
    proposal: &SplitProposal,
) -> Result<AdmittedSplit, SplitRejection> {
    if has_conflict_trailer(&ctx.parent_commit_message) {
        return Err(SplitRejection::ParentMergeConflicted);
    }

    let current_depth = ctx.lineage.depth();
    let next_depth = current_depth
        .checked_add(1)
        .ok_or(SplitRejection::DepthLimitExceeded {
            current_depth,
            max_depth: MAX_FISSION_DEPTH,
        })?;
    if next_depth > MAX_FISSION_DEPTH {
        return Err(SplitRejection::DepthLimitExceeded {
            current_depth,
            max_depth: MAX_FISSION_DEPTH,
        });
    }

    let count = proposal.children.len();
    if count == 0 || count > MAX_CHILDREN_PER_SPLIT {
        return Err(SplitRejection::ChildCountOutOfRange {
            count,
            min: 1,
            max: MAX_CHILDREN_PER_SPLIT,
        });
    }

    let active_with_children = ctx.active_subtasks_for_resident.checked_add(count);
    if active_with_children.is_none_or(|total| total > MAX_ACTIVE_SUBTASKS_PER_RESIDENT) {
        return Err(SplitRejection::ResidentSubtaskCapExceeded {
            active: ctx.active_subtasks_for_resident,
            requested: count,
            max: MAX_ACTIVE_SUBTASKS_PER_RESIDENT,
        });
    }

    for (child_index, child) in proposal.children.iter().enumerate() {
        if child.leases.is_empty() {
            return Err(SplitRejection::EmptyChildLeases { child: child_index });
        }
        for lease in &child.leases {
            if !ctx
                .parent_leases
                .iter()
                .any(|parent| lease_subset_of(lease, parent))
            {
                return Err(SplitRejection::UncoveredChildLease {
                    child: child_index,
                    lease: lease.clone(),
                });
            }
        }
    }

    for left_index in 0..count {
        for right_index in (left_index + 1)..count {
            for left_lease in &proposal.children[left_index].leases {
                for right_lease in &proposal.children[right_index].leases {
                    if leases_conflict(left_lease, right_lease) {
                        return Err(SplitRejection::CrossChildLeaseConflict {
                            left_child: left_index,
                            right_child: right_index,
                            left_lease: left_lease.clone(),
                            right_lease: right_lease.clone(),
                        });
                    }
                }
            }
        }
    }

    for (child_index, child) in proposal.children.iter().enumerate() {
        for child_lease in &child.leases {
            if let Some(sibling_lease) = ctx
                .active_sibling_leases
                .iter()
                .find(|sibling| leases_conflict(child_lease, sibling))
            {
                return Err(SplitRejection::ActiveSiblingLeaseConflict {
                    child: child_index,
                    child_lease: child_lease.clone(),
                    sibling_lease: sibling_lease.clone(),
                });
            }
        }
    }

    validate_budget(ctx, proposal.estimated_cost_usd)?;
    let projected_spend_usd = ctx.daily_spend_usd + proposal.estimated_cost_usd;
    if exact_sum_exceeds(
        ctx.daily_spend_usd,
        proposal.estimated_cost_usd,
        ctx.daily_budget_usd,
    ) {
        return Err(SplitRejection::BudgetExceeded {
            budget_usd: ctx.daily_budget_usd,
            spend_usd: ctx.daily_spend_usd,
            estimated_cost_usd: proposal.estimated_cost_usd,
            projected_spend_usd,
        });
    }

    Ok(AdmittedSplit {
        next_depth,
        children: proposal.children.clone(),
        estimated_cost_usd: proposal.estimated_cost_usd,
        projected_daily_spend_usd: projected_spend_usd,
    })
}

/// Exact comparison `(spend + estimate) > budget` for finite non-negative
/// IEEE-754 `f64` values via Knuth's TwoSum error-free transformation so
/// an exact overage that rounds down to `budget` cannot pass admission.
fn exact_sum_exceeds(spend: f64, estimate: f64, budget: f64) -> bool {
    if spend > budget || estimate > budget {
        return true;
    }
    let sum = spend + estimate;
    if !sum.is_finite() || sum > budget {
        return true;
    }
    if sum < budget {
        return false;
    }
    let v = sum - spend;
    let err = (spend - (sum - v)) + (estimate - v);
    err > 0.0
}

fn has_conflict_trailer(commit_message: &str) -> bool {
    commit_message
        .lines()
        .map(str::trim_end)
        .any(|line| line == CONFLICT_TRAILER)
}

fn validate_budget(ctx: &FissionContext, estimated_cost_usd: f64) -> Result<(), SplitRejection> {
    for (field, value) in [
        (BudgetField::DailyBudget, ctx.daily_budget_usd),
        (BudgetField::DailySpend, ctx.daily_spend_usd),
        (BudgetField::EstimatedCost, estimated_cost_usd),
    ] {
        if !value.is_finite() {
            return Err(SplitRejection::NonFiniteBudget { field });
        }
        if value.is_sign_negative() {
            return Err(SplitRejection::NegativeBudget { field });
        }
    }
    if ctx.daily_budget_usd <= 0.0 {
        return Err(SplitRejection::DailyBudgetNotPositive {
            budget_usd: ctx.daily_budget_usd,
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/fission.rs"]
mod fission_tests;
