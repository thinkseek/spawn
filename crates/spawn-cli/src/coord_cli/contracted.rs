//! Writing a task's contract: `spawn task assign --contract-file` (its
//! first revision, in the transaction that assigns the task) and `spawn
//! task contract <id> --contract-file` (the next one).
//!
//! A revision is written in one order. Its context bundle is folded and
//! the contract built; the contract and the protected list are checked
//! for credential-shaped text (the store's own check,
//! [`spawn_postgres::credential_free`]) before any byte goes into the
//! context store; the bundle and the list go in; the contract is recorded
//! (`spawn_task_contract`, which checks the leases under the source's
//! lock); and only then are the contract's bytes put in and the records
//! pinned for the task. A record refused leaves no contract bytes behind;
//! one recorded whose bytes or pin could not be kept stays recorded (the
//! log is the truth, and `spawn task contract <id>` puts and pins it
//! again), the failure said beside it.

use serde_json::{Value, json};
use spawn_core::coord::{Canonical, Sha256, TaskContract};
use spawn_core::port::StoreError;
use spawn_postgres::{Assignment, PostgresStore};

use super::revision::{ContractFile, Plan, Refusal, plan, publish, stage};
use crate::Flags;
use crate::coord_store::cas::ContextCas;

/// A revision as written.
pub(crate) struct Written {
    pub(crate) contract: TaskContract,
    pub(crate) digest: Sha256,
    pub(crate) bundle: Sha256,
    pub(crate) event: i64,
    /// Why its bytes or its pin were not kept in the context store, when
    /// they were not: the revision stands.
    pub(crate) unkept: Option<String>,
}

impl Written {
    /// What a command prints of it.
    pub(crate) fn view(&self) -> Value {
        let mut view = json!({
            "revision": self.contract.revision,
            "digest": self.digest.to_string(),
            "bundle": self.bundle.to_string(),
            "base": self.contract.base.commit.as_str(),
            "event": self.event,
        });
        if let Some(why) = &self.unkept {
            view["context_store"] = json!(format!(
                "not kept ({why}); run `spawn task contract {}` to put and pin it again",
                self.contract.task
            ));
        }
        view
    }
}

/// `spawn task assign --contract-file`: the task assigned by `assign`
/// (the words after `assign` are `tail`; the brief is the contract's goal
/// when none is given), its first revision recorded in the same
/// transaction ([`PostgresStore::task_assign_contracted`]) and added to the
/// answer as `contract`. A revision the store refuses leaves no task.
pub(crate) fn assign_contracted(
    store: &PostgresStore,
    tail: &[String],
    flags: Flags,
    file: &ContractFile,
    assign: impl FnOnce(
        &Flags,
        &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
    ) -> Result<Value, String>,
) -> Result<Value, String> {
    let mission = flags
        .get("mission")
        .and_then(|text| text.parse::<i64>().ok())
        .ok_or("--mission N is required")?;
    let cas = open_cas(&flags)?;
    let plan = plan(store, Some(cas.root()), mission, file, None)?;
    let staged = stage(store, &cas, 0, file, &plan).map_err(Refusal::message)?;
    let flags = if flags.get("brief").is_some() || flags.get("brief-file").is_some() {
        flags
    } else {
        let mut words = tail.to_vec();
        words.extend(["--brief".to_string(), file.input.goal.as_str().to_string()]);
        Flags::parse_with_switches(&words, &["again", "pin"])?
    };
    let mut recorded = None;
    let mut answer = assign(&flags, &mut |assignment| {
        let contracted = store
            .task_assign_contracted(assignment, |task| staged.contract(file, &plan, task, 1))?;
        let task = contracted.task;
        recorded = Some(contracted);
        Ok(task)
    })
    .map_err(|error| {
        if error.contains(" collide with those task ") {
            format!("no task assigned: lease conflict (23P01): {error}")
        } else {
            error
        }
    })?;
    let contracted = recorded.ok_or("task assign answered without assigning")?;
    let digest = contracted
        .contract
        .digest()
        .map_err(|error| error.to_string())?;
    let unkept = publish(&cas, &contracted.contract, &staged.kept);
    answer["contract"] = Written {
        contract: contracted.contract,
        digest,
        bundle: staged.bundle,
        event: contracted.event,
        unkept,
    }
    .view();
    if let Some(feature_id) = &file.feature {
        answer["feature"] = json!(feature_id);
    }
    Ok(answer)
}

/// The context store `--cas-dir` names, else the host's.
pub(crate) fn open_cas(flags: &Flags) -> Result<ContextCas, String> {
    ContextCas::open(&ContextCas::locate(flags.get("cas-dir").as_deref())?)
}

/// Revision `revision` of task `task`'s contract, from `file` and `plan`,
/// written as the module says: its bundle folded for the task now.
pub(crate) fn write_revision(
    store: &PostgresStore,
    cas: &ContextCas,
    task: i64,
    revision: u32,
    file: &ContractFile,
    plan: &Plan,
) -> Result<Written, Refusal> {
    let staged = stage(store, cas, task, file, plan)?;
    let contract = staged.contract(file, plan, task, revision)?;
    let event = store.task_contract(&contract)?;
    let digest = contract.digest().map_err(|error| error.to_string())?;
    let unkept = publish(cas, &contract, &staged.kept);
    Ok(Written {
        contract,
        digest,
        bundle: staged.bundle,
        event,
        unkept,
    })
}
