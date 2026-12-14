//! The task rows delivery decides from (`delivery_rows`), their
//! lineage ([`Predecessor`]), restarts, and the attempts a re-issue keeps.

use serde::{Deserialize, Serialize};
use spawn_core::command::CommandAction;
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;

use crate::dispatch::Order;

/// The latest `source.moved` record (a deploy): its event's id, which keys
/// the extra attempts it gives spent deliveries, and its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct Moved {
    pub(crate) id: i64,
    pub(crate) at_ms: i64,
}

/// One attempt at a delivery, as a re-issue's `task.cancelled` record keeps
/// it: its command, key and error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempt {
    #[serde(default)]
    pub(crate) command: Option<i64>,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

/// A task to re-issue ([`reissues`](super::attempts::reissues)): cancelled and assigned again in one
/// transaction, its delivery's attempts named in the cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reissue {
    pub(crate) task: i64,
    pub(crate) attempts: Vec<Attempt>,
}

/// A task row's mission state when its row names none (every row does).
fn open_state() -> String {
    "open".to_string()
}

/// Whether a task is pinned to its assigned worker (`spawn task assign --pin`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TaskPin {
    #[default]
    Unpinned,
    Pinned,
}

fn deserialize_task_pin<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<TaskPin, D::Error> {
    Ok(if bool::deserialize(deserializer)? {
        TaskPin::Pinned
    } else {
        TaskPin::Unpinned
    })
}

/// One task row from `delivery_rows`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TaskRow {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) kind: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) brief: String,
    pub(crate) state: TaskState,
    #[serde(default)]
    pub(crate) revisions: i32,
    #[serde(default)]
    pub(crate) review_note: Option<String>,
    #[serde(default)]
    pub(crate) mission_text: String,
    #[serde(default)]
    pub(crate) charter: Option<String>,
    #[serde(default)]
    pub(crate) resident: Option<String>,
    /// The mission has a gate: its accepted work still has to land.
    #[serde(default)]
    pub(crate) gated: bool,
    /// Its mission's state (`open`, `active`, `closed`, ...): work stealing
    /// only takes a task of an open mission, as the store's rule says.
    #[serde(default = "open_state")]
    pub(crate) mission_state: String,
    /// Its mission is halted (`spawn mission halt`): work stealing leaves its
    /// tasks where they are, as the store does.
    #[serde(default)]
    pub(crate) mission_halted: bool,
    /// The models the task's worker runs on.
    #[serde(default)]
    pub(crate) model: ModelProfile,
    /// The task this one re-issues (its `task.assigned` names it).
    #[serde(default)]
    pub(crate) reissue_of: Option<i64>,
    /// The attempts of the delivery it re-issues, as that task's
    /// `task.cancelled` record keeps them.
    #[serde(default)]
    pub(crate) reissued_attempts: Option<Vec<Attempt>>,
    /// The task this one takes over (`spawn_task_reassign`): it is
    /// delivered once that task's worker has ended ([`reassign_held`](super::orders::reassign_held)).
    #[serde(default)]
    pub(crate) reassign_of: Option<i64>,
    /// The session of that task's worker.
    #[serde(default)]
    pub(crate) reassign_from_session: Option<String>,
    /// The task this one was reassigned as: its worker is stopped under
    /// the reassign's key, not retired.
    #[serde(default)]
    pub(crate) reassigned_as: Option<i64>,
    /// The session of the worker of that task.
    #[serde(default)]
    pub(crate) reassigned_to_session: Option<String>,
    /// A delivered task's latest restart (`task.restarted`).
    #[serde(default)]
    pub(crate) restart: Option<Restart>,
    /// Pinned to its worker (`spawn task assign --pin`, objective 239):
    /// never stolen.
    #[serde(default, rename = "pinned", deserialize_with = "deserialize_task_pin")]
    pub(crate) pin: TaskPin,
    /// The graded preset it runs on, if any.
    #[serde(default)]
    pub(crate) preset_id: Option<String>,
    /// That preset's `engine_label`: the engine its worker runs when it
    /// names a registered driver (`engines::task_engine`).
    #[serde(default)]
    pub(crate) preset_engine: Option<String>,
    /// That preset's `model_label`: the model an engine told its model at
    /// launch runs (the start's `model_label`).
    #[serde(default)]
    pub(crate) preset_model_label: Option<String>,
    /// Its latest contract, if it has one: it is given a stub prompt
    /// naming the contract ([`stub`](super::stub)), its context is written
    /// into its workspace ([`context_files`](super::context_files)) and its
    /// handoff is sealed against it ([`handoffs`](super::handoffs)).
    #[serde(default)]
    pub(crate) contract: Option<spawn_postgres::HeldContract>,
    /// A task's agent job, when its latest delivery went to a node
    /// (AR-5C), whatever its state since: its session here does none of
    /// its work, so nothing of its workspace here is its report, and its
    /// worker here is neither restarted, stopped nor retired for it.
    #[serde(default)]
    pub(crate) remote_job: Option<String>,
    /// A reassigned task's predecessor's agent job, when that task's latest
    /// delivery went to a node (AR-5C): no worker here ran it, so the
    /// replacement waits for none ([`reassign_held`](super::orders::reassign_held)).
    #[serde(default)]
    pub(crate) reassign_from_job: Option<String>,
    /// Where its work runs ([`TaskPlacement`]): its own placement, else its
    /// mission's (Phase 3).
    #[serde(default)]
    pub(crate) placement: TaskPlacement,
}

/// Where a task's work runs (its `spawn task assign --placement`, else its
/// mission's `objectives.placement`, Phase 3; `DELIVERY_TASKS` gives it as
/// `placement`). `Remote` says its
/// **first** delivery is a node's, unlike [`TaskRow::remote_job`], which
/// says a delivery already went to one ([`TaskRow::is_a_nodes_work`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskPlacement {
    /// A terminal on this host does its work.
    #[default]
    Local,
    /// A node does its work, from its first delivery.
    Remote,
}

/// A resident of the roster (objective 239): its state and pool.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Resident {
    pub(crate) name: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    /// `proposed`, `approved` or `retired`.
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) pool: Option<String>,
}

/// A delivered task's latest restart, as its `task.restarted` record names
/// it (`orders::restart_order`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Restart {
    /// The restart's number for its task, from 1.
    pub(crate) n: i64,
    /// The execution that ran when it was asked for, if any.
    #[serde(default)]
    pub(crate) execution_id: Option<String>,
    #[serde(default)]
    pub(crate) by: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

/// The key of the Stop a restart sends: `restart-<task>-<n>-stop`.
pub(crate) fn restart_stop_key(task: i64, n: i64) -> String {
    format!("restart-{task}-{n}-stop")
}

/// The key of the resume a restart sends: `restart-<task>-<n>`.
pub(crate) fn restart_key(task: i64, n: i64) -> String {
    format!("restart-{task}-{n}")
}

/// The key of the Stop a reassign sends to the old worker:
/// `reassign-<task>-stop`, `task` the old task.
pub(crate) fn reassign_stop_key(task: i64) -> String {
    format!("reassign-{task}-stop")
}

/// The earlier task a [`TaskRow`]'s delivery acts on: its re-issue or
/// reassign fields read once. Each comes from the one lineage field its
/// `task.assigned` names (`spawn_core::control::TaskOrigin`: a record names
/// at most one), with what `DELIVERY_TASKS` joins for it alone: a re-issue's
/// spent attempts (read only when `reissue_of` is set), a reassign's old
/// worker (the session of the `reassign_of` task). A duplicate's or a
/// continuation's earlier task changes nothing in delivery, and the row
/// does not read them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Predecessor<'a> {
    /// Re-issues task `of`, whose delivery was spent with these attempts
    /// (as its `task.cancelled` keeps them; none on a record without them).
    Reissue { of: i64, attempts: &'a [Attempt] },
    /// Takes over task `of` ([`reassign_held`](super::orders::reassign_held)), whose worker ran in
    /// `from_session` (none when no such task row is left).
    Reassign {
        of: i64,
        from_session: Option<&'a str>,
    },
}

impl TaskRow {
    /// The earlier task its delivery acts on ([`Predecessor`]). Refuses
    /// what `DELIVERY_TASKS` never yields: both lineage fields, a re-issue's
    /// attempts without `reissue_of`, or an old worker without `reassign_of`.
    pub(crate) fn predecessor(&self) -> Result<Option<Predecessor<'_>>, String> {
        let attempts = self.reissued_attempts.as_deref();
        let from_session = self.reassign_from_session.as_deref();
        match (self.reissue_of, self.reassign_of) {
            (Some(_), Some(_)) => Err(format!(
                "task {}: `reissue_of` and `reassign_of` name two earlier tasks",
                self.id
            )),
            (Some(of), None) if from_session.is_none() => Ok(Some(Predecessor::Reissue {
                of,
                attempts: attempts.unwrap_or_default(),
            })),
            (None, Some(of)) if attempts.is_none() => {
                Ok(Some(Predecessor::Reassign { of, from_session }))
            }
            (None, None) if attempts.is_none() && from_session.is_none() => Ok(None),
            _ => Err(format!(
                "task {}: `reissued_attempts` belongs to a re-issue and \
                 `reassign_from_session` to a reassign",
                self.id
            )),
        }
    }

    /// Sent back by the supervisor, waiting to be delivered again.
    pub(super) fn is_revision(&self) -> bool {
        self.state == TaskState::Revise
    }

    /// Nothing more happens to this task: closed, or accepted without a
    /// gate to pass.
    pub(super) fn is_finished(&self) -> bool {
        matches!(self.state, TaskState::Cancelled | TaskState::Landed)
            || (self.state == TaskState::Accepted && !self.gated)
    }

    /// A node does this task's work, not a session here: its mission
    /// places it on one ([`TaskPlacement::Remote`], Phase 3), or a
    /// delivery of it already went to one ([`Self::remote_job`], AR-5C).
    /// Nothing here delivers it, restarts it, resumes it, collects its
    /// report or retires a worker for it.
    pub(crate) fn is_a_nodes_work(&self) -> bool {
        self.placement == TaskPlacement::Remote || self.remote_job.is_some()
    }

    /// A finished ephemeral task whose worker here is retired (stopped):
    /// one a node worked had none here doing it.
    pub(super) fn retires_its_worker_here(&self) -> bool {
        self.is_finished() && self.kind == "ephemeral" && !self.is_a_nodes_work()
    }

    /// A spent delivery of this task is re-issued, not escalated: its first
    /// delivery (assigned, never sent back), and it is no re-issue itself.
    /// A task placed on a node has no delivery here to spend.
    pub(super) fn reissuable(&self) -> bool {
        self.state == TaskState::Assigned
            && self.placement == TaskPlacement::Local
            && self.revisions == 0
            && matches!(
                self.predecessor(),
                Ok(None | Some(Predecessor::Reassign { .. }))
            )
    }

    /// Idempotency key of this task's current delivery.
    pub(crate) fn delivery_key(&self) -> String {
        format!("deliver-{}-{}", self.id, self.revisions)
    }

    /// A command to this task's session that carries the task to its
    /// worker: the task is marked delivered once it succeeded.
    pub(super) fn delivery(&self, key: String, action: CommandAction) -> Order {
        Order {
            task: Some(self.id),
            ..self.command(key, action)
        }
    }

    /// A command to this task's session that does not carry the task (a
    /// stop before a model switch, a retirement): the task's state stays.
    pub(super) fn command(&self, key: String, action: CommandAction) -> Order {
        Order {
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}
