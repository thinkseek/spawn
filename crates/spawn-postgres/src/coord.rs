//! Multi-agent coordination writes: contracts, decisions, handoffs, chain bundles, and task splits.

use std::collections::BTreeSet;

use serde::Serialize;
use spawn_core::coord::{
    Acceptance, Canonical, ContextRef, ContractSplitRef, DecisionRecord, FileLockLease,
    HandoffPacket, Invariant, MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, NonEmpty, Sha256,
    SplitEdge, TaskContract, Text, lease_subset_of,
};
use spawn_core::port::StoreError;

use crate::coord_read::read_held_contract_tx;
use crate::missions::masked;
use crate::{PostgresStore, backend};

/// Specification for one child task created by [`PostgresStore::task_split_contracted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitChildSpec {
    /// Worker label for the ephemeral child task.
    pub worker: String,
    /// Brief recorded on the child task.
    pub brief: String,
    /// Model profile (`"default"` or `"cheap"`).
    pub model: String,
    /// Contract goal for this child task.
    pub goal: Text<4096>,
    /// Explicit non-goals on this child contract.
    pub non_goals: Vec<Text<200>>,
    /// Scoped file/directory leases held by this child.
    pub leases: BTreeSet<FileLockLease>,
    /// Invariants enforced on this child.
    pub invariants: BTreeSet<Invariant>,
    /// Non-empty acceptance criteria.
    pub acceptance: NonEmpty<Vec<Acceptance>>,
    /// Pre-folded context bundle reference.
    pub context: ContextRef,
    /// Positive budget units allocated to this child.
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
    /// Recorded revision-1 contract.
    pub contract: TaskContract,
}

/// Atomic fission outcome returned by [`PostgresStore::task_split_contracted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSplitRecorded {
    /// Cancelled parent task ID.
    pub parent_task: i64,
    /// Shared mission ID.
    pub mission: i64,
    /// Canonical digest of the split parent contract.
    pub parent_contract: Sha256,
    /// Persisted [`SplitEdge`] in `coord_splits`.
    pub split_edge: SplitEdge,
    /// Assigned and contracted child tasks in proposal order.
    pub children: Vec<SplitChildRecorded>,
}

impl PostgresStore {
    /// Record `contract` as its task's next revision (`task.contracted`) and return its event id.
    pub fn task_contract(&self, contract: &TaskContract) -> Result<i64, StoreError> {
        let text = canonical_text("contract", contract)?;
        self.query_scalar("select spawn_task_contract($1)", &[&text])
    }

    /// Record `decision` (`decision.recorded`) and return its event id.
    pub fn decision_record(&self, decision: &DecisionRecord) -> Result<i64, StoreError> {
        let text = canonical_text("decision", decision)?;
        self.query_scalar("select spawn_decision_record($1)", &[&text])
    }

    /// Store a delivered task's report sealed as `handoff`.
    pub fn task_reported_handoff(&self, handoff: &HandoffPacket) -> Result<bool, StoreError> {
        let (packet, digest) = handoff_args(handoff)?;
        self.query_scalar(
            "select spawn_task_reported($1, $2, $3, $4, $5)",
            &[
                &handoff.task,
                &handoff.summary.as_str(),
                &handoff.commit.as_str(),
                &packet,
                &digest,
            ],
        )
    }

    /// Upsert a verified self-authenticating chain bundle JSON for `task_id`.
    pub fn save_chain_bundle(
        &self,
        task_id: i64,
        chain_digest: &str,
        bundle: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let sealed_at_ms = self.now_ms()?;
        self.exec_void(
            "insert into coord_chain_bundles (task, chain_digest, bundle, sealed_at_ms) \
             values ($1, $2, $3, $4) on conflict (task) do update set \
             chain_digest = excluded.chain_digest, bundle = excluded.bundle, sealed_at_ms = excluded.sealed_at_ms",
            &[&task_id, &chain_digest, bundle, &sealed_at_ms],
        )
    }

    /// Persist a [`SplitEdge`] into `coord_splits` for `parent_task` / `mission`.
    pub fn save_split_edge(
        &self,
        parent_task: i64,
        mission: i64,
        edge: &SplitEdge,
    ) -> Result<(), StoreError> {
        self.in_tx(|tx| {
            tx.execute("select spawn_lock_migrate_shared()", &[])
                .map_err(|error| backend(&error))?;
            save_split_edge_tx(tx, parent_task, mission, edge)
        })
    }

    /// Atomically cancel `parent_task`, assign and contract `children`, and persist the [`SplitEdge`].
    pub fn task_split_contracted(
        &self,
        parent_task: i64,
        parent_budget: u64,
        children: &[SplitChildSpec],
    ) -> Result<TaskSplitRecorded, StoreError> {
        validate_split_children_pre_tx(parent_budget, children)?;
        self.in_tx(|tx| {
            tx.execute("select spawn_lock_migrate_shared()", &[])
                .map_err(|error| backend(&error))?;
            let (mission_id, held, parent_depth) =
                lock_and_validate_split_parent_tx(tx, parent_task, parent_budget, children)?;
            tx.execute("select spawn_task_cancel($1)", &[&parent_task])
                .map_err(|error| backend(&error))?;
            let recorded_children = record_split_children_tx(
                tx,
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
            save_split_edge_tx(tx, parent_task, mission_id, &split_edge)?;
            Ok(TaskSplitRecorded {
                parent_task,
                mission: mission_id,
                parent_contract: held.digest,
                split_edge,
                children: recorded_children,
            })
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
    tx.execute(
        "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
        &[&mission_id],
    )
    .map_err(|error| backend(&error))?;
    let state_row = tx
        .query_opt(
            "select k.state, m.state, (m.gate is not null) from mission_tasks k \
             join mission_missions m on m.id = k.mission_id where k.id = $1",
            &[&parent_task],
        )
        .map_err(|error| backend(&error))?
        .ok_or_else(|| StoreError::Rejected(format!("no task {parent_task}")))?;
    let (task_state, mission_state, has_gate): (String, String, bool) =
        (state_row.get(0), state_row.get(1), state_row.get(2));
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
    if tx
        .query_opt(
            "select 1 from coord_splits where parent_contract = $1",
            &[&parent_contract_str],
        )
        .map_err(|error| backend(&error))?
        .is_some()
    {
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
            intent: None,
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
        child_budgets_i64.push(i64::try_from(budget).map_err(|_| {
            StoreError::Rejected(format!("split edge child budget {budget} exceeds i64::MAX"))
        })?);
        total = total
            .checked_add(budget)
            .ok_or_else(|| StoreError::Rejected("split edge child budget sum overflows".into()))?;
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
    if tx
        .query_opt(
            "insert into coord_splits (parent_contract, parent_task, mission, parent_depth, \
             parent_budget, children, child_budgets, split_edge, at_ms) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             on conflict (parent_contract) do nothing returning parent_contract",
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
        .is_some()
    {
        return Ok(());
    }
    let existing = tx
        .query_one(
            "select parent_task, mission, parent_depth, parent_budget, children, child_budgets, split_edge \
             from coord_splits where parent_contract = $1",
            &[&parent_contract_str],
        )
        .map_err(|error| backend(&error))?;
    let existing_parsed: SplitEdge = serde_json::from_value(existing.get(6))
        .map_err(|error| StoreError::Backend(format!("existing split_edge: {error}")))?;
    let existing_bytes =
        serde_json::to_vec(&existing_parsed).map_err(|error| refused("split_edge", &error))?;
    let new_bytes = serde_json::to_vec(edge).map_err(|error| refused("split_edge", &error))?;
    if existing.get::<_, i64>(0) == parent_task
        && existing.get::<_, i64>(1) == mission
        && existing.get::<_, i32>(2) == parent_depth_i32
        && existing.get::<_, i64>(3) == parent_budget_i64
        && existing.get::<_, Vec<String>>(4) == children_strs
        && existing.get::<_, Vec<i64>>(5) == child_budgets_i64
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
    for (left, a) in children.iter().enumerate() {
        for (offset, b) in children[left + 1..].iter().enumerate() {
            let right = left + 1 + offset;
            if a.leases
                .iter()
                .any(|al| b.leases.iter().any(|bl| al.path.overlaps(&bl.path)))
            {
                return Err(StoreError::Rejected(format!(
                    "split children {left} and {right} hold overlapping leases"
                )));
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
        if let Some(lease) = child
            .leases
            .iter()
            .find(|l| !parent.leases.iter().any(|pl| lease_subset_of(l, pl)))
        {
            return Err(StoreError::Rejected(format!(
                "split child {idx} lease {lease:?} is not covered by parent task {} leases",
                parent.task
            )));
        }
        if let Some(req) = parent
            .invariants
            .iter()
            .find(|inv| !child.invariants.contains(inv))
        {
            return Err(StoreError::Rejected(format!(
                "split child {idx} drops required parent invariant {req:?}"
            )));
        }
    }
    Ok(parent_depth)
}

pub(crate) fn handoff_args(
    handoff: &HandoffPacket,
) -> Result<(serde_json::Value, String), StoreError> {
    let packet = unmasked("handoff", handoff)?;
    let digest = handoff
        .digest()
        .map_err(|error| refused("handoff", &error))?;
    Ok((packet, digest.to_string()))
}

/// Reject `record` if any string field contains credential-shaped text.
pub fn credential_free<R: Serialize>(what: &str, record: &R) -> Result<(), StoreError> {
    unmasked(what, record).map(|_| ())
}

pub(crate) fn canonical_text<R: Canonical>(what: &str, record: &R) -> Result<String, StoreError> {
    unmasked(what, record)?;
    let bytes = record.encode().map_err(|error| refused(what, &error))?;
    String::from_utf8(bytes).map_err(|error| refused(what, &error))
}

fn unmasked<R: Serialize>(what: &str, record: &R) -> Result<serde_json::Value, StoreError> {
    let value = serde_json::to_value(record).map_err(|error| refused(what, &error))?;
    let locations = credential_locations(&value);
    if locations.is_empty() {
        Ok(value)
    } else {
        let shown = locations
            .iter()
            .take(MAX_NAMED_FIELDS)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = locations.len().saturating_sub(MAX_NAMED_FIELDS);
        let tail = if more > 0 {
            format!("; and {more} more field(s)")
        } else {
            String::new()
        };
        Err(StoreError::Rejected(format!(
            "the {what} holds credential-shaped text: {} field(s) changed under redact: \
             {shown}{tail}: mask it before it is sealed",
            locations.len()
        )))
    }
}

/// How many offending fields a refusal names before it is truncated.
const MAX_NAMED_FIELDS: usize = 8;
/// How many characters of a masked field excerpt the refusal carries.
const FIELD_EXCERPT_CHARS: usize = 160;

/// Walk a serialized record and name every string field the structured
/// credential policy changes, with the rule that matched and a masked excerpt so
/// the worker can locate and fix the field in one round.
fn credential_locations(value: &serde_json::Value) -> Vec<String> {
    let mut locations = Vec::new();
    collect_credential_locations(value, "$", &mut locations);
    locations
}

fn collect_credential_locations(value: &serde_json::Value, path: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            let (masked, hits) = spawn_core::redact::redact_record_traced(text);
            if masked == *text {
                return;
            }
            let rules = hits
                .iter()
                .map(|hit| hit.rule)
                .collect::<Vec<_>>()
                .join(",");
            let excerpt = masked_excerpt(&masked, FIELD_EXCERPT_CHARS);
            out.push(format!("{path} [{rules}] masked as `{excerpt}`"));
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_credential_locations(item, &format!("{path}[{index}]"), out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                collect_credential_locations(item, &format!("{path}.{key}"), out);
            }
        }
        _ => {}
    }
}

/// A bounded, single-line rendering of a masked field for a refusal note.
fn masked_excerpt(text: &str, max_chars: usize) -> String {
    let one_line = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let mut chars = one_line.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn refused(what: &str, error: &dyn std::fmt::Display) -> StoreError {
    StoreError::Rejected(format!("{what} refused: {error}"))
}

#[cfg(test)]
mod credential_gate_tests {
    use super::*;
    use serde_json::json;

    /// The standalone 65/71-character pure-alphabetic selector names from the
    /// rejected handoffs. The Log policy's stray-key-row heuristic flags them;
    /// the structured Record policy must treat them as words.
    const COMPANION_PROGRESS: &str =
        "companionApplyLiveProgressSupportsBothPrefixesAndUpdatesTurnPhase";
    const COMPANION_STREAM: &str =
        "companionTurnStreamPhaseStreamingDeltaConfirmationAndInterruptLifecycle";

    #[test]
    fn word_like_selector_rows_and_verification_hex_pass_record_gate() {
        let record = json!({
            "summary": "Companion turn-stream work verified; release.ll=26fae89176e8 matches \
                        the build. TMPDIR=/tmp is fine; spawn and spawn-gate are not on PATH.",
            "facts": [
                {"claim": "release.ll=26fae89176e8 reproduced green",
                 "evidence": {"type": "test", "name": COMPANION_PROGRESS, "passed": true}},
                {"claim": "stream lifecycle passes",
                 "evidence": {"type": "test", "name": COMPANION_STREAM, "passed": true}}
            ]
        });
        credential_free("handoff", &record).expect("word-like rows must not be credentials");
    }

    #[test]
    fn genuine_token_refusal_names_field_rule_and_masked_value_only() {
        // Split at runtime so the source contains no raw github-pat literal;
        // the concatenated fixture value is identical to the original.
        let token = concat!("ghp_", "0123456789abcdefABCDEF0123");
        let record = json!({
            "summary": format!("rotated the deploy token {token} in CI"),
            "facts": [
                {"claim": "release.ll=26fae89176e8 ok", "evidence": {"kind": "Check"}}
            ]
        });
        let error = credential_free("handoff", &record).unwrap_err();
        let message = match error {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(
            message.contains("holds credential-shaped text"),
            "backbone phrase missing: {message}"
        );
        assert!(message.contains("mask it before it is sealed"));
        assert!(
            message.contains("$.summary"),
            "field path missing: {message}"
        );
        assert!(message.contains("prefixed-key"), "rule missing: {message}");
        assert!(
            message.contains("[redacted]"),
            "masked excerpt missing: {message}"
        );
        assert!(
            !message.contains(token),
            "raw token leaked into refusal: {message}"
        );
    }

    #[test]
    fn assignment_secret_names_fact_claim_path_and_assignment_rule() {
        let secret = "hunter2";
        let record = json!({
            "summary": "deployed",
            "facts": [
                {"claim": format!("set PGPASSWORD={secret} for the backup job"),
                 "evidence": {"kind": "Check"}}
            ]
        });
        let message = match credential_free("handoff", &record).unwrap_err() {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(
            message.contains("$.facts[0].claim"),
            "path missing: {message}"
        );
        assert!(
            message.contains("secret-assignment"),
            "rule missing: {message}"
        );
        assert!(!message.contains(secret), "raw secret leaked: {message}");
    }

    #[test]
    fn refusal_caps_named_fields_and_reports_remainder() {
        let facts: Vec<serde_json::Value> = (0..MAX_NAMED_FIELDS + 3)
            .map(|i| {
                json!({"claim": format!("token ghp_{:040x}", i), "evidence": {"kind": "Check"}})
            })
            .collect();
        let record = json!({"facts": facts});
        let message = match credential_free("handoff", &record).unwrap_err() {
            StoreError::Rejected(message) => message,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert!(message.contains("11 field(s) changed"), "{message}");
        assert!(message.contains("and 3 more field(s)"), "{message}");
        assert_eq!(message.matches("$.facts[").count(), MAX_NAMED_FIELDS);
    }
}
