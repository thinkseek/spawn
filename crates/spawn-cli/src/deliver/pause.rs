//! The owner's pauses (objective 099): the workers a pause holds, the
//! Stop it sends, and the resume after the owner's unpause.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use spawn_core::command::CommandAction;
use spawn_core::mission::TaskState;

use super::REPORT;
use super::rows::TaskRow;
use super::work::Work;
use crate::dispatch::{Facts, Order};

/// A mission the owner paused, or unpaused since its last pause
/// (`mission_pauses`, objective 099), with the workers the pause holds.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PausedMission {
    /// The mission.
    pub(crate) id: i64,
    /// The `mission.paused` record it is in; `None` once unpaused.
    #[serde(default)]
    pub(crate) pause_event: Option<i64>,
    /// Its latest `mission.unpaused` record, and when, while not paused.
    #[serde(default)]
    pub(crate) unpause_event: Option<i64>,
    #[serde(default)]
    pub(crate) unpause_at_ms: Option<i64>,
    /// Its resident and the workers of its delivered tasks.
    #[serde(default)]
    pub(crate) sessions: Vec<PausedWorker>,
}

/// One worker a pause holds.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PausedWorker {
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    /// When its latest execution started.
    #[serde(default)]
    pub(crate) started_at_ms: Option<i64>,
    /// The recovery recorded that execution's end on the `final` path.
    #[serde(default, rename = "final")]
    pub(crate) ended_final: bool,
    /// The unpause's resume was sent already, however long ago.
    #[serde(default)]
    pub(crate) resumed: bool,
}

/// The key of the Stop a pause sends to a running worker.
pub(crate) fn pause_stop_key(mission: i64, pause: i64, execution: &str) -> String {
    format!("pause-{mission}-{pause}-{execution}")
}

/// The key of the resume an unpause sends to a worker the pause stopped.
pub(crate) fn unpause_key(mission: i64, unpause: i64, session: &str) -> String {
    format!("unpause-{mission}-{unpause}-{session}")
}

/// The pauses' orders (objective 099): a Stop for every running worker a
/// pause holds (once per execution: a Stop that fails is pursued by
/// `dispatch::stops`), and after the owner's resume one resume for each
/// worker the pause stopped: its latest execution started before the
/// unpause and its end was recorded final (a Stop's), and the unpause's
/// resume was never sent. A worker already given an order this pass (a
/// cancel's Stop or notice), or holding a task delivered to a node (AR-5C:
/// its session here runs none of it), gets none of these.
pub(super) fn pause_orders(work: &Work, facts: &BTreeMap<&str, &Facts>) -> Vec<Order> {
    let mut orders = Vec::new();
    let retired: BTreeSet<&str> = work
        .retired
        .iter()
        .map(|(_, session)| session.as_str())
        .collect();
    for pause in &work.pauses {
        for worker in &pause.sessions {
            let Some(facts) = facts.get(worker.session_id.as_str()) else {
                continue;
            };
            if work.serves_a_node(&worker.session_id) {
                continue;
            }
            if let Some(event) = pause.pause_event {
                if facts.live_and_free() && !facts.stopping() {
                    let execution = facts.execution_id.as_deref().unwrap_or("none");
                    orders.push(Order {
                        agent_id: worker.agent_id.clone(),
                        session_id: worker.session_id.clone(),
                        key: pause_stop_key(pause.id, event, execution),
                        action: CommandAction::Stop {},
                        task: None,
                    });
                }
                continue;
            }
            let (Some(unpause), Some(unpaused_at)) = (pause.unpause_event, pause.unpause_at_ms)
            else {
                continue;
            };
            let key = unpause_key(pause.id, unpause, &worker.session_id);
            let stopped_by_pause = worker.ended_final
                && worker
                    .started_at_ms
                    .is_some_and(|started| started < unpaused_at);
            if facts.live
                || facts.has_open_command()
                || facts.execution_id.is_none()
                || !stopped_by_pause
                || worker.resumed
                || facts.sent(&key).is_some()
                || retired.contains(worker.session_id.as_str())
            {
                continue;
            }
            let task = work.tasks.iter().find(|task| {
                task.session_id == worker.session_id
                    && task.state == TaskState::Delivered
                    && !task.is_a_nodes_work()
            });
            orders.push(Order {
                agent_id: worker.agent_id.clone(),
                session_id: worker.session_id.clone(),
                key,
                action: CommandAction::Resume {
                    prompt: Some(unpause_prompt(pause.id, task)),
                    model: task.map(|task| task.model),
                },
                task: None,
            });
        }
    }
    orders
}

/// What a worker is told when its mission is resumed after the owner's
/// pause: why its engine was stopped, that its workspace was made again
/// from its branch, and what to do now.
pub(crate) fn unpause_prompt(mission: i64, task: Option<&TaskRow>) -> String {
    let next = task.map_or_else(
        || "You have no task in work: wait for your next task.".to_string(),
        |task| {
            format!(
                "Continue task #{id} where you left it; when it is done, write `{REPORT}` as the task asked, once.",
                id = task.id
            )
        },
    );
    format!(
        "[Mission #{mission} resumed by the owner]\nThe owner paused mission #{mission}, and Spawn stopped your engine with a final checkpoint of your work. The mission is resumed now: this is your same conversation, and your workspace was made again from your branch (only what the checkpoint kept is there; check with `git status` and `git log`). {next}"
    )
}
