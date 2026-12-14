//! Bounded, deterministic coordinator view projection (`CoordinatorView`).

mod render;

#[cfg(test)]
mod tests;

use serde::Deserialize;
use spawn_core::coord::dag::{DagLeaseKind, DagLeaseSpec};
use spawn_core::coord::{Blocker, LeaseMode, Outcome, Sha256, WAKE_CAP};
use spawn_postgres::PostgresStore;

pub(crate) use render::render;

pub(crate) const DECISIONS: usize = 16;
pub(crate) const MISSIONS: usize = 8;
pub(crate) const OWNER_NOTES: usize = 10;
pub(crate) const TAG: &str = "context ";

const _: () = assert!(OWNER_NOTES == crate::serve::attention::FOR_OWNER_ITEMS);

pub(crate) fn dag_summary(
    inputs: &ViewInputs,
) -> Option<crate::coord_store::dag::LiveDagProjection> {
    let tasks: Vec<crate::coord_store::dag::ViewDagTask> = inputs
        .tasks
        .iter()
        .map(|task| crate::coord_store::dag::ViewDagTask {
            id: task.id,
            predecessor: task.predecessor,
            dependencies: task
                .handoff
                .as_ref()
                .map(ViewHandoff::dependencies)
                .unwrap_or_default(),
            leases: task
                .leases
                .iter()
                .filter_map(|l| {
                    let kind = match l.kind.as_str() {
                        "file" => DagLeaseKind::File,
                        "dir" => DagLeaseKind::Dir,
                        _ => return None,
                    };
                    let mode = match l.mode.as_str() {
                        "exclusive" => LeaseMode::Exclusive,
                        "shared" => LeaseMode::Shared,
                        _ => return None,
                    };
                    Some(DagLeaseSpec {
                        path: l.path.clone(),
                        kind,
                        mode,
                    })
                })
                .collect(),
        })
        .collect();
    crate::coord_store::dag::project_view_dag(&tasks)
}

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
    #[serde(default)]
    pub(crate) owner_notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewTask {
    pub(crate) id: i64,
    pub(crate) mission: i64,
    pub(crate) state: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) revisions: i32,
    #[serde(default)]
    pub(crate) predecessor: Option<i64>,
    #[serde(default)]
    pub(crate) contract: Option<ViewContract>,
    #[serde(default)]
    pub(crate) leases: Vec<ViewLease>,
    #[serde(default)]
    pub(crate) handoff: Option<ViewHandoff>,
    #[serde(default)]
    pub(crate) drift: Option<ViewDrift>,
}

impl ViewTask {
    pub(crate) fn pending_drift(&self) -> Option<&str> {
        self.drift
            .as_ref()
            .filter(|d| !(d.merged && d.action == "rebase"))
            .map(|d| d.action.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewDrift {
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) merged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewContract {
    pub(crate) revision: u32,
    pub(crate) digest: Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewLease {
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewHandoff {
    pub(crate) digest: Sha256,
    pub(crate) outcome: Outcome,
    #[serde(default)]
    pub(crate) open: Vec<Blocker>,
}

impl ViewHandoff {
    pub(crate) fn dependencies(&self) -> Vec<i64> {
        let extra = match &self.outcome {
            Outcome::Blocked { on } => on.as_slice(),
            Outcome::Done {} | Outcome::Failed { .. } => &[],
        };
        let mut tasks: Vec<i64> = extra
            .iter()
            .chain(&self.open)
            .filter_map(|b| match b {
                Blocker::Dependency { task } => Some(*task),
                _ => None,
            })
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        tasks
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewMission {
    pub(crate) id: i64,
    pub(crate) state: String,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoordinatorView {
    pub(crate) text: String,
    pub(crate) digest: Sha256,
}

impl CoordinatorView {
    pub(crate) fn of(inputs: &ViewInputs) -> Self {
        let text = render(inputs);
        debug_assert!(text.len() <= WAKE_CAP, "a view is at most WAKE_CAP bytes");
        let digest = Sha256::of(text.as_bytes());
        Self { text, digest }
    }

    pub(crate) fn read(store: &PostgresStore) -> Result<Self, String> {
        let value = store
            .coordinator_view_inputs()
            .map_err(|e| format!("the coordinator view's inputs: {e}"))?;
        let mut inputs: ViewInputs = serde_json::from_value(value)
            .map_err(|e| format!("the coordinator view's inputs: {e}"))?;
        inputs.owner_notes = crate::serve::attention::supervisor_owner_lines(store);
        let view = Self::of(&inputs);
        if let Ok(cas) = crate::coord_store::cas::ContextCas::locate(None)
            .and_then(|dir| crate::coord_store::cas::ContextCas::open(&dir))
        {
            let _ = cas.put_bytes(view.text.as_bytes());
        }
        Ok(view)
    }

    pub(crate) fn tag(&self) -> String {
        format!("{TAG}{}", self.digest)
    }
}
