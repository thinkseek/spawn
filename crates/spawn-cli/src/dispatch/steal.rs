//! Work stealing (objective 239, docs/fleet-architecture.md §3.2 "Work
//! stealing"): in each pass, before deliveries are planned, each pool's idle
//! residents, in name order, each take one task, the pool's oldest stealable
//! task (lowest id, from any other member's queue), through the store's
//! `spawn_task_steal`, which checks every rule again under the append lock.
//! A refusal (a race lost) is one line in the loop's log and nothing else.
//! Local rule work: no model call, no judge, no digest item; the candidates
//! come from the pass's own [`Work`]. `SPAWN_WORK_STEALING=0` switches it
//! off (the owner's `spawn task steal` still works).

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use crate::deliver::{Resident, TaskRow, Work};

/// The switch: `0` turns the automatic moves off; unset, they are on.
pub(crate) const ENV: &str = "SPAWN_WORK_STEALING";

/// Who the dispatcher's moves name, and why.
const BY: &str = "spawn-dispatch";
const REASON: &str = "oldest queued task of a busy pool member";

/// Whether the automatic moves are on, from the switch's value.
pub(crate) fn enabled(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// Whether `task` keeps its worker's session from taking another task: the
/// states delivery waits on ([`Work::blocked`]), and a revision.
fn holds_the_worker(task: &TaskRow) -> bool {
    matches!(
        task.state,
        TaskState::Delivered | TaskState::Reported | TaskState::Revise | TaskState::Landing
    ) || (task.state == TaskState::Accepted && task.gated)
}

/// Whether `session`'s resident has a cancel notice not yet told.
fn untold(work: &Work, session: &str) -> bool {
    work.cancelled
        .iter()
        .any(|cancelled| !cancelled.told && cancelled.session_id == session)
}

/// Whether the resident is idle: no open task of its own (assigned or any
/// state [`holds_the_worker`]) and no cancel notice not yet told.
fn idle(work: &Work, resident: &Resident) -> bool {
    !untold(work, &resident.session_id)
        && !work.tasks.iter().any(|task| {
            task.session_id == resident.session_id
                && (task.state == TaskState::Assigned || holds_the_worker(task))
        })
}

/// Whether `task` waits in its worker's queue, never the one delivery
/// gives its worker now: the worker is held, or has an older task of its
/// own assigned.
fn queued(work: &Work, task: &TaskRow) -> bool {
    let session = task.session_id.as_str();
    untold(work, session)
        || work.tasks.iter().any(|other| {
            other.id != task.id
                && other.session_id == session
                && (holds_the_worker(other)
                    || (other.state == TaskState::Assigned && other.id < task.id))
        })
}

/// Whether `task` may move at all: a resident task, assigned, never
/// revised, not pinned, of a mission open, not paused, not halted, waiting
/// in its worker's queue. The store's mission rule, read from this pass's
/// own work, so a halted or closed mission's task is never picked: it is
/// skipped and the pool's next stealable task goes instead.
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

/// This pass's tries, `(taker's name, the tasks it may try in order)`: for
/// each pool, its idle approved residents in name order, each with the
/// pool's stealable queued tasks not its own, lowest id first. The store
/// checks every rule again (a delivery command, a move that just happened
/// among them); a refusal lets the taker try its next one in the same pass,
/// and a task another taker already moved is skipped ([`attempt`]).
pub(crate) fn choices(work: &Work) -> Vec<(String, Vec<i64>)> {
    let pool_of: BTreeMap<&str, &str> = work
        .residents
        .iter()
        .filter_map(|resident| Some((resident.agent_id.as_str(), resident.pool.as_deref()?)))
        .collect();
    let mut members: BTreeMap<&str, Vec<&Resident>> = BTreeMap::new();
    for resident in &work.residents {
        if let Some(pool) = resident.pool.as_deref()
            && resident.state == "approved"
        {
            members.entry(pool).or_default().push(resident);
        }
    }
    let mut tries = Vec::new();
    for (pool, residents) in members {
        let mut candidates: Vec<&TaskRow> = work
            .tasks
            .iter()
            .filter(|task| {
                pool_of.get(task.agent_id.as_str()) == Some(&pool) && stealable(work, task)
            })
            .collect();
        candidates.sort_by_key(|task| task.id);
        let mut sorted = residents;
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        for resident in sorted.into_iter().filter(|resident| idle(work, resident)) {
            tries.push((
                resident.name.clone(),
                candidates
                    .iter()
                    .filter(|task| task.session_id != resident.session_id)
                    .map(|task| task.id)
                    .collect(),
            ));
        }
    }
    tries
}

/// The moves of one pass's tries ([`choices`]), each tried in order through
/// `steal`: the first of a taker's tasks it wins is its one move for the
/// pass; a refusal is a line in `lines` and its next task is tried, and a
/// task another taker already moved is skipped. The store's answer names
/// from and to whose session.
fn attempt(
    tries: &[(String, Vec<i64>)],
    lines: &mut Vec<String>,
    mut steal: impl FnMut(i64, &str) -> Result<String, String>,
) -> Vec<(i64, String)> {
    let mut moved: BTreeSet<i64> = BTreeSet::new();
    let mut won = Vec::new();
    for (to, tasks) in tries {
        for task in tasks {
            if moved.contains(task) {
                continue;
            }
            match steal(*task, to) {
                Ok(where_) => {
                    lines.push(format!("dispatch: task #{task} stolen {where_}"));
                    moved.insert(*task);
                    won.push((*task, to.clone()));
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

/// Make this pass's tries ([`choices`]) through the store, each said in
/// `lines`, a refusal too. Returns whether any move was made, so the pass
/// reads its work again before it plans deliveries; a pass whose tries were
/// all refused changed nothing and needs no reload.
pub(crate) fn run(store: &PostgresStore, work: &Work, lines: &mut Vec<String>) -> bool {
    let moves = attempt(&choices(work), lines, |task, to| {
        let answer = store
            .task_steal(task, to, BY, Some(REASON))
            .map_err(|error| error.to_string())?;
        Ok(format!(
            "from {} to {}",
            answer["from_session"].as_str().unwrap_or("?"),
            answer["to_session"].as_str().unwrap_or("?")
        ))
    });
    !moves.is_empty()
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
