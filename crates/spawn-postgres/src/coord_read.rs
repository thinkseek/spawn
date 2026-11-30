//! Coordination records read back from their projections
//! ([`spawn_core::coord`]): a task's latest contract ([`HeldContract`]),
//! any record by its digest ([`ContextRecord`], the fallback when the
//! `context` CAS copy was evicted), what a context bundle folds
//! ([`BundleInputs`]) and where a task's checkpoint stands against main,
//! which its touched paths are measured from ([`TaskMerge`]).
//!
//! `jsonb` keeps a record's value, not its bytes (it reorders keys), so a
//! record is read back as its type and encoded again: one value has one
//! canonical encoding, and every reader checks the digest the log names
//! against the bytes it rebuilt before it hands the record on.

use serde::Deserialize;
use serde_json::Value;
use spawn_core::coord::{
    Canonical, CoordError, DecisionRecord, FileLockLease, HandoffPacket, LeaseMode, LeasePath,
    RepoPath, Sha256, TaskContract,
};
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

/// What a mission's context bundle folds, read in one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleInputs {
    /// The mission's first source, if it names one.
    pub source: Option<String>,
    /// The mission's text: the bundle names its digest as the goal.
    pub mission_text: String,
    /// The last event the coordination projections fold.
    pub through_event: i64,
    /// The decisions in force about the mission, the task or the fleet.
    pub decisions: Vec<Sha256>,
    /// The leases the mission's other open tasks hold.
    pub siblings: Vec<(i64, FileLockLease)>,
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

/// What mission `$1`'s bundle folds for task `$2`.
const BUNDLE_INPUTS: &str = r"
select jsonb_build_object(
  'source', m.sources ->> 0,
  'mission_text', m.text,
  'through_event', greatest(coalesce((select max(event) from coord_contracts), 0),
                            coalesce((select max(event) from coord_decisions), 0)),
  'decisions', coalesce((select jsonb_agg(d.digest order by d.digest) from coord_decisions d
                          where d.superseded_by is null
                            and (d.about = 'fleet'
                                 or (d.about = 'mission' and d.about_id = $1)
                                 or (d.about = 'task' and d.about_id = $2))), '[]'::jsonb),
  'siblings', coalesce((select jsonb_agg(jsonb_build_object(
                          'task', l.task, 'kind', l.kind, 'path', l.path, 'mode', l.mode)
                          order by l.task, l.kind, l.path)
                          from coord_leases l join mission_tasks k on k.id = l.task
                         where k.mission_id = $1 and l.task <> $2), '[]'::jsonb))
  from mission_missions m where m.id = $1";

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

impl PostgresStore {
    /// Task `task`'s latest contract revision, checked against its recorded
    /// digest ([`HeldContract::check`]); none when it has no contract.
    pub fn task_contract_held(&self, task: i64) -> Result<Option<HeldContract>, StoreError> {
        let Some(value) = self.query_opt_json(HELD_CONTRACT, &[&task])? else {
            return Ok(None);
        };
        let held: HeldContract = serde_json::from_value(value)
            .map_err(|error| StoreError::Backend(format!("task {task}'s contract: {error}")))?;
        held.check(task).map_err(StoreError::Backend)?;
        Ok(Some(held))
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

    /// What mission `mission`'s context bundle folds for task `task`; none
    /// when there is no such mission.
    pub fn bundle_inputs(
        &self,
        mission: i64,
        task: i64,
    ) -> Result<Option<BundleInputs>, StoreError> {
        let Some(value) = self.query_opt_json(BUNDLE_INPUTS, &[&mission, &task])? else {
            return Ok(None);
        };
        bundle_inputs(&value)
            .map(Some)
            .map_err(|error| StoreError::Backend(format!("mission {mission}'s bundle: {error}")))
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
}

/// A record of kind `what` from its `jsonb` value.
fn parse<R: Canonical>(what: &str, body: Value) -> Result<R, StoreError> {
    serde_json::from_value(body).map_err(|error| {
        StoreError::Backend(format!("the recorded {what} does not parse: {error}"))
    })
}

/// [`BundleInputs`] from [`BUNDLE_INPUTS`]'s object.
fn bundle_inputs(value: &Value) -> Result<BundleInputs, String> {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let mission_text = text("mission_text").ok_or("no mission text")?;
    let through_event = value
        .get("through_event")
        .and_then(Value::as_i64)
        .ok_or("no through_event")?;
    let decisions = value
        .get("decisions")
        .and_then(Value::as_array)
        .ok_or("no decisions")?
        .iter()
        .map(|digest| {
            digest
                .as_str()
                .ok_or_else(|| "a decision digest is not text".to_string())?
                .parse::<Sha256>()
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let siblings = value
        .get("siblings")
        .and_then(Value::as_array)
        .ok_or("no siblings")?
        .iter()
        .map(sibling)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BundleInputs {
        source: text("source"),
        mission_text,
        through_event,
        decisions,
        siblings,
    })
}

/// One sibling lease, `{task, kind, path, mode}` as `coord_leases` holds it.
pub(crate) fn sibling(value: &Value) -> Result<(i64, FileLockLease), String> {
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let task = value
        .get("task")
        .and_then(Value::as_i64)
        .ok_or("a sibling lease names no task")?;
    let root = RepoPath::new(field("path")).map_err(|error| error.to_string())?;
    let path = match field("kind") {
        "file" => LeasePath::File(root),
        "dir" => LeasePath::Dir(root),
        other => return Err(format!("a lease of kind {other:?}")),
    };
    let mode = match field("mode") {
        "exclusive" => LeaseMode::Exclusive,
        "shared" => LeaseMode::Shared,
        other => return Err(format!("a lease held {other:?}")),
    };
    Ok((task, FileLockLease { path, mode }))
}
