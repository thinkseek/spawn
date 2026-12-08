//! Multi-agent coordination in the store ([`spawn_core::coord`]): a task's
//! contract and its leases (`spawn_task_contract`), a decision of the
//! supervisor or the owner (`spawn_decision_record`), and a report sealed
//! with its handoff (`spawn_task_reported`'s handoff).
//!
//! A contract or a decision goes to SQL as its canonical
//! `spawn-context-v1` text, so the digest SQL records is the sha256 of the
//! very bytes workers later fetch by digest; a handoff goes with the digest
//! of its canonical bytes. The SQL functions check the rest (who may write,
//! open tasks, revisions, lease collisions) under their locks.

use std::collections::BTreeSet;

use serde::Serialize;
use spawn_core::coord::{
    Acceptance, Canonical, ContextRef, ContractSplitRef, DecisionRecord, FileLockLease,
    HandoffPacket, Invariant, MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, NonEmpty, Sha256,
    SplitEdge, TaskContract, Text, lease_subset_of,
};
use spawn_core::port::StoreError;

use crate::coord_read::read_held_contract_tx;
use crate::missions::{masked, masked_strings};
use crate::{PostgresStore, backend};

/// Specification for one child task created by [`PostgresStore::task_split_contracted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitChildSpec {
    /// Worker label used when assigning the ephemeral child task.
    pub worker: String,
    /// Brief recorded on the assigned child task.
    pub brief: String,
    /// Model profile (`"default"` or `"cheap"`).
    pub model: String,
    /// Contract goal for this child task.
    pub goal: Text<4096>,
    /// Explicit non-goals carried on this child contract.
    pub non_goals: Vec<Text<200>>,
    /// Scoped file/directory leases held by this child (must fit within parent leases).
    pub leases: BTreeSet<FileLockLease>,
    /// Invariants enforced on this child (must include all parent invariants).
    pub invariants: BTreeSet<Invariant>,
    /// Non-empty acceptance criteria for this child.
    pub acceptance: NonEmpty<Vec<Acceptance>>,
    /// Pre-folded context bundle reference pinned for this child.
    pub context: ContextRef,
    /// Positive integer budget units allocated to this child.
    pub budget: u64,
}

/// Recorded child task and revision-1 contract produced by [`PostgresStore::task_split_contracted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitChildRecorded {
    /// Newly assigned child task ID.
    pub task: i64,
    /// Control-log event ID of the child's `task.contracted` record.
    pub event: i64,
    /// Canonical digest of the child's revision-1 contract.
    pub digest: Sha256,
    /// Recorded revision-1 contract binding `split_from` to the parent contract.
    pub contract: TaskContract,
}

/// Atomic fission outcome returned by [`PostgresStore::task_split_contracted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSplitRecorded {
    /// Parent task ID that was cancelled and split.
    pub parent_task: i64,
    /// Mission ID shared by the parent and all child tasks.
    pub mission: i64,
    /// Canonical digest of the parent contract that was split.
    pub parent_contract: Sha256,
    /// Persisted [`SplitEdge`] stored in `coord_splits`.
    pub split_edge: SplitEdge,
    /// Assigned and contracted child tasks in proposal order.
    pub children: Vec<SplitChildRecorded>,
}

impl PostgresStore {
    /// Record `contract` as its task's next revision (`task.contracted`) and
    /// return the record's event id; the same revision with the same bytes
    /// again returns the event already made. Refused when the caller may
    /// not write contracts, the task is closed or not of the contract's
    /// mission, or the revision is not the task's next; and with
    /// [`StoreError::Rejected`] (SQLSTATE `23P01`, naming the holding
    /// tasks) when a lease collides with one another open task holds on the
    /// contract's source.
    pub fn task_contract(&self, contract: &TaskContract) -> Result<i64, StoreError> {
        let text = canonical_text("contract", contract)?;
        Ok(self
            .query_one("select spawn_task_contract($1)", &[&text])?
            .get(0))
    }

    /// Record `decision` (`decision.recorded`) and return the record's
    /// event id; the same decision again returns the event already made.
    /// Refused when the caller may not record decisions, its subject does
    /// not exist, or it supersedes a decision that is not recorded or no
    /// longer in force.
    pub fn decision_record(&self, decision: &DecisionRecord) -> Result<i64, StoreError> {
        let text = canonical_text("decision", decision)?;
        Ok(self
            .query_one("select spawn_decision_record($1)", &[&text])?
            .get(0))
    }

    /// Store a delivered task's report sealed as `handoff`: the record's
    /// report is the handoff's summary and its commit the handoff's, beside
    /// the handoff and its digest. False when the task is not delivered (as
    /// [`Self::task_reported_with`]).
    pub fn task_reported_handoff(&self, handoff: &HandoffPacket) -> Result<bool, StoreError> {
        let (packet, digest) = handoff_args(handoff)?;
        let row = self.query_one(
            "select spawn_task_reported($1, $2, $3, $4, $5)",
            &[
                &handoff.task,
                &handoff.summary.as_str(),
                &handoff.commit.as_str(),
                &packet,
                &digest,
            ],
        )?;
        Ok(row.get(0))
    }

    /// Upsert a verified self-authenticating [`ChainBundle`] JSON for `task_id`
    /// along with its canonical `chain_digest` (`sha256:<64 hex>`) and the
    /// database clock timestamp from [`Self::now_ms`].
    pub fn save_chain_bundle(
        &self,
        task_id: i64,
        chain_digest: &str,
        bundle: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let sealed_at_ms = self.now_ms()?;
        self.execute(
            "insert into coord_chain_bundles (task, chain_digest, bundle, sealed_at_ms)
             values ($1, $2, $3, $4)
             on conflict (task) do update set
                 chain_digest = excluded.chain_digest,
                 bundle       = excluded.bundle,
                 sealed_at_ms = excluded.sealed_at_ms",
            &[&task_id, &chain_digest, bundle, &sealed_at_ms],
        )?;
        Ok(())
    }

    /// Persist a [`SplitEdge`] into `coord_splits` for `parent_task` / `mission`.
    ///
    /// Fails closed with [`StoreError::Rejected`] if `edge` violates structural
    /// invariants or if `edge.parent_contract` already exists in `coord_splits`
    /// with different contents (idempotent only when byte-identical).
    pub fn save_split_edge(
        &self,
        parent_task: i64,
        mission: i64,
        edge: &SplitEdge,
    ) -> Result<(), StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.execute("select spawn_lock_migrate_shared()", &[])
            .map_err(|error| backend(&error))?;
        save_split_edge_tx(&mut tx, parent_task, mission, edge)?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(())
    }

    /// Atomically cancel `parent_task`, release its `coord_leases`, assign `children`,
    /// record each child's revision-1 [`TaskContract`] with `split_from`, and persist
    /// the [`SplitEdge`] in `coord_splits` inside one PostgreSQL transaction.
    ///
    /// Any validation failure, external lease collision (`23P01`), or SQL error
    /// rolls back the entire transaction, leaving `parent_task` open with its
    /// original leases and zero child tasks or split records created.
    pub fn task_split_contracted(
        &self,
        parent_task: i64,
        parent_budget: u64,
        children: &[SplitChildSpec],
    ) -> Result<TaskSplitRecorded, StoreError> {
        validate_split_children_pre_tx(parent_budget, children)?;

        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.execute("select spawn_lock_migrate_shared()", &[])
            .map_err(|error| backend(&error))?;

        let (mission_id, held, parent_depth) =
            lock_and_validate_split_parent_tx(&mut tx, parent_task, parent_budget, children)?;

        tx.execute("select spawn_task_cancel($1)", &[&parent_task])
            .map_err(|error| backend(&error))?;

        let recorded_children = record_split_children_tx(
            &mut tx,
            mission_id,
            &held,
            parent_depth,
            parent_budget,
            children,
        )?;

        let split_edge = SplitEdge {
            parent_contract: held.digest,
            parent_depth,
            parent_budget,
            children: recorded_children.iter().map(|c| c.digest).collect(),
            child_budgets: children.iter().map(|c| c.budget).collect(),
        };
        save_split_edge_tx(&mut tx, parent_task, mission_id, &split_edge)?;
        tx.commit().map_err(|error| backend(&error))?;

        Ok(TaskSplitRecorded {
            parent_task,
            mission: mission_id,
            parent_contract: held.digest,
            split_edge,
            children: recorded_children,
        })
    }
}

fn lock_and_validate_split_parent_tx(
    tx: &mut postgres::Transaction<'_>,
    parent_task: i64,
    parent_budget: u64,
    children: &[SplitChildSpec],
) -> Result<(i64, crate::coord_read::HeldContract, u8), StoreError> {
    let mission_id: i64 = tx
        .query_opt(
            "select mission_id from mission_tasks where id = $1",
            &[&parent_task],
        )
        .map_err(|error| backend(&error))?
        .ok_or_else(|| StoreError::Rejected(format!("no task {parent_task}")))?
        .get(0);

    // Acquire L2 mission lock -> L2 source lock before any L3/DML writes.
    tx.execute(
        "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
        &[&mission_id],
    )
    .map_err(|error| backend(&error))?;

    let state_row = tx
        .query_opt(
            "select k.state, m.state, (m.gate is not null)
               from mission_tasks k
               join mission_missions m on m.id = k.mission_id
              where k.id = $1",
            &[&parent_task],
        )
        .map_err(|error| backend(&error))?
        .ok_or_else(|| StoreError::Rejected(format!("no task {parent_task}")))?;
    let task_state: String = state_row.get(0);
    let mission_state: String = state_row.get(1);
    let has_gate: bool = state_row.get(2);
    let task_open = matches!(
        task_state.as_str(),
        "assigned" | "delivered" | "reported" | "revise"
    ) || (task_state == "accepted" && has_gate);
    if !task_open {
        return Err(StoreError::Rejected(format!(
            "task {parent_task} is {task_state} and cannot be split"
        )));
    }
    if !matches!(mission_state.as_str(), "open" | "active") {
        return Err(StoreError::Rejected(format!(
            "mission {mission_id} is {mission_state} and cannot split tasks"
        )));
    }

    let held = read_held_contract_tx(tx, parent_task)?.ok_or_else(|| {
        StoreError::Rejected(format!("task {parent_task} has no held contract to split"))
    })?;
    if held.contract.mission != mission_id {
        return Err(StoreError::Rejected(format!(
            "task {parent_task} contract mission {} does not match task mission {mission_id}",
            held.contract.mission
        )));
    }

    tx.execute(
        "select pg_advisory_xact_lock(1399957402, spawn_coord_source_lock_key($1))",
        &[&held.contract.source.as_str()],
    )
    .map_err(|error| backend(&error))?;

    let parent_contract_str = held.digest.to_string();
    let already_split = tx
        .query_opt(
            "select 1 from coord_splits where parent_contract = $1",
            &[&parent_contract_str],
        )
        .map_err(|error| backend(&error))?
        .is_some();
    if already_split {
        return Err(StoreError::Rejected(format!(
            "parent contract {parent_contract_str} of task {parent_task} has already been split"
        )));
    }

    let parent_depth = validate_parent_for_split(&held.contract, parent_budget, children)?;
    Ok((mission_id, held, parent_depth))
}

fn record_split_children_tx(
    tx: &mut postgres::Transaction<'_>,
    mission_id: i64,
    held: &crate::coord_read::HeldContract,
    parent_depth: u8,
    parent_budget: u64,
    children: &[SplitChildSpec],
) -> Result<Vec<SplitChildRecorded>, StoreError> {
    let mut recorded = Vec::with_capacity(children.len());
    for child in children {
        let child_brief = masked(&child.brief);
        let child_task: i64 = tx
            .query_one(
                "select spawn_task_assign($1, 'ephemeral', $2, $3, $4, false, false, 2, null, null, null, null)",
                &[&mission_id, &child.worker.as_str(), &child_brief, &child.model.as_str()],
            )
            .map_err(|error| backend(&error))?
            .get(0);
        let child_contract = TaskContract {
            task: child_task,
            revision: 1,
            mission: mission_id,
            source: held.contract.source.clone(),
            base: held.contract.base.clone(),
            goal: child.goal.clone(),
            non_goals: child.non_goals.clone(),
            leases: child.leases.clone(),
            invariants: child.invariants.clone(),
            acceptance: child.acceptance.clone(),
            context: child.context.clone(),
            split_from: Some(ContractSplitRef {
                parent_contract: held.digest,
                parent_depth,
                parent_budget,
                allocated_budget: child.budget,
            }),
        };
        let text = canonical_text("contract", &child_contract)?;
        let digest = child_contract
            .digest()
            .map_err(|error| refused("contract", &error))?;
        let event: i64 = tx
            .query_one("select spawn_task_contract($1)", &[&text])
            .map_err(|error| backend(&error))?
            .get(0);
        recorded.push(SplitChildRecorded {
            task: child_task,
            event,
            digest,
            contract: child_contract,
        });
    }
    Ok(recorded)
}

fn validate_split_edge(edge: &SplitEdge) -> Result<(i64, Vec<i64>), StoreError> {
    if edge.children.is_empty() || edge.children.len() > MAX_CHILDREN_PER_SPLIT {
        return Err(StoreError::Rejected(format!(
            "split edge child count {} is outside 1..={MAX_CHILDREN_PER_SPLIT}",
            edge.children.len()
        )));
    }
    if edge.children.len() != edge.child_budgets.len() {
        return Err(StoreError::Rejected(format!(
            "split edge children ({}) and child_budgets ({}) length mismatch",
            edge.children.len(),
            edge.child_budgets.len()
        )));
    }
    if edge.parent_budget == 0 {
        return Err(StoreError::Rejected(
            "split edge parent_budget must be positive".to_string(),
        ));
    }
    let parent_budget_i64 = i64::try_from(edge.parent_budget).map_err(|_| {
        StoreError::Rejected(format!(
            "split edge parent_budget {} exceeds i64::MAX",
            edge.parent_budget
        ))
    })?;
    let mut seen = BTreeSet::new();
    let mut total: u64 = 0;
    let mut child_budgets_i64 = Vec::with_capacity(edge.child_budgets.len());
    for (child, &budget) in edge.children.iter().zip(&edge.child_budgets) {
        if !seen.insert(*child) {
            return Err(StoreError::Rejected(format!(
                "split edge contains duplicate child digest {child}"
            )));
        }
        if budget == 0 {
            return Err(StoreError::Rejected(format!(
                "split edge child {child} budget must be positive"
            )));
        }
        let budget_i64 = i64::try_from(budget).map_err(|_| {
            StoreError::Rejected(format!("split edge child budget {budget} exceeds i64::MAX"))
        })?;
        total = total
            .checked_add(budget)
            .ok_or_else(|| StoreError::Rejected("split edge child budget sum overflows".into()))?;
        child_budgets_i64.push(budget_i64);
    }
    if total > edge.parent_budget {
        return Err(StoreError::Rejected(format!(
            "split edge child budget sum {total} exceeds parent_budget {}",
            edge.parent_budget
        )));
    }
    unmasked("split_edge", edge)?;
    Ok((parent_budget_i64, child_budgets_i64))
}

fn save_split_edge_tx(
    tx: &mut postgres::Transaction<'_>,
    parent_task: i64,
    mission: i64,
    edge: &SplitEdge,
) -> Result<(), StoreError> {
    let (parent_budget_i64, child_budgets_i64) = validate_split_edge(edge)?;
    let parent_contract_str = edge.parent_contract.to_string();
    let parent_depth_i32 = i32::from(edge.parent_depth);
    let children_strs: Vec<String> = edge.children.iter().map(ToString::to_string).collect();
    let edge_json = serde_json::to_value(edge).map_err(|error| refused("split_edge", &error))?;
    let at_ms: i64 = tx
        .query_one("select spawn_now_ms()", &[])
        .map_err(|error| backend(&error))?
        .get(0);

    let inserted: Option<String> = tx
        .query_opt(
            "insert into coord_splits (
                 parent_contract, parent_task, mission, parent_depth, parent_budget,
                 children, child_budgets, split_edge, at_ms
             ) values ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             on conflict (parent_contract) do nothing
             returning parent_contract",
            &[
                &parent_contract_str,
                &parent_task,
                &mission,
                &parent_depth_i32,
                &parent_budget_i64,
                &children_strs,
                &child_budgets_i64,
                &edge_json,
                &at_ms,
            ],
        )
        .map_err(|error| backend(&error))?
        .map(|row| row.get(0));
    if inserted.is_some() {
        return Ok(());
    }

    let existing = tx
        .query_one(
            "select parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge
               from coord_splits
              where parent_contract = $1",
            &[&parent_contract_str],
        )
        .map_err(|error| backend(&error))?;
    let existing_parent_task: i64 = existing.get(0);
    let existing_mission: i64 = existing.get(1);
    let existing_depth: i32 = existing.get(2);
    let existing_budget: i64 = existing.get(3);
    let existing_children: Vec<String> = existing.get(4);
    let existing_child_budgets: Vec<i64> = existing.get(5);
    let existing_json: serde_json::Value = existing.get(6);
    let existing_parsed: SplitEdge = serde_json::from_value(existing_json)
        .map_err(|error| StoreError::Backend(format!("existing split_edge: {error}")))?;
    let existing_bytes =
        serde_json::to_vec(&existing_parsed).map_err(|error| refused("split_edge", &error))?;
    let new_bytes = serde_json::to_vec(edge).map_err(|error| refused("split_edge", &error))?;
    if existing_parent_task == parent_task
        && existing_mission == mission
        && existing_depth == parent_depth_i32
        && existing_budget == parent_budget_i64
        && existing_children == children_strs
        && existing_child_budgets == child_budgets_i64
        && existing_parsed == *edge
        && existing_bytes == new_bytes
    {
        return Ok(());
    }
    Err(StoreError::Rejected(format!(
        "conflicting split edge already recorded for parent contract {parent_contract_str}"
    )))
}

fn validate_split_children_pre_tx(
    parent_budget: u64,
    children: &[SplitChildSpec],
) -> Result<(), StoreError> {
    if children.is_empty() || children.len() > MAX_CHILDREN_PER_SPLIT {
        return Err(StoreError::Rejected(format!(
            "split child count {} is outside 1..={MAX_CHILDREN_PER_SPLIT}",
            children.len()
        )));
    }
    if parent_budget == 0 || i64::try_from(parent_budget).is_err() {
        return Err(StoreError::Rejected(format!(
            "split parent_budget {parent_budget} must be within 1..=i64::MAX"
        )));
    }
    let mut total: u64 = 0;
    for (idx, child) in children.iter().enumerate() {
        if child.brief.trim().is_empty() {
            return Err(StoreError::Rejected(format!(
                "split child {idx} brief cannot be empty"
            )));
        }
        if !matches!(child.model.as_str(), "default" | "cheap") {
            return Err(StoreError::Rejected(format!(
                "split child {idx} model {:?} must be 'default' or 'cheap'",
                child.model
            )));
        }
        if child.leases.is_empty() {
            return Err(StoreError::Rejected(format!(
                "split child {idx} must declare at least one lease"
            )));
        }
        if child.budget == 0 || i64::try_from(child.budget).is_err() {
            return Err(StoreError::Rejected(format!(
                "split child {idx} budget {} must be within 1..=i64::MAX",
                child.budget
            )));
        }
        total = total.checked_add(child.budget).ok_or_else(|| {
            StoreError::Rejected("split child budget sum overflows u64".to_string())
        })?;
    }
    if total > parent_budget {
        return Err(StoreError::Rejected(format!(
            "split child budget sum {total} exceeds parent_budget {parent_budget}"
        )));
    }
    for left in 0..children.len() {
        for right in (left + 1)..children.len() {
            for left_lease in &children[left].leases {
                for right_lease in &children[right].leases {
                    if left_lease.path.overlaps(&right_lease.path) {
                        return Err(StoreError::Rejected(format!(
                            "split children {left} and {right} hold overlapping leases"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_parent_for_split(
    parent: &TaskContract,
    parent_budget: u64,
    children: &[SplitChildSpec],
) -> Result<u8, StoreError> {
    if parent.leases.is_empty() {
        return Err(StoreError::Rejected(format!(
            "parent task {} contract has no leases to partition",
            parent.task
        )));
    }
    let parent_depth = match &parent.split_from {
        None => 0u8,
        Some(split_ref) => {
            if parent_budget > split_ref.allocated_budget {
                return Err(StoreError::Rejected(format!(
                    "parent_budget {parent_budget} exceeds parent contract allocated_budget {}",
                    split_ref.allocated_budget
                )));
            }
            split_ref.parent_depth.checked_add(1).ok_or_else(|| {
                StoreError::Rejected("parent fission depth overflows u8".to_string())
            })?
        }
    };
    if parent_depth
        .checked_add(1)
        .is_none_or(|next| next > MAX_FISSION_DEPTH)
    {
        return Err(StoreError::Rejected(format!(
            "parent task {} depth {parent_depth} exceeds max fission depth {MAX_FISSION_DEPTH}",
            parent.task
        )));
    }
    for (idx, child) in children.iter().enumerate() {
        for lease in &child.leases {
            if !parent
                .leases
                .iter()
                .any(|parent_lease| lease_subset_of(lease, parent_lease))
            {
                return Err(StoreError::Rejected(format!(
                    "split child {idx} lease {:?} is not covered by parent task {} leases",
                    lease, parent.task
                )));
            }
        }
        for required in &parent.invariants {
            if !child.invariants.contains(required) {
                return Err(StoreError::Rejected(format!(
                    "split child {idx} drops required parent invariant {required:?}"
                )));
            }
        }
    }
    Ok(parent_depth)
}

/// A sealed handoff as a report's SQL takes it: its JSON, refused when it
/// holds credential-shaped text ([`credential_free`]: masked, it would be
/// another record), and the digest of its canonical bytes.
pub(crate) fn handoff_args(
    handoff: &HandoffPacket,
) -> Result<(serde_json::Value, String), StoreError> {
    let packet = unmasked("handoff", handoff)?;
    let digest = handoff
        .digest()
        .map_err(|error| refused("handoff", &error))?;
    Ok((packet, digest.to_string()))
}

/// Refused when `record` holds credential-shaped text, the check every
/// coordination writer makes (`unmasked`): a writer that keeps a
/// record's bytes anywhere else (the context store) makes it first, so
/// bytes the store would refuse are never kept.
pub fn credential_free<R: Serialize>(what: &str, record: &R) -> Result<(), StoreError> {
    unmasked(what, record).map(|_| ())
}

/// `record`'s canonical `spawn-context-v1` bytes, as the text SQL takes.
pub(crate) fn canonical_text<R: Canonical>(what: &str, record: &R) -> Result<String, StoreError> {
    unmasked(what, record)?;
    let bytes = record.encode().map_err(|error| refused(what, &error))?;
    String::from_utf8(bytes).map_err(|error| refused(what, &error))
}

/// `record`'s JSON, refused when it holds credential-shaped text. The store
/// masks the free text SQL writes into a record (objective 171), but a
/// coordination record's text is part of its digest: masked, it would be
/// another record. Its writer masks such text before sealing it.
fn unmasked<R: Serialize>(what: &str, record: &R) -> Result<serde_json::Value, StoreError> {
    let value = serde_json::to_value(record).map_err(|error| refused(what, &error))?;
    if masked_strings(&value) == value {
        Ok(value)
    } else {
        Err(StoreError::Rejected(format!(
            "the {what} holds credential-shaped text: mask it before it is sealed"
        )))
    }
}

fn refused(what: &str, error: &dyn std::fmt::Display) -> StoreError {
    StoreError::Rejected(format!("{what} refused: {error}"))
}
