//! Work stealing: idle pool residents take the oldest stealable queued task from busy peers.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use crate::deliver::{Resident, TaskRow, Work};

pub(crate) const ENV: &str = "SPAWN_WORK_STEALING";
const BY: &str = "spawn-dispatch";
const REASON: &str = "oldest queued task of a busy pool member";

pub(crate) fn enabled(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

fn holds_the_worker(task: &TaskRow) -> bool {
    matches!(
        task.state,
        TaskState::Delivered | TaskState::Reported | TaskState::Revise | TaskState::Landing
    ) || (task.state == TaskState::Accepted && task.gated)
}

fn untold(work: &Work, session: &str) -> bool {
    work.cancelled
        .iter()
        .any(|c| !c.told && c.session_id == session)
}

fn idle(work: &Work, resident: &Resident) -> bool {
    !untold(work, &resident.session_id)
        && !work.tasks.iter().any(|t| {
            t.session_id == resident.session_id
                && (t.state == TaskState::Assigned || holds_the_worker(t))
        })
}

fn queued(work: &Work, task: &TaskRow) -> bool {
    let s = task.session_id.as_str();
    untold(work, s)
        || work.tasks.iter().any(|o| {
            o.id != task.id
                && o.session_id == s
                && (holds_the_worker(o) || (o.state == TaskState::Assigned && o.id < task.id))
        })
}

fn stealable(work: &Work, task: &TaskRow) -> bool {
    task.kind == "resident"
        && task.state == TaskState::Assigned
        && task.revisions == 0
        && task.pin == crate::deliver::TaskPin::Unpinned
        && matches!(task.mission_state.as_str(), "open" | "active")
        && !task.mission_halted
        && !work.paused(task.mission_id)
        && queued(work, task)
}

pub(crate) fn choices(work: &Work) -> Vec<(String, Vec<i64>)> {
    let pool_of: BTreeMap<&str, &str> = work
        .residents
        .iter()
        .filter_map(|r| Some((r.agent_id.as_str(), r.pool.as_deref()?)))
        .collect();
    let mut members: BTreeMap<&str, Vec<&Resident>> = BTreeMap::new();
    for r in &work.residents {
        if let Some(pool) = r.pool.as_deref()
            && r.state == "approved"
        {
            members.entry(pool).or_default().push(r);
        }
    }
    let mut tries = Vec::new();
    for (pool, mut residents) in members {
        let mut candidates: Vec<&TaskRow> = work
            .tasks
            .iter()
            .filter(|t| pool_of.get(t.agent_id.as_str()) == Some(&pool) && stealable(work, t))
            .collect();
        candidates.sort_by_key(|t| t.id);
        residents.sort_by(|a, b| a.name.cmp(&b.name));
        for r in residents.into_iter().filter(|r| idle(work, r)) {
            tries.push((
                r.name.clone(),
                candidates
                    .iter()
                    .filter(|t| t.session_id != r.session_id)
                    .map(|t| t.id)
                    .collect(),
            ));
        }
    }
    tries
}

fn attempt(
    tries: &[(String, Vec<i64>)],
    lines: &mut Vec<String>,
    mut steal: impl FnMut(i64, &str) -> Result<String, String>,
) -> Vec<(i64, String)> {
    let mut moved: BTreeSet<i64> = BTreeSet::new();
    let mut won = Vec::new();
    for (to, tasks) in tries {
        for &task in tasks {
            if moved.contains(&task) {
                continue;
            }
            match steal(task, to) {
                Ok(where_) => {
                    lines.push(format!("dispatch: task #{task} stolen {where_}"));
                    moved.insert(task);
                    won.push((task, to.clone()));
                    break;
                }
                Err(error) => lines.push(format!(
                    "dispatch: task #{task} not stolen by {to}: {error}"
                )),
            }
        }
    }
    won
}

pub(crate) fn run(store: &PostgresStore, work: &Work, lines: &mut Vec<String>) -> bool {
    !attempt(&choices(work), lines, |task, to| {
        let answer = store
            .task_steal(task, to, BY, Some(REASON))
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "from {} to {}",
            answer["from_session"].as_str().unwrap_or("?"),
            answer["to_session"].as_str().unwrap_or("?")
        ))
    })
    .is_empty()
}

#[cfg(test)]
mod tests {
    use super::{attempt, choices, enabled};
    use crate::deliver::{Resident, TaskPlacement, TaskRow, Work};
    use serde_json::json;

    fn resident(name: &str, pool: Option<&str>, state: &str) -> Resident {
        Resident {
            name: name.into(),
            agent_id: format!("agent_resident_{name}"),
            session_id: format!("session_resident_{name}"),
            state: state.into(),
            pool: pool.map(str::to_string),
        }
    }

    fn task(id: i64, worker: &str, state: &str, halted: bool) -> TaskRow {
        serde_json::from_value(json!({
            "id": id, "mission_id": 1, "kind": "resident",
            "agent_id": format!("agent_resident_{worker}"),
            "session_id": format!("session_resident_{worker}"),
            "brief": format!("task {id}"), "state": state, "revisions": 0,
            "mission_text": "m", "resident": worker, "mission_halted": halted
        }))
        .unwrap()
    }

    #[test]
    fn work_stealing_pool_ordering_halted_skip_and_toggle_contract() {
        assert!(!enabled(Some("0")) && enabled(None) && enabled(Some("1")));
        let _ = TaskPlacement::default();
        let work = Work {
            residents: vec![
                resident("a", Some("core"), "approved"),
                resident("b", Some("core"), "approved"),
                resident("other", Some("docs"), "approved"),
            ],
            tasks: vec![
                task(1, "a", "delivered", false),
                task(2, "a", "assigned", true),
                task(3, "a", "assigned", false),
            ],
            ..Work::default()
        };
        let picks = choices(&work);
        assert_eq!(
            picks,
            vec![("b".to_string(), vec![3]), ("other".to_string(), vec![])]
        );

        let mut lines = Vec::new();
        let moved = attempt(&picks, &mut lines, |t, to| Ok(format!("{t}->{to}")));
        assert_eq!(moved, vec![(3, "b".to_string())]);
    }
}
