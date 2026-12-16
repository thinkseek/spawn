//! Task assignment and atomic assignment+contract writes.

use serde_json::Value;
use spawn_core::coord::TaskContract;
use spawn_core::id::CommandId;
use spawn_core::port::StoreError;

use crate::coord::canonical_text;
use crate::missions::masked;
use crate::{PostgresStore, backend};

/// Arguments for `spawn_task_assign`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Assignment<'a> {
    /// Mission id.
    pub mission: i64,
    /// `ephemeral` or `resident`.
    pub kind: &'a str,
    /// Worker label or resident name.
    pub worker: &'a str,
    /// Task brief (masked before storage).
    pub brief: &'a str,
    /// Model profile.
    pub model: &'a str,
    /// Allow duplicate in-flight brief.
    pub again: bool,
    /// Pin task to its worker.
    pub pin: bool,
    /// Difficulty rank (`l2` = 2).
    pub difficulty: i32,
    /// Graded preset, if routed.
    pub preset: Option<&'a str>,
    /// Difficulty classifier payload.
    pub classification: Option<&'a Value>,
    /// Direct engine override.
    pub engine: Option<&'a str>,
    /// Engine model label override.
    pub model_label: Option<&'a str>,
    /// Placement override (`local` or `remote`).
    pub placement: Option<&'a str>,
}

impl<'a> Assignment<'a> {
    /// Construct an assignment with default options past brief and model.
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

    fn bind<T>(&self, run: impl FnOnce(&crate::Params<'_>) -> T) -> T {
        let brief = masked(self.brief);
        run(&[
            &self.mission,
            &self.kind,
            &self.worker,
            &brief,
            &self.model,
            &self.again,
            &self.pin,
            &self.difficulty,
            &self.preset,
            &self.classification,
            &self.engine,
            &self.model_label,
            &self.placement,
        ])
    }
}

/// Arguments for `spawn_objective_assign`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjectiveAssignment<'a> {
    /// Objective mission id.
    pub mission: i64,
    /// Objective number.
    pub objective: i32,
    /// Gate scenario, if any.
    pub scenario: Option<&'a str>,
    /// Task brief (masked before storage).
    pub brief: &'a str,
    /// Overrun task this one continues.
    pub continues: Option<i64>,
    /// Model profile.
    pub model: &'a str,
    /// Difficulty rank (`l2` = 2).
    pub difficulty: i32,
    /// Graded preset, if routed.
    pub preset: Option<&'a str>,
    /// Difficulty classifier payload.
    pub classification: Option<&'a Value>,
}

impl ObjectiveAssignment<'_> {
    fn bind<T>(&self, run: impl FnOnce(&crate::Params<'_>) -> T) -> T {
        let brief = masked(self.brief);
        run(&[
            &self.mission,
            &self.objective,
            &self.scenario,
            &brief,
            &self.continues,
            &self.model,
            &self.difficulty,
            &self.preset,
            &self.classification,
        ])
    }
}

const ASSIGN: &str =
    "select spawn_task_assign($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)";
const OBJECTIVE_ASSIGN: &str = "select spawn_objective_assign($1, $2, $3, $4, $5, $6, $7, $8, $9)";

/// A task assigned with its initial contract.
#[derive(Debug, Clone, PartialEq)]
pub struct Contracted {
    /// Assigned task id.
    pub task: i64,
    /// Event id of `task.contracted`.
    pub event: i64,
    /// Recorded revision-1 contract.
    pub contract: TaskContract,
}

impl PostgresStore {
    fn assign_and_contract(
        &self,
        sql: &str,
        params: &crate::Params<'_>,
        contract: impl FnOnce(i64) -> Result<TaskContract, String>,
    ) -> Result<Contracted, StoreError> {
        self.in_tx(|tx| {
            let task: i64 = tx.query_one(sql, params).map_err(|e| backend(&e))?.get(0);
            let contract = contract(task).map_err(StoreError::Rejected)?;
            let text = canonical_text("contract", &contract)?;
            let event: i64 = tx
                .query_one("select spawn_task_contract($1)", &[&text])
                .map_err(|e| backend(&e))?
                .get(0);
            Ok(Contracted {
                task,
                event,
                contract,
            })
        })
    }

    /// Idempotency key of `command`, or `None` if absent.
    pub fn command_idempotency_key(
        &self,
        command: CommandId,
    ) -> Result<Option<String>, StoreError> {
        let Ok(id) = i64::try_from(command.0) else {
            return Ok(None);
        };
        self.query_opt_scalar(
            "select idempotency_key from spawn_commands where id = $1",
            &[&id],
        )
    }

    /// Contracted delivered/revise task ids held by `session`.
    pub fn contracted_tasks_held(&self, session: &str) -> Result<Vec<i64>, StoreError> {
        self.query_map(
            "select k.id from mission_tasks k \
             where k.session_id = $1 and k.state in ('delivered', 'revise') \
               and exists (select 1 from coord_contracts c where c.task = k.id) \
             order by k.id",
            &[&session],
            |row| row.get(0),
        )
    }

    /// Assign the task described by `a` and return its id.
    pub fn task_assign_as(&self, a: &Assignment<'_>) -> Result<i64, StoreError> {
        a.bind(|params| self.query_scalar(ASSIGN, params))
    }

    /// Atomically assign the task `a` and record its initial contract.
    pub fn task_assign_contracted(
        &self,
        a: &Assignment<'_>,
        contract: impl FnOnce(i64) -> Result<TaskContract, String>,
    ) -> Result<Contracted, StoreError> {
        a.bind(|params| self.assign_and_contract(ASSIGN, params, contract))
    }

    /// Assign the objective task described by `a` and return its id.
    pub fn objective_assign_as(&self, a: &ObjectiveAssignment<'_>) -> Result<i64, StoreError> {
        a.bind(|params| self.query_scalar(OBJECTIVE_ASSIGN, params))
    }

    /// Atomically assign the objective task `a` and record its initial contract.
    pub fn objective_assign_contracted(
        &self,
        a: &ObjectiveAssignment<'_>,
        contract: impl FnOnce(i64) -> Result<TaskContract, String>,
    ) -> Result<Contracted, StoreError> {
        a.bind(|params| self.assign_and_contract(OBJECTIVE_ASSIGN, params, contract))
    }
}
