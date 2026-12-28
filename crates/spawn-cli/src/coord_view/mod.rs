//! Bounded, deterministic coordinator view projection (`CoordinatorView`).

mod render;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use spawn_core::coord::{
    Blocker, FileLockLease, LeaseMode, LeasePath, Outcome, RepoPath, Sha256, WAKE_CAP,
    leases_conflict,
};
use spawn_postgres::PostgresStore;

pub(crate) use render::render;

pub(crate) const DECISIONS: usize = 16;
pub(crate) const MISSIONS: usize = 8;
pub(crate) const OWNER_NOTES: usize = 10;
pub(crate) const TAG: &str = "context ";
const MAX_VIEW_DAG_TASKS: usize = 240;

const _: () = assert!(OWNER_NOTES == crate::serve::attention::FOR_OWNER_ITEMS);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LiveDagProjection {
    pub(crate) node_count: usize,
    pub(crate) truncated_tasks: usize,
    pub(crate) wave_count: usize,
    pub(crate) max_wave_width: usize,
    pub(crate) critical_path_len: usize,
    pub(crate) critical_path_tasks: Vec<i64>,
    pub(crate) waves: Vec<Vec<i64>>,
    pub(crate) lease_conflicts: Vec<(i64, i64)>,
}

fn reaches(from: i64, target: i64, edges: &BTreeMap<i64, BTreeSet<i64>>) -> bool {
    let (mut seen, mut queue) = (BTreeSet::new(), VecDeque::from([from]));
    while let Some(cur) = queue.pop_front() {
        if cur == target {
            return true;
        }
        if seen.insert(cur)
            && let Some(nexts) = edges.get(&cur)
        {
            queue.extend(nexts.iter().copied().filter(|n| !seen.contains(n)));
        }
    }
    false
}

fn parse_view_lease(l: &ViewLease) -> Option<FileLockLease> {
    let repo_path = RepoPath::new(&l.path).ok()?;
    let path = match l.kind.as_str() {
        "file" => LeasePath::File(repo_path),
        "dir" => LeasePath::Dir(repo_path),
        _ => return None,
    };
    let mode = match l.mode.as_str() {
        "exclusive" => LeaseMode::Exclusive,
        "shared" => LeaseMode::Shared,
        _ => return None,
    };
    Some(FileLockLease { path, mode })
}

fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter()
        .any(|l| right.iter().any(|r| leases_conflict(l, r)))
}

fn longest_path_for(
    id: i64,
    waits_on: &BTreeMap<i64, BTreeSet<i64>>,
    memo: &mut BTreeMap<i64, Vec<i64>>,
) -> Vec<i64> {
    if let Some(cached) = memo.get(&id) {
        return cached.clone();
    }
    let mut best: Vec<i64> = Vec::new();
    if let Some(deps) = waits_on.get(&id) {
        for &dep in deps {
            let cand = longest_path_for(dep, waits_on, memo);
            if cand.len() > best.len() || (cand.len() == best.len() && cand < best) {
                best = cand;
            }
        }
    }
    best.push(id);
    memo.insert(id, best.clone());
    best
}

pub(crate) fn dag_summary(inputs: &ViewInputs) -> Option<LiveDagProjection> {
    if inputs.tasks.is_empty() {
        return None;
    }
    let mut sorted: Vec<&ViewTask> = inputs.tasks.iter().collect();
    sorted.sort_by_key(|t| t.id);
    sorted.dedup_by_key(|t| t.id);
    let truncated_tasks = sorted.len().saturating_sub(MAX_VIEW_DAG_TASKS);
    sorted.truncate(MAX_VIEW_DAG_TASKS);
    let included: BTreeSet<i64> = sorted.iter().map(|t| t.id).collect();
    let mut waits_on: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for &task in &sorted {
        let deps = task
            .handoff
            .as_ref()
            .map(ViewHandoff::dependencies)
            .unwrap_or_default();
        let raw_deps: BTreeSet<i64> = task
            .predecessor
            .into_iter()
            .chain(deps)
            .filter(|&d| d != task.id && included.contains(&d))
            .collect();
        for dep in raw_deps {
            if !reaches(dep, task.id, &waits_on) {
                waits_on.entry(task.id).or_default().insert(dep);
            }
        }
    }
    let leases: Vec<Vec<FileLockLease>> = sorted
        .iter()
        .map(|t| t.leases.iter().filter_map(parse_view_lease).collect())
        .collect();
    let mut lease_conflicts = Vec::new();
    for i in 0..sorted.len() {
        for j in (i + 1)..sorted.len() {
            if leases_overlap(&leases[i], &leases[j]) {
                lease_conflicts.push((sorted[i].id, sorted[j].id));
            }
        }
    }
    let mut remaining: Vec<usize> = (0..sorted.len()).collect();
    let mut completed = BTreeSet::new();
    let mut waves = Vec::new();
    while !remaining.is_empty() {
        let mut placed: Vec<usize> = Vec::new();
        for &idx in &remaining {
            let id = sorted[idx].id;
            let ready = waits_on
                .get(&id)
                .is_none_or(|deps| deps.iter().all(|d| completed.contains(d)));
            if ready
                && !placed
                    .iter()
                    .any(|&p| leases_overlap(&leases[idx], &leases[p]))
            {
                placed.push(idx);
            }
        }
        debug_assert!(!placed.is_empty(), "acyclic view always has a ready task");
        let wave_ids: Vec<i64> = placed.iter().map(|&idx| sorted[idx].id).collect();
        completed.extend(wave_ids.iter().copied());
        remaining.retain(|idx| !completed.contains(&sorted[*idx].id));
        waves.push(wave_ids);
    }
    let mut memo = BTreeMap::new();
    let mut critical_path_tasks: Vec<i64> = Vec::new();
    for &task in &sorted {
        let cand = longest_path_for(task.id, &waits_on, &mut memo);
        if cand.len() > critical_path_tasks.len()
            || (cand.len() == critical_path_tasks.len() && cand < critical_path_tasks)
        {
            critical_path_tasks = cand;
        }
    }
    let max_wave_width = waves.iter().map(Vec::len).max().unwrap_or(0);
    Some(LiveDagProjection {
        node_count: sorted.len(),
        truncated_tasks,
        wave_count: waves.len(),
        max_wave_width,
        critical_path_len: critical_path_tasks.len(),
        critical_path_tasks,
        waves,
        lease_conflicts,
    })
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
