//! Coordination records read back from their projections
//! ([`spawn_core::coord`]): a task's latest contract ([`HeldContract`]),
//! any record by its digest ([`ContextRecord`], the fallback when the
//! `context` CAS copy was evicted), a mission's source, what a context
//! bundle folds ([`BundleSource`]: one snapshot, every list read in pages
//! in the order a bundle keeps it, so a fold reads no further than it
//! keeps) and where a task's checkpoint stands against main, which its
//! touched paths are measured from ([`TaskMerge`]).
//!
//! `jsonb` keeps a record's value, not its bytes (it reorders keys), so a
//! record is read back as its type and encoded again: one value has one
//! canonical encoding, and every reader checks the digest the log names
//! against the bytes it rebuilt before it hands the record on.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Deserialize;
use serde_json::Value;
use spawn_core::coord::{
    BaseRef, Canonical, CoordError, DecisionRecord, FileLockLease, HandoffPacket, LeaseMode,
    LeasePath, RepoPath, Sha256, Sibling, SplitEdge, TaskContract,
};
use spawn_core::id::CommitId;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// A task's latest contract revision, as `coord_contracts` keeps it, and
/// the bundle the task's session held before it, if any (the previous
/// revision's, or the latest contract of the session's previous task).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldContract {
    /// The revision.
    pub revision: u32,
    /// The digest of its canonical bytes, as recorded.
    pub digest: Sha256,
    /// The contract.
    pub contract: TaskContract,
    /// The bundle digest the session held before this revision.
    #[serde(default)]
    pub prior_bundle: Option<Sha256>,
}

impl HeldContract {
    /// Refuses a contract that is not task `task`'s recorded revision: one
    /// of another task or revision, or whose canonical bytes are not the
    /// recorded digest's.
    pub fn check(&self, task: i64) -> Result<(), String> {
        if self.contract.task != task || self.contract.revision != self.revision {
            return Err(format!(
                "the contract held for task {task} binds task {} revision {}",
                self.contract.task, self.contract.revision
            ));
        }
        let actual = self.contract.digest().map_err(|error| error.to_string())?;
        if actual != self.digest {
            return Err(format!(
                "task {task}'s contract revision {} rebuilds as {actual}, not the recorded {}",
                self.revision, self.digest
            ));
        }
        Ok(())
    }
}

/// An agent's sealed handoffs, newest first, and where the newest of them
/// stands in the control log (0 when it has sealed none): what a resident's
/// portable memory folds, and the generation a remote delivery carrying it
/// is fenced on (Phase 2A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandoffs {
    /// The `session_seq` of the newest `task.reported` of its tasks that
    /// holds a handoff, as `spawn_agent_handoff_gen` reads it.
    pub latest_seq: i64,
    /// Each handoff with its digest, newest first.
    pub records: Vec<(Sha256, HandoffPacket)>,
}

/// A coordination record the log holds, found by its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextRecord {
    /// A task's contract (`task.contracted`).
    Contract(TaskContract),
    /// A decision (`decision.recorded`).
    Decision(DecisionRecord),
    /// A sealed handoff (`task.reported`).
    Handoff(HandoffPacket),
}

impl ContextRecord {
    /// The record's canonical `spawn-context-v1` bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CoordError> {
        match self {
            Self::Contract(contract) => contract.encode(),
            Self::Decision(decision) => decision.encode(),
            Self::Handoff(handoff) => handoff.encode(),
        }
    }

    /// The record's kind, as its control record names it.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Contract(_) => "task.contracted",
            Self::Decision(_) => "decision.recorded",
            Self::Handoff(_) => "task.reported",
        }
    }
}

/// Task `$1`'s latest contract revision with the bundle its session held
/// before it.
const HELD_CONTRACT: &str = r"
select jsonb_build_object(
         'revision', c.revision, 'digest', c.digest, 'contract', c.contract,
         'prior_bundle',
         (select p.contract -> 'context' ->> 'bundle'
            from coord_contracts p join mission_tasks pk on pk.id = p.task
           where pk.session_id = k.session_id
             and (p.task < c.task or (p.task = c.task and p.revision < c.revision))
           order by p.task desc, p.revision desc limit 1))
  from coord_contracts c join mission_tasks k on k.id = c.task
 where c.task = $1
 order by c.revision desc limit 1";

/// The contract or decision whose digest is `$1`.
const CONTRACT_OR_DECISION: &str = r"
select 'contract', c.contract from coord_contracts c where c.digest = $1
union all
select 'decision', d.decision from coord_decisions d where d.digest = $1
limit 1";

/// The sealed handoff whose digest is `$1`, from its `task.reported`.
const HANDOFF: &str = r"
select e.kind -> 'detail' -> 'record' -> 'handoff'
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
   and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $1
 order by e.session_seq limit 1";

/// The latest `$2` sealed handoffs of agent `$1`'s tasks, newest first, with
/// the digest each `task.reported` names and where it stands in the control
/// log: what a resident's portable memory folds, and the generation a
/// remote delivery of it is fenced on (Phase 2A, `spawn_agent_handoff_gen`
/// over the very same rows).
const AGENT_HANDOFFS: &str = r"
select e.kind -> 'detail' -> 'record' ->> 'handoff_digest',
       e.kind -> 'detail' -> 'record' -> 'handoff',
       e.session_seq
  from mission_tasks k
  join spawn_events e
    on e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
   and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
   and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object'
 where k.agent_id = $1
 order by e.session_seq desc limit $2";

/// Mission `$1`'s first source; null when it names none.
const MISSION_SOURCE: &str = "select m.sources ->> 0 from mission_missions m where m.id = $1";

/// The decisions in force for task `$2` of mission `$1`: about the fleet,
/// the mission or the task, superseded by none.
macro_rules! in_force {
    () => {
        "d.superseded_by is null and (d.about = 'fleet' \
         or (d.about = 'mission' and d.about_id = $1) or (d.about = 'task' and d.about_id = $2))"
    };
}

/// The leases the open tasks of mission `$1` but `$2` hold (`coord_leases`
/// holds open tasks' only).
macro_rules! siblings_of {
    () => {
        " from coord_leases l join mission_tasks k on k.id = l.task \
         where k.mission_id = $1 and l.task <> $2"
    };
}

/// `latest`: the latest sealed handoff of each task of mission `$1` (its
/// latest `task.reported` that holds one), with that record's event id,
/// the digest it names and whether the task is open.
macro_rules! latest_handoffs {
    () => {
        r"with latest as (
  select h.task, h.event, h.digest, h.handoff, spawn_coord_task_open(h.task) as open
    from (select distinct on (k.id) k.id as task, e.id as event,
                 e.kind -> 'detail' -> 'record' ->> 'handoff_digest' as digest,
                 e.kind -> 'detail' -> 'record' -> 'handoff' as handoff
            from mission_tasks k
            join spawn_events e
              on e.session_id = 'session_control' and e.event_name = 'control.recorded'
             and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
             and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
             and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object'
           where k.mission_id = $1
           order by k.id, e.session_seq desc) h)"
    };
}

/// What mission `$1`'s bundle for task `$2` folds, counted: its text; the
/// last event it folds (the later of the coordination projections' last
/// and the newest latest sealed handoff); how many decisions are in force,
/// how many leases the other open tasks hold, and how many distinct facts
/// the latest sealed handoffs hold. No mission, no row.
const BUNDLE_HEAD: &str = concat!(
    latest_handoffs!(),
    "
select m.text,
       greatest(coalesce((select max(c.event) from coord_contracts c), 0),
                coalesce((select max(d.event) from coord_decisions d), 0),
                coalesce((select max(h.event) from latest h), 0)),
       (select count(*) from coord_decisions d where ",
    in_force!(),
    "),
       (select count(*)",
    siblings_of!(),
    "),
       (select count(distinct f.fact) from latest h
         cross join lateral jsonb_array_elements(h.handoff -> 'facts') as f(fact))
  from mission_missions m where m.id = $1"
);

/// A page of the decisions in force (`in_force!`), `$4` from the `$3`-th,
/// by digest byte for byte, the order a bundle names them in.
const DECISION_PAGE: &str = concat!(
    "select d.digest from coord_decisions d where ",
    in_force!(),
    " order by d.digest collate \"C\" offset $3 limit $4"
);

/// A page of the other open tasks' leases (`siblings_of!`), `$4` from the
/// `$3`-th, in a bundle's order: by task, then a file before a directory,
/// then by path byte for byte (a task holds one lease per kind and path).
const SIBLING_PAGE: &str = concat!(
    "select l.task, l.kind, l.path, l.mode",
    siblings_of!(),
    " order by l.task, l.kind = 'dir', l.path collate \"C\" offset $3 limit $4"
);

/// A page of mission `$1`'s latest sealed handoffs, `$3` from the `$2`-th,
/// best first (an open task's before a closed one's, then the newest), with
/// the digest each record names: only those that hold a fact no better one
/// does, so every handoff read gives the bundle a fact.
const HANDOFF_PAGE: &str = concat!(
    latest_handoffs!(),
    ",
best as (
  select distinct on (f.fact) h.task
    from latest h cross join lateral jsonb_array_elements(h.handoff -> 'facts') as f(fact)
   order by f.fact, h.open desc, h.event desc)
select h.digest, h.handoff from latest h
 where h.task in (select b.task from best b)
 order by h.open desc, h.event desc offset $2 limit $3"
);

/// Where task `$1`'s checkpoint `$2` stands against main: whether `$2`
/// is a checkpoint of the task's session at all, and the latest
/// `base_merged` checkpoint (main merged into its branch) recorded at or
/// before `$2` and after the revision that named the latest contract's base
/// (the first of the latest revisions with that base). Through the commit map.
const TASK_MERGE: &str = r"
with task as (select k.session_id from mission_tasks k where k.id = $1),
since as (select min(c.event) as event from coord_contracts c where c.task = $1 and c.revision >
  coalesce((select max(o.revision) from coord_contracts o where o.task = $1
              and o.contract -> 'base' ->> 'commit' is distinct from (select l.contract -> 'base'
                ->> 'commit' from coord_contracts l where l.task = $1 order by l.revision desc limit 1)), 0)),
head as (
  select max(e.id) as id from spawn_events e, task
   where e.session_id = task.session_id and e.event_name = 'artifact.committed'
     and e.kind -> 'detail' -> 'artifact' ->> 'commit' = $2)
select head.id is not null,
       (select coalesce(spawn_commit_now(m.commit), m.commit)
          from (select e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
                  from spawn_events e, task
                 where e.session_id = task.session_id and e.event_name = 'artifact.committed'
                   and e.kind -> 'detail' ->> 'reason' = 'base_merged'
                   and e.id > coalesce(since.event, 0) and e.id <= head.id
                 order by e.id desc limit 1) m)
  from head, since";

/// Where a task's checkpoint stands against main ([`PostgresStore::task_merge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskMerge {
    /// The checkpoint is none of the task's session: nothing can be
    /// measured against it.
    UnknownCheckpoint,
    /// No main merged into the task's branch since its contract's base was
    /// named: its changes are measured from that base.
    Unmerged,
    /// Main was last merged in by this `base_merged` merge commit: its
    /// changes are measured from the main it merged (the merge's second
    /// parent), never from the merge itself, which holds them.
    Merged(String),
}

/// Mutually exclusive post-report acceptance evidence for a task's latest
/// sealed handoff (`session_seq > reported_seq` bound to `handoff_digest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAcceptanceEvidence {
    /// No signed independent post-report acceptance has been recorded yet.
    Unverified,
    /// Accepted by a signed gate (`task.gated` with `verdict = 'accepted'`).
    Gate {
        /// Verifier identity (`verifier`).
        verifier: String,
        /// Digest of the gate harness/scenarios (`verifier_digest`).
        verifier_digest: Sha256,
        /// Canonical JSON digest of `task.gated` via [`evidence_record_digest`].
        evidence_digest: Sha256,
        /// Unpadded base64url Ed25519 signature (`attestation_signature`).
        signature: String,
    },
    /// Accepted by a signed attributed reviewer (`task.reviewed` with `accepted = true`).
    Review {
        /// Independent reviewer identity (`by`).
        reviewer: String,
        /// Canonical JSON digest of `task.reviewed` via [`evidence_record_digest`].
        evidence_digest: Sha256,
        /// Unpadded base64url Ed25519 signature (`attestation_signature`).
        signature: String,
    },
    /// Accepted by both a signed gate and a signed reviewer for a mixed contract.
    GateAndReview {
        /// Verifier identity (`verifier`).
        verifier: String,
        /// Digest of the gate script and scenarios (`verifier_digest`).
        verifier_digest: Sha256,
        /// Canonical JSON digest of `task.gated` via [`evidence_record_digest`].
        gate_evidence_digest: Sha256,
        /// Unpadded base64url Ed25519 gate signature (`attestation_signature`).
        gate_signature: String,
        /// Independent reviewer identity (`by`).
        reviewer: String,
        /// Canonical JSON digest of `task.reviewed` via [`evidence_record_digest`].
        review_evidence_digest: Sha256,
        /// Unpadded base64url Ed25519 review signature (`attestation_signature`).
        review_signature: String,
    },
}

/// Complete persisted coordination evidence for one task assembled in a
/// single `REPEATABLE READ` snapshot of PostgreSQL (`coord_contracts`,
/// `mission_tasks`, `spawn_events`, and `spawn_snapshots`) for chain export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskChainEvidence {
    /// Task's held contract revision and verified canonical digest.
    pub held: HeldContract,
    /// D6 root tree digest (`spawn_snapshots.tree`) for `held.contract.base.snapshot`.
    pub base_tree: String,
    /// Judged baseline commit (`record.base` for `Gate`, else `handoff_base`).
    pub judged_base: BaseRef,
    /// D6 root tree digest (`spawn_snapshots.tree`) for `judged_base`.
    pub judged_base_tree: String,
    /// Worker/agent identity that executed the task (`mission_tasks.agent_id`).
    pub producer: String,
    /// Digest of the task's latest verified [`HandoffPacket`].
    pub handoff_digest: Sha256,
    /// Latest sealed [`HandoffPacket`] recorded by `task.reported`.
    pub handoff: HandoffPacket,
    /// D6 snapshot digest (`spawn_snapshots.id`) matching `handoff.commit`.
    pub handoff_snapshot: Sha256,
    /// Effective result commit OID (merged `candidate` for `Gate`, else `handoff.commit`).
    pub result_commit: CommitId,
    /// D6 snapshot digest (`spawn_snapshots.id`) matching `result_commit`.
    pub result_snapshot: Sha256,
    /// D6 root tree digest (`spawn_snapshots.tree`) for `result_commit`.
    pub result_tree: String,
    /// Parent D6 snapshot digests (`spawn_snapshots.parents`) for `result_commit`.
    pub result_parents: Vec<Sha256>,
    /// Mutually exclusive signed post-report acceptance evidence (`Gate` | `Review` | `Unverified`).
    pub acceptance: TaskAcceptanceEvidence,
}

/// Persisted contract, handoff, and D6 snapshot metadata needed to sign an
/// independent gate or review attestation before inserting `attestation_signature`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSigningContext {
    /// Current revision counter on `mission_tasks.revisions`.
    pub revisions: i32,
    /// Task's held contract revision and verified canonical digest.
    pub held: HeldContract,
    /// D6 root tree digest for `held.contract.base.snapshot`.
    pub base_tree: String,
    /// Worker/agent identity that executed the task (`mission_tasks.agent_id`).
    pub producer: String,
    /// Effective handoff baseline (`held.contract.base`, or merged `main` if `base_merged`).
    pub handoff_base: BaseRef,
    /// D6 root tree digest for `handoff_base`.
    pub handoff_base_tree: String,
    /// Canonical digest of `handoff`.
    pub handoff_digest: Sha256,
    /// Latest sealed [`HandoffPacket`] matching `held.digest`.
    pub handoff: HandoffPacket,
    /// D6 snapshot digest matching `handoff.commit`.
    pub handoff_snapshot: Sha256,
    /// D6 root tree digest matching `handoff.commit`.
    pub handoff_tree: String,
    /// Whether the task's mission enforces a gate (`mission_missions.gate is not null`).
    pub has_mission_gate: bool,
}

/// Canonical digest of a control evidence record (`task.gated` / `task.reviewed`),
/// normalized through [`crate::control_mask::masked`] with top-level
/// `"attestation_signature"` stripped so sign-time and verify-time digests match.
pub fn evidence_record_digest(what: &str, record: &Value) -> Result<Sha256, StoreError> {
    let mut normalized = crate::control_mask::masked(record);
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("attestation_signature");
    }
    let bytes = serde_json::to_vec(&normalized)
        .map_err(|error| StoreError::Backend(format!("encode {what}: {error}")))?;
    Ok(Sha256::of(&bytes))
}

/// Latest sealed `task.reported` handoff for task `$1` matching contract digest `$2`.
const TASK_CHAIN_HANDOFF: &str = r"
select e.session_seq,
       e.kind -> 'detail' -> 'record' ->> 'handoff_digest',
       e.kind -> 'detail' -> 'record' -> 'handoff'
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
   and e.kind -> 'detail' -> 'record' ->> 'id' = $1
   and e.kind -> 'detail' -> 'record' -> 'handoff' ->> 'contract' = $2
   and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object'
 order by e.session_seq desc limit 1";

/// Latest accepted `task.gated` control record for task `$1` recorded after
/// `task.reported` sequence `$2` matching `handoff_digest` `$3`.
const TASK_CHAIN_GATED: &str = r"
select e.kind -> 'detail' -> 'record'
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.session_seq > $2
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
   and e.kind -> 'detail' -> 'record' ->> 'id' = $1
   and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'accepted'
   and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $3
 order by e.session_seq desc limit 1";

/// Latest accepted `task.reviewed` control record for task `$1` recorded after
/// `task.reported` sequence `$2` matching `handoff_digest` `$3`.
const TASK_CHAIN_REVIEWED: &str = r"
select e.kind -> 'detail' -> 'record'
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.session_seq > $2
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reviewed'
   and e.kind -> 'detail' -> 'record' ->> 'id' = $1
   and e.kind -> 'detail' -> 'record' ->> 'accepted' = 'true'
   and e.kind -> 'detail' -> 'record' ->> 'handoff_digest' = $3
 order by e.session_seq desc limit 1";

const SNAPSHOT_BY_ID: &str = "select id, git_oid, tree, parents from spawn_snapshots where id = $1";
const SNAPSHOT_BY_OID: &str =
    "select id, git_oid, tree, parents from spawn_snapshots where git_oid = $1";
const SPLIT_BY_PARENT: &str = r"
select parent_contract, parent_depth, parent_budget, children, child_budgets, split_edge
  from coord_splits
 where parent_contract = $1";
const CONTRACT_BY_DIGEST: &str = r"
select contract
  from coord_contracts
 where digest = $1
 order by task, revision
 limit 1";

fn parse_held_contract(task: i64, value: Value) -> Result<HeldContract, StoreError> {
    let held: HeldContract = serde_json::from_value(value)
        .map_err(|error| StoreError::Backend(format!("task {task}'s contract: {error}")))?;
    held.check(task).map_err(StoreError::Backend)?;
    Ok(held)
}

/// Read and digest-verify task `task`'s latest contract revision inside `tx`.
pub(crate) fn read_held_contract_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<HeldContract>, StoreError> {
    let Some(row) = tx
        .query_opt(HELD_CONTRACT, &[&task])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    parse_held_contract(task, row.get(0)).map(Some)
}

fn decode_split_edge_row(
    row: &postgres::Row,
    expected_parent: &Sha256,
) -> Result<SplitEdge, StoreError> {
    let parent_col: String = row.get(0);
    let depth_col: i32 = row.get(1);
    let budget_col: i64 = row.get(2);
    let children_col: Vec<String> = row.get(3);
    let child_budgets_col: Vec<i64> = row.get(4);
    let edge: SplitEdge = parse("split_edge", row.get(5))?;
    let expected_str = expected_parent.to_string();
    if edge.parent_contract != *expected_parent || parent_col != expected_str {
        return Err(StoreError::Backend(format!(
            "coord_splits row for {expected_str} disagrees with split_edge parent {}",
            edge.parent_contract
        )));
    }
    if i32::from(edge.parent_depth) != depth_col {
        return Err(StoreError::Backend(format!(
            "coord_splits row for {expected_str} depth {depth_col} disagrees with {}",
            edge.parent_depth
        )));
    }
    if edge.parent_budget == 0 || i64::try_from(edge.parent_budget).ok() != Some(budget_col) {
        return Err(StoreError::Backend(format!(
            "coord_splits row for {expected_str} budget {budget_col} disagrees with {}",
            edge.parent_budget
        )));
    }
    let edge_children: Vec<String> = edge.children.iter().map(ToString::to_string).collect();
    if edge_children.is_empty() || edge_children != children_col {
        return Err(StoreError::Backend(format!(
            "coord_splits row for {expected_str} children disagree with split_edge"
        )));
    }
    let edge_budgets = edge
        .child_budgets
        .iter()
        .map(|budget| {
            i64::try_from(*budget).map_err(|_| {
                StoreError::Backend(format!(
                    "coord_splits row for {expected_str} child budget {budget} exceeds i64"
                ))
            })
        })
        .collect::<Result<Vec<i64>, _>>()?;
    if edge_budgets != child_budgets_col {
        return Err(StoreError::Backend(format!(
            "coord_splits row for {expected_str} child_budgets disagree with split_edge"
        )));
    }
    Ok(edge)
}

fn get_split_edge_by_parent_tx(
    tx: &mut postgres::Transaction<'_>,
    parent_contract: &Sha256,
) -> Result<Option<SplitEdge>, StoreError> {
    let key = parent_contract.to_string();
    let Some(row) = tx
        .query_opt(SPLIT_BY_PARENT, &[&key])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    decode_split_edge_row(&row, parent_contract).map(Some)
}

fn parse_and_verify_contract(digest: &Sha256, body: Value) -> Result<TaskContract, StoreError> {
    let contract: TaskContract = parse("contract", body)?;
    let actual = contract
        .digest()
        .map_err(|error| StoreError::Backend(format!("contract {digest}: {error}")))?;
    if actual != *digest {
        return Err(StoreError::Backend(format!(
            "the contract recorded as {digest} rebuilds as {actual}"
        )));
    }
    Ok(contract)
}

fn get_contract_by_digest_tx(
    tx: &mut postgres::Transaction<'_>,
    digest: &Sha256,
) -> Result<Option<TaskContract>, StoreError> {
    let key = digest.to_string();
    let Some(row) = tx
        .query_opt(CONTRACT_BY_DIGEST, &[&key])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    parse_and_verify_contract(digest, row.get(0)).map(Some)
}

impl PostgresStore {
    /// Task `task`'s latest contract revision, checked against its recorded
    /// digest ([`HeldContract::check`]); none when it has no contract.
    pub fn task_contract_held(&self, task: i64) -> Result<Option<HeldContract>, StoreError> {
        let Some(value) = self.query_opt_json(HELD_CONTRACT, &[&task])? else {
            return Ok(None);
        };
        parse_held_contract(task, value).map(Some)
    }

    /// Read the [`SplitEdge`] recorded for `parent_contract` in `coord_splits`,
    /// or `None` when no split exists for that contract.
    pub fn get_split_edge_by_parent(
        &self,
        parent_contract: &Sha256,
    ) -> Result<Option<SplitEdge>, StoreError> {
        let key = parent_contract.to_string();
        let Some(row) = self.query_opt(SPLIT_BY_PARENT, &[&key])? else {
            return Ok(None);
        };
        decode_split_edge_row(&row, parent_contract).map(Some)
    }

    /// Read and digest-verify a [`TaskContract`] by its canonical `digest` from
    /// `coord_contracts`, or `None` if no contract matches.
    pub fn get_contract_by_digest(
        &self,
        digest: &Sha256,
    ) -> Result<Option<TaskContract>, StoreError> {
        let key = digest.to_string();
        let Some(row) = self.query_opt(CONTRACT_BY_DIGEST, &[&key])? else {
            return Ok(None);
        };
        parse_and_verify_contract(digest, row.get(0)).map(Some)
    }

    /// Collect all ancestor contracts, sibling contracts, and [`SplitEdge`]s
    /// required to prove the split provenance of `link_contract_digests`.
    ///
    /// Recursively walks `split_from.parent_contract` up to the root in one
    /// `REPEATABLE READ` snapshot, gathering every ancestor `TaskContract`, every
    /// `SplitEdge`, and every non-link sibling `TaskContract` referenced by each
    /// `SplitEdge.children` (deduplicated deterministically, excluding digests in
    /// `link_contract_digests`).
    pub fn get_split_provenance_for_contracts(
        &self,
        link_contract_digests: &[Sha256],
    ) -> Result<(Vec<TaskContract>, Vec<SplitEdge>), StoreError> {
        if link_contract_digests.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let link_set: BTreeSet<Sha256> = link_contract_digests.iter().copied().collect();
        let mut queue: VecDeque<Sha256> = link_set.iter().copied().collect();
        let mut visited: BTreeSet<Sha256> = BTreeSet::new();
        let mut collected_contracts: BTreeMap<Sha256, TaskContract> = BTreeMap::new();
        let mut collected_splits: BTreeMap<Sha256, SplitEdge> = BTreeMap::new();

        let mut client = self.lock();
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|error| crate::backend(&error))?;

        while let Some(digest) = queue.pop_front() {
            if !visited.insert(digest) {
                continue;
            }
            let maybe_contract = if let Some(existing) = collected_contracts.get(&digest) {
                Some(existing.clone())
            } else {
                get_contract_by_digest_tx(&mut tx, &digest)?
            };
            let Some(contract) = maybe_contract else {
                continue;
            };
            if !link_set.contains(&digest) {
                collected_contracts.insert(digest, contract.clone());
            }
            let Some(split_ref) = &contract.split_from else {
                continue;
            };
            let parent_digest = split_ref.parent_contract;
            queue.push_back(parent_digest);
            if collected_splits.contains_key(&parent_digest) {
                continue;
            }
            let Some(edge) = get_split_edge_by_parent_tx(&mut tx, &parent_digest)? else {
                continue;
            };
            for &sib_digest in &edge.children {
                if link_set.contains(&sib_digest) || collected_contracts.contains_key(&sib_digest) {
                    continue;
                }
                if let Some(sib_contract) = get_contract_by_digest_tx(&mut tx, &sib_digest)? {
                    collected_contracts.insert(sib_digest, sib_contract);
                }
            }
            collected_splits.insert(parent_digest, edge);
        }

        tx.commit().map_err(|error| crate::backend(&error))?;

        let parent_contracts: Vec<TaskContract> = collected_contracts.into_values().collect();
        let mut splits: Vec<SplitEdge> = collected_splits.into_values().collect();
        splits.sort_by(|left, right| {
            left.parent_depth
                .cmp(&right.parent_depth)
                .then_with(|| left.parent_contract.cmp(&right.parent_contract))
        });
        Ok((parent_contracts, splits))
    }

    /// The coordination record whose canonical bytes have `digest`: a
    /// contract, a decision or a sealed handoff the log holds, rebuilt and
    /// checked against `digest`; none when the log holds no such record.
    /// The handoff is looked for last, in the control log itself, which only
    /// the owner's logins read.
    pub fn context_record(&self, digest: &Sha256) -> Result<Option<ContextRecord>, StoreError> {
        let text = digest.to_string();
        let record = match self.query_opt(CONTRACT_OR_DECISION, &[&text])? {
            Some(row) => {
                let kind: String = row.get(0);
                let body: Value = row.get(1);
                if kind == "contract" {
                    ContextRecord::Contract(parse(&kind, body)?)
                } else {
                    ContextRecord::Decision(parse(&kind, body)?)
                }
            }
            None => match self.query_opt_json(HANDOFF, &[&text])? {
                Some(body) => ContextRecord::Handoff(parse("handoff", body)?),
                None => return Ok(None),
            },
        };
        let bytes = record
            .encode()
            .map_err(|error| StoreError::Backend(format!("{}: {error}", record.kind())))?;
        if Sha256::of(&bytes) != *digest {
            return Err(StoreError::Backend(format!(
                "the {} recorded as {digest} rebuilds as {}",
                record.kind(),
                Sha256::of(&bytes)
            )));
        }
        Ok(Some(record))
    }

    /// The latest `limit` handoffs sealed for agent `agent`'s tasks, newest
    /// first, each with its digest, and where the newest of them stands in
    /// the control log: what a resident's portable memory folds, and the
    /// generation a remote delivery carrying that memory is fenced on
    /// (Phase 2A). Both come from the one read, so the fence names the log
    /// the memory was folded from. A handoff whose bytes do not rebuild to
    /// the digest its record names is refused, so the memory holds the
    /// packets sealed.
    pub fn agent_sealed_handoffs(
        &self,
        agent: &str,
        limit: usize,
    ) -> Result<AgentHandoffs, StoreError> {
        let limit = i64::try_from(limit)
            .map_err(|error| StoreError::Backend(format!("a handoff limit: {error}")))?;
        let rows = self.query(AGENT_HANDOFFS, &[&agent, &limit])?;
        // Newest first: the first row's own place in the log, 0 when the
        // agent has sealed none.
        let latest_seq = rows.first().map_or(0, |row| row.get(2));
        let records = rows
            .iter()
            .map(|row| {
                let recorded: Option<String> = row.get(0);
                let packet: HandoffPacket = parse("handoff", row.get(1))?;
                let rebuilt = packet
                    .digest()
                    .map_err(|error| StoreError::Backend(format!("a recorded handoff: {error}")))?;
                if recorded.as_deref() != Some(rebuilt.to_string().as_str()) {
                    return Err(StoreError::Backend(format!(
                        "task {}'s handoff recorded as {} rebuilds as {rebuilt}",
                        packet.task,
                        recorded.unwrap_or_default()
                    )));
                }
                Ok((rebuilt, packet))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(AgentHandoffs {
            latest_seq,
            records,
        })
    }

    /// Mission `mission`'s first source, none when it names none: what a
    /// contract's source defaults to. Refused when there is no such
    /// mission.
    pub fn mission_source(&self, mission: i64) -> Result<Option<String>, StoreError> {
        self.query_opt(MISSION_SOURCE, &[&mission])?
            .map(|row| row.get(0))
            .ok_or_else(|| StoreError::Rejected(format!("no mission {mission}")))
    }

    /// `fold` over what mission `mission`'s context bundle for task `task`
    /// folds ([`BundleSource`]), in one snapshot: a read-only
    /// repeatable-read transaction, so its counts, its last event and every
    /// page agree. Refused when there is no such mission. The source holds
    /// this store's connection while `fold` runs: `fold` reads through it
    /// alone.
    pub fn fold_bundle<T>(
        &self,
        mission: i64,
        task: i64,
        fold: impl FnOnce(&mut BundleSource<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let said = |error: postgres::Error| crate::backend(&error).to_string();
        let mut client = self.lock();
        let mut transaction = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(said)?;
        let head = transaction
            .query_opt(BUNDLE_HEAD, &[&mission, &task])
            .map_err(said)?
            .ok_or_else(|| format!("no mission {mission}"))?;
        let count = |column: usize| {
            usize::try_from(head.get::<_, i64>(column))
                .map_err(|error| format!("mission {mission}'s bundle counts: {error}"))
        };
        let totals = BundleTotals {
            decisions: count(2)?,
            siblings: count(3)?,
            facts: count(4)?,
        };
        let mut source = BundleSource {
            transaction,
            mission,
            task,
            mission_text: head.get(0),
            through_event: head.get(1),
            totals,
        };
        let folded = fold(&mut source)?;
        source.transaction.commit().map_err(said)?;
        Ok(folded)
    }

    /// The mission of task `task`; none when there is no such task.
    pub fn task_mission(&self, task: i64) -> Result<Option<i64>, StoreError> {
        Ok(self
            .query_opt(
                "select mission_id from mission_tasks where id = $1",
                &[&task],
            )?
            .map(|row| row.get(0)))
    }

    /// Where task `task`'s checkpoint `checkpoint` stands against main
    /// ([`TaskMerge`]).
    pub fn task_merge(&self, task: i64, checkpoint: &str) -> Result<TaskMerge, StoreError> {
        let row = self.query_one(TASK_MERGE, &[&task, &checkpoint])?;
        Ok(
            match (row.get::<_, bool>(0), row.get::<_, Option<String>>(1)) {
                (false, _) => TaskMerge::UnknownCheckpoint,
                (true, None) => TaskMerge::Unmerged,
                (true, Some(merge)) => TaskMerge::Merged(merge),
            },
        )
    }

    /// Assemble [`TaskChainEvidence`] for contracted `task` in one
    /// `REPEATABLE READ` snapshot of PostgreSQL, or `None` if no contract or
    /// matching sealed handoff exists.
    pub fn task_chain_evidence(&self, task: i64) -> Result<Option<TaskChainEvidence>, StoreError> {
        let mut results = self.task_chain_evidences(&[task])?;
        Ok(results.pop().flatten())
    }

    /// Whether `task` has a signed post-report acceptance review (`task.reviewed`
    /// with `accepted = true` and `session_seq > reported_seq`) bound to
    /// `handoff_digest` from a reviewer distinct from `producer`.
    pub fn has_signed_review_for_handoff(
        &self,
        task: i64,
        handoff_digest: &Sha256,
        producer: &str,
    ) -> Result<bool, StoreError> {
        let mut client = self.lock();
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|error| crate::backend(&error))?;
        let Some(base) = read_task_base_tx(&mut tx, task)? else {
            return Ok(false);
        };
        if base.handoff_digest != *handoff_digest {
            return Ok(false);
        }
        let task_text = task.to_string();
        let handoff_text = handoff_digest.to_string();
        let Some(row) = tx
            .query_opt(
                TASK_CHAIN_REVIEWED,
                &[&task_text, &base.reported_seq, &handoff_text],
            )
            .map_err(|error| crate::backend(&error))?
        else {
            return Ok(false);
        };
        let record: Value = row.get(0);
        let Some(reviewer) = trimmed_field(&record, "by") else {
            return Ok(false);
        };
        if trimmed_field(&record, "attestation_signature").is_none() {
            return Ok(false);
        }
        Ok(!reviewer.trim().eq_ignore_ascii_case(producer.trim()))
    }

    /// Assemble [`TaskChainEvidence`] for all `tasks` in a single `REPEATABLE READ`
    /// read-only PostgreSQL transaction so multi-link exports see one consistent
    /// snapshot across contracts, handoffs, verdicts, and D6 trees.
    pub fn task_chain_evidences(
        &self,
        tasks: &[i64],
    ) -> Result<Vec<Option<TaskChainEvidence>>, StoreError> {
        let mut client = self.lock();
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|error| crate::backend(&error))?;
        let mut out = Vec::with_capacity(tasks.len());
        for &task in tasks {
            out.push(read_task_evidence_tx(&mut tx, task)?);
        }
        tx.commit().map_err(|error| crate::backend(&error))?;
        Ok(out)
    }

    /// Read the [`TaskSigningContext`] for `task` in one `REPEATABLE READ`
    /// read-only snapshot so `integrate` and `spawn task accept` can sign
    /// an independent Ed25519 attestation over its contract, handoff, and D6 trees.
    pub fn task_signing_context(
        &self,
        task: i64,
    ) -> Result<Option<TaskSigningContext>, StoreError> {
        let mut client = self.lock();
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|error| crate::backend(&error))?;
        let Some(base) = read_task_base_tx(&mut tx, task)? else {
            tx.commit().map_err(|error| crate::backend(&error))?;
            return Ok(None);
        };
        tx.commit().map_err(|error| crate::backend(&error))?;
        Ok(Some(TaskSigningContext {
            revisions: base.revisions,
            held: base.held,
            base_tree: base.base_tree,
            producer: base.producer,
            handoff_base: base.handoff_base,
            handoff_base_tree: base.handoff_base_tree,
            handoff_digest: base.handoff_digest,
            handoff: base.handoff,
            handoff_snapshot: base.handoff_snap.id,
            handoff_tree: base.handoff_snap.tree,
            has_mission_gate: base.has_mission_gate,
        }))
    }

    /// Read the persisted `(chain_digest, bundle)` row for `task_id` from
    /// `coord_chain_bundles`, or `None` when none has been sealed yet.
    pub fn get_chain_bundle(&self, task_id: i64) -> Result<Option<(String, Value)>, StoreError> {
        Ok(self
            .query_opt(
                "select chain_digest, bundle from coord_chain_bundles where task = $1",
                &[&task_id],
            )?
            .map(|row| (row.get(0), row.get(1))))
    }
}

struct SnapshotMeta {
    id: Sha256,
    git_oid: String,
    tree: String,
    parents: Vec<Sha256>,
}

struct TaskBaseTx {
    revisions: i32,
    held: HeldContract,
    base_tree: String,
    handoff_base: BaseRef,
    handoff_base_tree: String,
    producer: String,
    reported_seq: i64,
    handoff_digest: Sha256,
    handoff: HandoffPacket,
    handoff_snap: SnapshotMeta,
    has_mission_gate: bool,
}

fn read_snapshot_tx(
    tx: &mut postgres::Transaction<'_>,
    sql: &str,
    param: &str,
    label: &str,
) -> Result<Option<SnapshotMeta>, StoreError> {
    let Some(row) = tx
        .query_opt(sql, &[&param])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    let id_raw: String = row.get(0);
    let git_oid: String = row.get(1);
    let tree: String = row.get(2);
    let parents_raw: Vec<String> = row.get(3);
    let id: Sha256 = id_raw
        .parse()
        .map_err(|error| StoreError::Backend(format!("{label} snapshot {id_raw}: {error}")))?;
    let parents = parents_raw
        .into_iter()
        .map(|raw| {
            raw.parse()
                .map_err(|error| StoreError::Backend(format!("{label} parent {raw}: {error}")))
        })
        .collect::<Result<Vec<Sha256>, _>>()?;
    Ok(Some(SnapshotMeta {
        id,
        git_oid,
        tree,
        parents,
    }))
}

fn resolve_handoff_base_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
    held: &HeldContract,
    base_snap: &SnapshotMeta,
    handoff_commit: &CommitId,
) -> Result<(BaseRef, String), StoreError> {
    let row = tx
        .query_one(TASK_MERGE, &[&task, &handoff_commit.as_str()])
        .map_err(|error| crate::backend(&error))?;
    let known_checkpoint: bool = row.get(0);
    let merge_commit: Option<String> = row.get(1);
    let Some(merge_oid) = known_checkpoint.then_some(merge_commit).flatten() else {
        return Ok((held.contract.base.clone(), base_snap.tree.clone()));
    };
    let merge_snap =
        read_snapshot_tx(tx, SNAPSHOT_BY_OID, &merge_oid, "base_merge")?.ok_or_else(|| {
            StoreError::Backend(format!(
                "task {task}'s base_merged commit {merge_oid} has no D6 snapshot"
            ))
        })?;
    let main_parent_id = merge_snap.parents.get(1).ok_or_else(|| {
        StoreError::Backend(format!(
            "task {task}'s base_merged snapshot {} lacks main parent",
            merge_snap.id
        ))
    })?;
    let main_parent_str = main_parent_id.to_string();
    let main_snap = read_snapshot_tx(tx, SNAPSHOT_BY_ID, &main_parent_str, "base_merged_main")?
        .ok_or_else(|| {
            StoreError::Backend(format!(
                "task {task}'s base_merged main snapshot {main_parent_str} has no D6 snapshot"
            ))
        })?;
    let commit = CommitId::new(&main_snap.git_oid).map_err(|error| {
        StoreError::Backend(format!(
            "task {task}'s base_merged main commit {:?}: {error}",
            main_snap.git_oid
        ))
    })?;
    Ok((
        BaseRef {
            commit,
            snapshot: main_snap.id,
        },
        main_snap.tree,
    ))
}

fn read_task_base_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<TaskBaseTx>, StoreError> {
    let Some(held) = read_held_contract_tx(tx, task)? else {
        return Ok(None);
    };
    let task_row = tx
        .query_opt(
            "select k.agent_id, k.revisions, (m.gate is not null)
               from mission_tasks k
               join mission_missions m on m.id = k.mission_id
              where k.id = $1",
            &[&task],
        )
        .map_err(|error| crate::backend(&error))?
        .ok_or_else(|| StoreError::Backend(format!("task {task} has no row in mission_tasks")))?;
    let producer: String = task_row.get(0);
    let revisions: i32 = task_row.get(1);
    let has_mission_gate: bool = task_row.get(2);
    let task_text = task.to_string();
    let held_digest_text = held.digest.to_string();
    let Some(reported_row) = tx
        .query_opt(TASK_CHAIN_HANDOFF, &[&task_text, &held_digest_text])
        .map_err(|error| crate::backend(&error))?
    else {
        return Ok(None);
    };
    let reported_seq: i64 = reported_row.get(0);
    let recorded: Option<String> = reported_row.get(1);
    let handoff: HandoffPacket = parse("handoff", reported_row.get(2))?;
    let handoff_digest = handoff
        .digest()
        .map_err(|error| StoreError::Backend(format!("task {task}'s handoff: {error}")))?;
    if recorded.as_deref() != Some(handoff_digest.to_string().as_str()) {
        return Err(StoreError::Backend(format!(
            "task {task}'s handoff recorded as {} rebuilds as {handoff_digest}",
            recorded.unwrap_or_default()
        )));
    }
    let base_snap_str = held.contract.base.snapshot.to_string();
    let base_snap =
        read_snapshot_tx(tx, SNAPSHOT_BY_ID, &base_snap_str, "base")?.ok_or_else(|| {
            StoreError::Backend(format!(
                "task {task}'s base snapshot {base_snap_str} has no D6 snapshot"
            ))
        })?;
    let (handoff_base, handoff_base_tree) =
        resolve_handoff_base_tx(tx, task, &held, &base_snap, &handoff.commit)?;
    let handoff_snap = read_snapshot_tx(tx, SNAPSHOT_BY_OID, handoff.commit.as_str(), "handoff")?
        .ok_or_else(|| {
        StoreError::Backend(format!(
            "task {task}'s handoff commit {} has no D6 snapshot",
            handoff.commit.as_str()
        ))
    })?;
    Ok(Some(TaskBaseTx {
        revisions,
        held,
        base_tree: base_snap.tree,
        handoff_base,
        handoff_base_tree,
        producer,
        reported_seq,
        handoff_digest,
        handoff,
        handoff_snap,
        has_mission_gate,
    }))
}

fn trimmed_field(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(ToOwned::to_owned)
}

struct GateAcceptanceResolved {
    judged_base: BaseRef,
    judged_base_tree: String,
    result_commit: CommitId,
    result_snap: SnapshotMeta,
    acceptance: TaskAcceptanceEvidence,
}

fn resolve_gate_acceptance_tx(
    tx: &mut postgres::Transaction<'_>,
    base: &TaskBaseTx,
    record: &Value,
) -> Result<Option<GateAcceptanceResolved>, StoreError> {
    let Some(candidate_str) = trimmed_field(record, "candidate") else {
        return Ok(None);
    };
    let Ok(candidate_commit) = CommitId::new(&candidate_str) else {
        return Ok(None);
    };
    let Some(hc) = trimmed_field(record, "handoff_commit") else {
        return Ok(None);
    };
    if hc != base.handoff.commit.as_str() {
        return Ok(None);
    }
    let (Some(verifier), Some(vd_str), Some(signature)) = (
        trimmed_field(record, "verifier"),
        trimmed_field(record, "verifier_digest"),
        trimmed_field(record, "attestation_signature"),
    ) else {
        return Ok(None);
    };
    let Ok(verifier_digest) = vd_str.parse::<Sha256>() else {
        return Ok(None);
    };
    let task_id = base.held.contract.task;
    let base_str = trimmed_field(record, "base")
        .ok_or_else(|| StoreError::Backend(format!("task {task_id}'s gated record lacks base")))?;
    let judged_base_commit = CommitId::new(&base_str)
        .map_err(|error| StoreError::Backend(format!("task {task_id}'s gated base: {error}")))?;
    let judged_base_snap = read_snapshot_tx(
        tx,
        SNAPSHOT_BY_OID,
        judged_base_commit.as_str(),
        "judged_base",
    )?
    .ok_or_else(|| {
        StoreError::Backend(format!(
            "task {task_id}'s gated base {} has no D6 snapshot",
            judged_base_commit.as_str()
        ))
    })?;
    let Some(result_snap) =
        read_snapshot_tx(tx, SNAPSHOT_BY_OID, candidate_commit.as_str(), "result")?
    else {
        return Err(StoreError::Backend(format!(
            "task {task_id}'s gated candidate {} has no D6 snapshot",
            candidate_commit.as_str()
        )));
    };
    let evidence_digest = evidence_record_digest("task.gated", record)?;
    Ok(Some(GateAcceptanceResolved {
        judged_base: BaseRef {
            commit: judged_base_commit,
            snapshot: judged_base_snap.id,
        },
        judged_base_tree: judged_base_snap.tree,
        result_commit: candidate_commit,
        result_snap,
        acceptance: TaskAcceptanceEvidence::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        },
    }))
}

fn resolve_review_acceptance(record: &Value) -> Result<TaskAcceptanceEvidence, StoreError> {
    let Some(reviewer) = trimmed_field(record, "by") else {
        return Ok(TaskAcceptanceEvidence::Unverified);
    };
    let Some(signature) = trimmed_field(record, "attestation_signature") else {
        return Ok(TaskAcceptanceEvidence::Unverified);
    };
    let evidence_digest = evidence_record_digest("task.reviewed", record)?;
    Ok(TaskAcceptanceEvidence::Review {
        reviewer,
        evidence_digest,
        signature,
    })
}

fn read_task_evidence_tx(
    tx: &mut postgres::Transaction<'_>,
    task: i64,
) -> Result<Option<TaskChainEvidence>, StoreError> {
    let Some(base) = read_task_base_tx(tx, task)? else {
        return Ok(None);
    };
    let task_text = task.to_string();
    let handoff_digest_text = base.handoff_digest.to_string();
    let mut judged_base = base.handoff_base.clone();
    let mut judged_base_tree = base.handoff_base_tree.clone();
    let mut result_commit = base.handoff.commit.clone();
    let mut result_snapshot = base.handoff_snap.id;
    let mut result_tree = base.handoff_snap.tree.clone();
    let mut result_parents = base.handoff_snap.parents.clone();
    let gated = tx
        .query_opt(
            TASK_CHAIN_GATED,
            &[&task_text, &base.reported_seq, &handoff_digest_text],
        )
        .map_err(|error| crate::backend(&error))?
        .map(|row| resolve_gate_acceptance_tx(tx, &base, &row.get::<_, Value>(0)))
        .transpose()?
        .flatten();
    let reviewed = tx
        .query_opt(
            TASK_CHAIN_REVIEWED,
            &[&task_text, &base.reported_seq, &handoff_digest_text],
        )
        .map_err(|error| crate::backend(&error))?
        .map(|row| resolve_review_acceptance(&row.get::<_, Value>(0)))
        .transpose()?;
    let acceptance = match (gated, reviewed) {
        (Some(resolved), maybe_review) => {
            judged_base = resolved.judged_base;
            judged_base_tree = resolved.judged_base_tree;
            result_commit = resolved.result_commit;
            result_snapshot = resolved.result_snap.id;
            result_tree = resolved.result_snap.tree;
            result_parents = resolved.result_snap.parents;
            match (resolved.acceptance, maybe_review) {
                (
                    TaskAcceptanceEvidence::Gate {
                        verifier,
                        verifier_digest,
                        evidence_digest: gate_evidence_digest,
                        signature: gate_signature,
                    },
                    Some(TaskAcceptanceEvidence::Review {
                        reviewer,
                        evidence_digest: review_evidence_digest,
                        signature: review_signature,
                    }),
                ) => TaskAcceptanceEvidence::GateAndReview {
                    verifier,
                    verifier_digest,
                    gate_evidence_digest,
                    gate_signature,
                    reviewer,
                    review_evidence_digest,
                    review_signature,
                },
                (gate_acc, _) => gate_acc,
            }
        }
        (None, Some(review_acc)) => review_acc,
        (None, None) => TaskAcceptanceEvidence::Unverified,
    };
    Ok(Some(TaskChainEvidence {
        held: base.held,
        base_tree: base.base_tree,
        judged_base,
        judged_base_tree,
        producer: base.producer,
        handoff_digest: base.handoff_digest,
        handoff: base.handoff,
        handoff_snapshot: base.handoff_snap.id,
        result_commit,
        result_snapshot,
        result_tree,
        result_parents,
        acceptance,
    }))
}

/// A record of kind `what` from its `jsonb` value.
fn parse<R: serde::de::DeserializeOwned>(what: &str, body: Value) -> Result<R, StoreError> {
    serde_json::from_value(body).map_err(|error| {
        StoreError::Backend(format!("the recorded {what} does not parse: {error}"))
    })
}

/// What a mission's context bundle for one task folds, in one snapshot
/// ([`PostgresStore::fold_bundle`]): the mission's text, the last event the
/// bundle folds, how many items each list holds in all ([`BundleTotals`]),
/// and each list in pages, in the order a bundle keeps it, so a fold reads
/// no further than it keeps (and one page more).
pub struct BundleSource<'a> {
    transaction: postgres::Transaction<'a>,
    mission: i64,
    task: i64,
    /// The mission's text: the bundle names its digest as its goal.
    pub mission_text: String,
    /// The last event the bundle folds: the later of the coordination
    /// projections' last and the newest latest sealed handoff of the
    /// mission.
    pub through_event: i64,
    /// How many items each list holds in all.
    pub totals: BundleTotals,
}

/// How many decisions, sibling leases and facts a bundle could name: the
/// whole of each list its pages read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleTotals {
    /// The decisions in force about the fleet, the mission or the task.
    pub decisions: usize,
    /// The leases the mission's other open tasks hold.
    pub siblings: usize,
    /// The distinct facts of the mission's latest sealed handoffs.
    pub facts: usize,
}

impl BundleSource<'_> {
    /// The decisions in force, `limit` of them from the `offset`-th, by
    /// digest.
    pub fn decisions(&mut self, offset: usize, limit: usize) -> Result<Vec<Sha256>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(DECISION_PAGE, &[&self.mission, &self.task, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(|row| {
                row.get::<_, String>(0)
                    .parse()
                    .map_err(|error| StoreError::Backend(format!("a decision digest: {error}")))
            })
            .collect()
    }

    /// The leases the mission's other open tasks hold, `limit` of them from
    /// the `offset`-th, in the order a bundle names them.
    pub fn siblings(&mut self, offset: usize, limit: usize) -> Result<Vec<Sibling>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(SIBLING_PAGE, &[&self.mission, &self.task, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(|row| {
                let task = row.get(0);
                lease_of(row.get(1), row.get(2), row.get(3))
                    .map(|lease| Sibling { task, lease })
                    .map_err(|error| StoreError::Backend(format!("task {task}'s lease: {error}")))
            })
            .collect()
    }

    /// The mission's latest sealed handoffs that hold a fact no better one
    /// does, `limit` of them from the `offset`-th, best first: an open
    /// task's before a closed one's, then the newest. A handoff whose bytes
    /// do not rebuild to the digest its record names is refused, so every
    /// fact folded from these is the one sealed.
    pub fn handoffs(
        &mut self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<HandoffPacket>, StoreError> {
        let (offset, limit) = bounds(offset, limit)?;
        self.transaction
            .query(HANDOFF_PAGE, &[&self.mission, &offset, &limit])
            .map_err(|error| crate::backend(&error))?
            .iter()
            .map(|row| {
                let digest: Option<String> = row.get(0);
                let packet: HandoffPacket = serde_json::from_value(row.get(1))
                    .map_err(|error| StoreError::Backend(format!("a recorded handoff: {error}")))?;
                let rebuilt = packet
                    .digest()
                    .map_err(|error| StoreError::Backend(format!("a recorded handoff: {error}")))?;
                if digest.as_deref() != Some(rebuilt.to_string().as_str()) {
                    return Err(StoreError::Backend(format!(
                        "task {}'s handoff recorded as {} rebuilds as {rebuilt}",
                        packet.task,
                        digest.unwrap_or_default()
                    )));
                }
                Ok(packet)
            })
            .collect()
    }
}

/// A page's offset and limit as SQL takes them.
fn bounds(offset: usize, limit: usize) -> Result<(i64, i64), StoreError> {
    let sql = |n: usize| {
        i64::try_from(n).map_err(|error| StoreError::Backend(format!("a page bound: {error}")))
    };
    Ok((sql(offset)?, sql(limit)?))
}

/// A lease as `coord_leases` holds it: its kind, root and mode.
fn lease_of(kind: &str, root: &str, mode: &str) -> Result<FileLockLease, String> {
    let root = RepoPath::new(root).map_err(|error| error.to_string())?;
    let path = match kind {
        "file" => LeasePath::File(root),
        "dir" => LeasePath::Dir(root),
        other => return Err(format!("a lease of kind {other:?}")),
    };
    let mode = match mode {
        "exclusive" => LeaseMode::Exclusive,
        "shared" => LeaseMode::Shared,
        other => return Err(format!("a lease held {other:?}")),
    };
    Ok(FileLockLease { path, mode })
}

/// One sibling lease, `{task, kind, path, mode}` as `coord_leases` holds it.
pub(crate) fn sibling(value: &Value) -> Result<(i64, FileLockLease), String> {
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let task = value
        .get("task")
        .and_then(Value::as_i64)
        .ok_or("a sibling lease names no task")?;
    Ok((task, lease_of(field("kind"), field("path"), field("mode"))?))
}
