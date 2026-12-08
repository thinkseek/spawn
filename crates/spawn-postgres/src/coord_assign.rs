//! A task assignment as `spawn_task_assign` takes it ([`Assignment`]),
//! and a task or objective assigned with its first contract in one
//! transaction ([`PostgresStore::task_assign_contracted`],
//! [`PostgresStore::objective_assign_contracted`]): a contract the store
//! refuses (a lease collision, `23P01`; credential-shaped text) rolls the
//! assignment back, so no reader ever sees the task assigned without the
//! contract it was assigned with, and the dispatcher never delivers it
//! brief-only. And what a start into a worker's workspace carries out:
//! the key its command was submitted under
//! ([`PostgresStore::command_idempotency_key`]), which names a delivery's
//! task, and the contracted tasks a session holds
//! ([`PostgresStore::contracted_tasks_held`]), for a resume that names
//! none.

use serde_json::Value;
use spawn_core::coord::TaskContract;
use spawn_core::id::CommandId;
use spawn_core::port::StoreError;

use crate::coord::canonical_text;
use crate::missions::masked;
use crate::{PostgresStore, backend};

/// Every argument of `spawn_task_assign`, in its order. The defaults of
/// the shorter calls are [`Assignment::new`]'s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Assignment<'a> {
    /// The mission the task is of.
    pub mission: i64,
    /// `ephemeral` or `resident`.
    pub kind: &'a str,
    /// The worker's label, or the resident's name.
    pub worker: &'a str,
    /// Masked before it is written.
    pub brief: &'a str,
    /// The model profile it runs on.
    pub model: &'a str,
    /// A brief a task in flight already has, assigned on purpose.
    pub again: bool,
    /// The task stays with its worker, never stolen.
    pub pin: bool,
    /// The difficulty's rank (`l2`: 2, the default).
    pub difficulty: i32,
    /// The graded preset it was routed to, if any.
    pub preset: Option<&'a str>,
    /// The difficulty classifier's decision, recorded on `task.assigned`.
    pub classification: Option<&'a Value>,
    /// A direct engine (`claude`, `agy`), past the grading catalog.
    pub engine: Option<&'a str>,
    /// The engine's own label of its model.
    pub model_label: Option<&'a str>,
    /// `local` or `remote`, over its mission's `objectives.placement`.
    pub placement: Option<&'a str>,
}

impl<'a> Assignment<'a> {
    /// An assignment with `spawn_task_assign`'s defaults past the brief
    /// and the model: not again, not pinned, at `l2`, on no preset, no
    /// classification, the host's engine and its model label.
    pub const fn new(
        mission: i64,
        kind: &'a str,
        worker: &'a str,
        brief: &'a str,
        model: &'a str,
    ) -> Self {
        Self {
            mission,
            kind,
            worker,
            brief,
            model,
            again: false,
            pin: false,
            difficulty: 2,
            preset: None,
            classification: None,
            engine: None,
            model_label: None,
            placement: None,
        }
    }
}

/// The idempotency key command `$1` was submitted under.
const COMMAND_KEY: &str = "select idempotency_key from spawn_commands where id = $1";

/// The tasks session `$1` holds (delivered, or sent back) that have a
/// contract, by id.
const CONTRACTED_HELD: &str = "select k.id from mission_tasks k
 where k.session_id = $1 and k.state in ('delivered', 'revise')
   and exists (select 1 from coord_contracts c where c.task = k.id)
 order by k.id";

/// The one statement every assignment runs.
const ASSIGN: &str =
    "select spawn_task_assign($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)";

/// The statement an objective assignment runs.
const OBJECTIVE_ASSIGN: &str = "select spawn_objective_assign($1, $2, $3, $4, $5, $6, $7, $8, $9)";

fn finish_contracted(
    mut transaction: postgres::Transaction<'_>,
    task: i64,
    contract: impl FnOnce(i64) -> Result<TaskContract, String>,
) -> Result<Contracted, StoreError> {
    let contract = contract(task).map_err(StoreError::Rejected)?;
    let text = canonical_text("contract", &contract)?;
    let event: i64 = transaction
        .query_one("select spawn_task_contract($1)", &[&text])
        .map_err(|error| backend(&error))?
        .get(0);
    transaction.commit().map_err(|error| backend(&error))?;
    Ok(Contracted {
        task,
        event,
        contract,
    })
}

/// A task assigned with its first contract.
#[derive(Debug, Clone, PartialEq)]
pub struct Contracted {
    /// The task assigned.
    pub task: i64,
    /// The `task.contracted` record's event.
    pub event: i64,
    /// The contract recorded, as its revision 1.
    pub contract: TaskContract,
}

impl PostgresStore {
    /// The idempotency key command `command` was submitted under; none
    /// when no command has that id.
    pub fn command_idempotency_key(
        &self,
        command: CommandId,
    ) -> Result<Option<String>, StoreError> {
        let Ok(id) = i64::try_from(command.0) else {
            return Ok(None);
        };
        Ok(self.query_opt(COMMAND_KEY, &[&id])?.map(|row| row.get(0)))
    }

    /// The tasks session `session` holds (delivered, or sent back) that
    /// have a contract, by id: what a resume of it that names no task
    /// works on.
    pub fn contracted_tasks_held(&self, session: &str) -> Result<Vec<i64>, StoreError> {
        Ok(self
            .query(CONTRACTED_HELD, &[&session])?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    /// Assign the task `assignment` describes; returns its id.
    pub fn task_assign_as(&self, assignment: &Assignment<'_>) -> Result<i64, StoreError> {
        let brief = masked(assignment.brief);
        Ok(self
            .query_one(
                ASSIGN,
                &[
                    &assignment.mission,
                    &assignment.kind,
                    &assignment.worker,
                    &brief,
                    &assignment.model,
                    &assignment.again,
                    &assignment.pin,
                    &assignment.difficulty,
                    &assignment.preset,
                    &assignment.classification,
                    &assignment.engine,
                    &assignment.model_label,
                    &assignment.placement,
                ],
            )?
            .get(0))
    }

    /// Assign the task `assignment` describes and record, in the same
    /// transaction, the contract `contract` makes for its id as its first
    /// revision. Either both are committed or neither: a contract refused
    /// for any reason (its leases collide, `23P01`, the error naming the
    /// holders; its text holds credential-shaped text; it is not its
    /// task's) leaves no task behind. `contract` runs inside the
    /// transaction and must not use this store.
    pub fn task_assign_contracted(
        &self,
        assignment: &Assignment<'_>,
        contract: impl FnOnce(i64) -> Result<TaskContract, String>,
    ) -> Result<Contracted, StoreError> {
        let brief = masked(assignment.brief);
        let mut client = self.lock();
        let mut transaction = client.transaction().map_err(|error| backend(&error))?;
        let task: i64 = transaction
            .query_one(
                ASSIGN,
                &[
                    &assignment.mission,
                    &assignment.kind,
                    &assignment.worker,
                    &brief,
                    &assignment.model,
                    &assignment.again,
                    &assignment.pin,
                    &assignment.difficulty,
                    &assignment.preset,
                    &assignment.classification,
                    &assignment.engine,
                    &assignment.model_label,
                    &assignment.placement,
                ],
            )
            .map_err(|error| backend(&error))?
            .get(0);
        finish_contracted(transaction, task, contract)
    }

    /// Assign an objective task via `spawn_objective_assign` and record, in
    /// the same transaction, the contract `contract` makes for its id as its
    /// first revision. Either both are committed or neither: a contract
    /// refused for any reason (its leases collide, `23P01`, the error naming
    /// the holders; its text holds credential-shaped text; it is not its
    /// task's) leaves no task behind. `contract` runs inside the transaction
    /// and must not use this store.
    #[allow(clippy::too_many_arguments)]
    pub fn objective_assign_contracted(
        &self,
        mission: i64,
        objective: i32,
        scenario: Option<&str>,
        brief: &str,
        continues: Option<i64>,
        model: &str,
        difficulty: i32,
        preset: Option<&str>,
        classification: Option<&Value>,
        contract: impl FnOnce(i64) -> Result<TaskContract, String>,
    ) -> Result<Contracted, StoreError> {
        let brief = masked(brief);
        let mut client = self.lock();
        let mut transaction = client.transaction().map_err(|error| backend(&error))?;
        let task: i64 = transaction
            .query_one(
                OBJECTIVE_ASSIGN,
                &[
                    &mission,
                    &objective,
                    &scenario,
                    &brief,
                    &continues,
                    &model,
                    &difficulty,
                    &preset,
                    &classification,
                ],
            )
            .map_err(|error| backend(&error))?
            .get(0);
        finish_contracted(transaction, task, contract)
    }
}
