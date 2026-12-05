//! The coordinator view: a bounded, deterministic projection of the log
//! that a supervisor is given instead of unbounded JSON dumps, when a new
//! native session starts ([`crate::supervise::handoff`]) and at its next
//! idle prompt after a compaction (`crate::dispatch`'s `context_view`).
//!
//! It lists the open tasks (state, contract digest and revision, a lease
//! summary, the last handoff's outcome and digest, the drift still
//! waiting for an answer), the active task graph (lineage edges and `Blocker::Dependency`
//! edges), the reviews waiting with their handoff digests, the escalation
//! tags not acknowledged, up to [`DECISIONS`] decisions in force and up to
//! [`MISSIONS`] missions, with explicit counts of everything left out. It
//! renders to at most [`WAKE_CAP`] bytes (`render::render`), generalizing the
//! 4000-byte `GET /api/context/digest`; anything else is one `spawn context
//! show <digest>` away.
//!
//! A projection, not a truth: [`ViewInputs`] is one read of the store
//! (`coordinator_view_inputs`) and [`CoordinatorView::of`] a pure function
//! of it, so the same records give the same bytes and the same digest
//! across folds and restarts. What the supervisor holds is recorded as the
//! command tag `context <digest>`, as `charter <hash>` is.

mod render;

#[cfg(test)]
mod tests;

use serde::Deserialize;
use spawn_core::coord::dag::{DagLeaseKind, DagLeaseSpec};
use spawn_core::coord::{Blocker, LeaseMode, Outcome, Sha256, WAKE_CAP};
use spawn_postgres::PostgresStore;

pub(crate) use render::render;

/// Project live [`ViewInputs`] onto `coord_store::dag::project_view_dag`.
pub(crate) fn dag_summary(
    inputs: &ViewInputs,
) -> Option<crate::coord_store::dag::LiveDagProjection> {
    let tasks: Vec<crate::coord_store::dag::ViewDagTask> = inputs
        .tasks
        .iter()
        .map(|task| {
            let dependencies = task
                .handoff
                .as_ref()
                .map(ViewHandoff::dependencies)
                .unwrap_or_default();
            let leases = task
                .leases
                .iter()
                .filter_map(|lease| {
                    let kind = match lease.kind.as_str() {
                        "file" => DagLeaseKind::File,
                        "dir" => DagLeaseKind::Dir,
                        _ => return None,
                    };
                    let mode = match lease.mode.as_str() {
                        "exclusive" => LeaseMode::Exclusive,
                        "shared" => LeaseMode::Shared,
                        _ => return None,
                    };
                    Some(DagLeaseSpec {
                        path: lease.path.clone(),
                        kind,
                        mode,
                    })
                })
                .collect();
            crate::coord_store::dag::ViewDagTask {
                id: task.id,
                predecessor: task.predecessor,
                dependencies,
                leases,
            }
        })
        .collect();
    crate::coord_store::dag::project_view_dag(&tasks)
}

/// Most decisions in force a view lists.
pub(crate) const DECISIONS: usize = 16;

/// Most missions a view lists.
pub(crate) const MISSIONS: usize = 8;

/// Most `For the owner:` lines a view lists: the same bound as
/// [`crate::serve::attention::FOR_OWNER_ITEMS`], whose extraction feeds
/// [`ViewInputs::owner_notes`].
pub(crate) const OWNER_NOTES: usize = 10;

/// The extraction keeps `FOR_OWNER_ITEMS` lines and the view lists
/// `OWNER_NOTES`; a mismatch would silently truncate what the handoff
/// carries, so the two bounds are pinned equal at compile time.
const _: () = assert!(OWNER_NOTES == crate::serve::attention::FOR_OWNER_ITEMS);

/// What a view folds, as the store reads it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewInputs {
    #[serde(default)]
    pub(crate) tasks: Vec<ViewTask>,
    #[serde(default)]
    pub(crate) decisions: Vec<ViewDecision>,
    #[serde(default)]
    pub(crate) missions: Vec<ViewMission>,
    #[serde(default)]
    pub(crate) escalations: Vec<String>,
    /// The supervisor's last `For the owner:` lines, newest first and
    /// deduplicated, as [`crate::serve::attention::supervisor_owner_lines`]
    /// reads them from its transcript tail (or the judgement's screen tail):
    /// what it already told the owner, so a fresh native session after a
    /// handoff or compaction does not repeat them (issue #423). The store's
    /// `coordinator_view_inputs` statement does not read the transcript, so
    /// its JSON omits this field and `#[serde(default)]` keeps old input
    /// deserializing.
    #[serde(default)]
    pub(crate) owner_notes: Vec<String>,
}

/// An open task.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewTask {
    pub(crate) id: i64,
    pub(crate) mission: i64,
    pub(crate) state: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) revisions: i32,
    /// The task it re-issues, continues or re-assigns.
    #[serde(default)]
    pub(crate) predecessor: Option<i64>,
    #[serde(default)]
    pub(crate) contract: Option<ViewContract>,
    #[serde(default)]
    pub(crate) leases: Vec<ViewLease>,
    #[serde(default)]
    pub(crate) handoff: Option<ViewHandoff>,
    /// The drift the dispatcher answers under the task's contract: a
    /// replan first, else the latest.
    #[serde(default)]
    pub(crate) drift: Option<ViewDrift>,
}

impl ViewTask {
    /// The action of its drift still waiting for an answer: none once a
    /// rebase it asked for was merged (`base_merged` or `merge.conflicted`
    /// since).
    pub(crate) fn pending_drift(&self) -> Option<&str> {
        self.drift
            .as_ref()
            .filter(|drift| !(drift.merged && drift.action == "rebase"))
            .map(|drift| drift.action.as_str())
    }
}

/// A task's drift, as the view reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewDrift {
    /// `refresh_facts`, `rebase` or `replan`.
    pub(crate) action: String,
    /// Main was merged into the task's branch since.
    #[serde(default)]
    pub(crate) merged: bool,
}

/// A task's latest contract.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewContract {
    pub(crate) revision: u32,
    pub(crate) digest: Sha256,
}

/// A lease, as `coord_leases` holds it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewLease {
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) mode: String,
}

/// A task's latest sealed handoff.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewHandoff {
    pub(crate) digest: Sha256,
    pub(crate) outcome: Outcome,
    #[serde(default)]
    pub(crate) open: Vec<Blocker>,
}

impl ViewHandoff {
    /// The tasks it waits on: `Dependency` blockers of its outcome and of
    /// what it left open, each once, in order.
    pub(crate) fn dependencies(&self) -> Vec<i64> {
        let named = match &self.outcome {
            Outcome::Blocked { on } => on.iter().chain(&self.open).collect::<Vec<_>>(),
            Outcome::Done {} | Outcome::Failed { .. } => self.open.iter().collect(),
        };
        let mut tasks: Vec<i64> = named
            .into_iter()
            .filter_map(|blocker| match blocker {
                Blocker::Dependency { task } => Some(*task),
                _ => None,
            })
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        tasks
    }
}

/// A decision in force.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewDecision {
    pub(crate) digest: Sha256,
    pub(crate) about: String,
    #[serde(default)]
    pub(crate) about_id: Option<i64>,
    pub(crate) text: String,
    pub(crate) event: i64,
}

/// An open or active mission.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewMission {
    pub(crate) id: i64,
    pub(crate) state: String,
    pub(crate) text: String,
}

/// A rendered view and its digest, the `context <digest>` its holder is
/// tagged with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoordinatorView {
    pub(crate) text: String,
    pub(crate) digest: Sha256,
}

impl CoordinatorView {
    /// The view of `inputs`: at most [`WAKE_CAP`] bytes.
    pub(crate) fn of(inputs: &ViewInputs) -> Self {
        let text = render(inputs);
        debug_assert!(text.len() <= WAKE_CAP, "a view is at most WAKE_CAP bytes");
        let digest = Sha256::of(text.as_bytes());
        Self { text, digest }
    }

    /// The view of the store now; its bytes kept in the context store when
    /// one is found (`spawn context show <digest>` then serves them), which
    /// never fails the read.
    pub(crate) fn read(store: &PostgresStore) -> Result<Self, String> {
        let value = store
            .coordinator_view_inputs()
            .map_err(|error| format!("the coordinator view's inputs: {error}"))?;
        let mut inputs: ViewInputs = serde_json::from_value(value)
            .map_err(|error| format!("the coordinator view's inputs: {error}"))?;
        // The one statement above folds the log's tables; the supervisor's
        // spoken `For the owner:` lines live in its transcript/screen tail
        // and are read best-effort by the same extraction as /api/attention
        // (issue #423). The helper returns an empty list on any failure.
        inputs.owner_notes = crate::serve::attention::supervisor_owner_lines(store);
        let view = Self::of(&inputs);
        if let Ok(cas) = crate::coord_store::cas::ContextCas::locate(None)
            .and_then(|dir| crate::coord_store::cas::ContextCas::open(&dir))
        {
            let _ = cas.put_bytes(view.text.as_bytes());
        }
        Ok(view)
    }

    /// The tag a command typing this view files: `context <digest>`.
    pub(crate) fn tag(&self) -> String {
        format!("{TAG}{}", self.digest)
    }
}

/// What a coordinator view's input files with its command.
pub(crate) const TAG: &str = "context ";
