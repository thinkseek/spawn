//! Drift in the store ([`spawn_core::coord::DriftRecord`]): what the
//! integrator and the dispatcher read to judge a move under an open task,
//! the record they write (`spawn_task_drifted`), and the drifts the
//! dispatcher has yet to act on.
//!
//! - [`PostgresStore::drift_targets`]: the open contracted tasks on a
//!   source (or on all), each with its latest contract and its session's
//!   latest checkpoint, judged when main moves there or the checkpoint is
//!   new;
//! - [`PostgresStore::mission_handoffs`]: the latest sealed handoff of each
//!   task of a mission, each checked against its recorded digest, and
//!   whether its task is open: the facts a bundle folds and drift
//!   classification cites;
//! - [`PostgresStore::lease_holders`]: the leases other open tasks hold on
//!   a source, read when a checkpoint touches paths outside its leases;
//! - [`PostgresStore::task_drifted`]: the record, keyed
//!   `drift-<task>-main-<to>` or `drift-<task>-sib-<event>`, refused unless
//!   its cause is recorded (docs/design.md §14);
//! - [`PostgresStore::pending_drifts`]: every drift of an open task under
//!   a contract its latest revision still holds (`valid_digests`: the
//!   latest, or one it only extends with shared leases), so an automatic
//!   extension answers no drift and a substantive revision answers them all.

use serde::Deserialize;
use serde_json::Value;
use spawn_core::control::{ControlRecord, TaskDriftedRecord};
use spawn_core::coord::{Canonical, DriftAction, DriftCause, FileLockLease, HandoffPacket};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::coord_read::{HeldContract, sibling};

/// An open contracted task on a source, as drift detection reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriftTarget {
    /// The task.
    pub task: i64,
    /// Its mission.
    pub mission: i64,
    /// Its worker's session.
    pub session_id: String,
    /// The commit of its session's latest checkpoint; none before any.
    #[serde(default)]
    pub head: Option<String>,
    /// That checkpoint's `artifact.committed` event id.
    #[serde(default)]
    pub head_event: Option<i64>,
    /// Its latest contract.
    pub held: HeldContract,
}

/// The latest sealed handoff of a task of a mission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionHandoff {
    /// The `task.reported` record's event id.
    pub event: i64,
    /// Whether its task is still open.
    pub open: bool,
    /// The handoff, checked against the digest its record names.
    pub packet: HandoffPacket,
}

/// A drift of an open task under its latest contract, for the dispatcher.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingDrift {
    /// The drifted task.
    pub task: i64,
    /// Its mission.
    pub mission: i64,
    /// Its worker.
    pub agent_id: String,
    /// Its worker's session.
    pub session_id: String,
    /// The `task.drifted` record's event id.
    pub event: i64,
    /// What moved.
    pub cause: DriftCause,
    /// What it asks of the dispatcher.
    pub action: DriftAction,
    /// Main was merged into the task's branch since (a `base_merged`
    /// checkpoint or a `merge.conflicted` in its session after the drift):
    /// a rebase it asked for is done.
    pub merged: bool,
}

/// The open contracted tasks on `$1` (on every source for null) but `$2`,
/// each with its latest contract and its session's latest checkpoint.
const DRIFT_TARGETS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', k.id, 'mission', k.mission_id, 'session_id', k.session_id,
         'head', h.commit, 'head_event', h.id,
         'held', jsonb_build_object('revision', c.revision, 'digest', c.digest,
                                    'contract', c.contract))
       order by k.id), '[]'::jsonb)
  from mission_tasks k
  cross join lateral (select l.revision, l.digest, l.contract, l.source from coord_contracts l
                       where l.task = k.id order by l.revision desc limit 1) c
  left join lateral (select e.id, e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
                       from spawn_events e
                      where e.session_id = k.session_id and e.event_name = 'artifact.committed'
                      order by e.id desc limit 1) h on true
 where ($1::text is null or c.source = $1) and k.id is distinct from $2::bigint
   and spawn_coord_task_open(k.id)";

/// The latest sealed handoff of each task of mission `$1`, with the digest
/// its `task.reported` names, that record's event id and whether the task
/// is open.
const MISSION_HANDOFFS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object('digest', h.digest, 'handoff', h.handoff,
                                             'event', h.event,
                                             'open', spawn_coord_task_open(h.task))
                          order by h.task), '[]'::jsonb)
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
         order by k.id, e.session_seq desc) h";

/// The leases open tasks but `$2` hold on source `$1`.
const LEASE_HOLDERS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', l.task, 'kind', l.kind, 'path', l.path, 'mode', l.mode)
       order by l.task, l.kind, l.path), '[]'::jsonb)
  from coord_leases l where l.source = $1 and l.task <> $2";

/// Every drift of an open task under a contract its latest revision still
/// holds (`valid_digests`), oldest first.
const PENDING_DRIFTS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', k.id, 'mission', k.mission_id, 'agent_id', k.agent_id,
         'session_id', k.session_id, 'event', e.id,
         'cause', e.kind -> 'detail' -> 'record' -> 'cause',
         'action', e.kind -> 'detail' -> 'record' -> 'action',
         'merged', exists (select 1 from spawn_events m
                            where m.session_id = k.session_id and m.id > e.id
                              and (m.event_name = 'merge.conflicted'
                                   or (m.event_name = 'artifact.committed'
                                       and m.kind -> 'detail' ->> 'reason' = 'base_merged'))))
       order by k.id, e.id), '[]'::jsonb)
  from spawn_events e
  join mission_tasks k on k.id = spawn_record_id(e.kind -> 'detail' -> 'record' ->> 'id')
  cross join lateral (select spawn_coord_held_digests(l.valid_digests, l.digest) as valid_digests
                        from coord_contracts l where l.task = k.id
                       order by l.revision desc limit 1) c
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.drifted'
   and e.kind -> 'detail' -> 'record' ->> 'contract' = any(c.valid_digests)
   and spawn_coord_task_open(k.id)";

impl PostgresStore {
    /// The open contracted tasks on `source` (on every source for `None`),
    /// but `except` (the task whose landing moved main), each with its
    /// latest contract, checked against its recorded digest, and its
    /// session's latest checkpoint.
    pub fn drift_targets(
        &self,
        source: Option<&str>,
        except: Option<i64>,
    ) -> Result<Vec<DriftTarget>, StoreError> {
        let value = self.query_json(DRIFT_TARGETS, &[&source, &except])?;
        let targets: Vec<DriftTarget> = serde_json::from_value(value)
            .map_err(|error| StoreError::Backend(format!("drift targets: {error}")))?;
        for target in &targets {
            target
                .held
                .check(target.task)
                .map_err(StoreError::Backend)?;
        }
        Ok(targets)
    }

    /// The latest sealed handoff of each task of mission `mission`, by task,
    /// each with its `task.reported`'s event id and whether its task is
    /// open; a handoff whose bytes do not rebuild to the digest its record
    /// names is refused, so every fact folded from these is the one sealed.
    pub fn mission_handoffs(&self, mission: i64) -> Result<Vec<MissionHandoff>, StoreError> {
        let rows = self.query_json(MISSION_HANDOFFS, &[&mission])?;
        let rows = rows.as_array().cloned().unwrap_or_default();
        let mut packets = Vec::with_capacity(rows.len());
        for row in rows {
            let digest = row
                .get("digest")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let packet: HandoffPacket = serde_json::from_value(row["handoff"].clone())
                .map_err(|error| StoreError::Backend(format!("a recorded handoff: {error}")))?;
            let rebuilt = packet
                .digest()
                .map_err(|error| StoreError::Backend(format!("a recorded handoff: {error}")))?;
            if rebuilt.to_string() != digest {
                return Err(StoreError::Backend(format!(
                    "task {}'s handoff recorded as {digest} rebuilds as {rebuilt}",
                    packet.task
                )));
            }
            packets.push(MissionHandoff {
                event: row.get("event").and_then(Value::as_i64).unwrap_or_default(),
                open: row.get("open").and_then(Value::as_bool).unwrap_or(false),
                packet,
            });
        }
        Ok(packets)
    }

    /// The leases the open tasks but `task` hold on `source`, by task.
    pub fn lease_holders(
        &self,
        source: &str,
        task: i64,
    ) -> Result<Vec<(i64, FileLockLease)>, StoreError> {
        let rows = self.query_json(LEASE_HOLDERS, &[&source, &task])?;
        rows.as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(sibling)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| StoreError::Backend(format!("the leases on {source}: {error}")))
    }

    /// Record `drift` (`task.drifted`) and return its event id; the same
    /// key again returns the event already made. Refused when the drift
    /// has no canonical bytes, its task is closed, its contract is not the
    /// task's latest, or its cause names no recorded move or checkpoint.
    pub fn task_drifted(&self, drift: &TaskDriftedRecord) -> Result<i64, StoreError> {
        drift
            .check()
            .map_err(|error| StoreError::Rejected(format!("drift refused: {error}")))?;
        let record = serde_json::to_value(ControlRecord::TaskDrifted(Box::new(drift.clone())))
            .map_err(|error| StoreError::Rejected(format!("drift refused: {error}")))?;
        Ok(self
            .query_one("select spawn_task_drifted($1)", &[&record])?
            .get(0))
    }

    /// Every drift of an open task under a contract its latest revision
    /// still holds, oldest first by task.
    pub fn pending_drifts(&self) -> Result<Vec<PendingDrift>, StoreError> {
        let value = self.query_json(PENDING_DRIFTS, &[])?;
        serde_json::from_value(value)
            .map_err(|error| StoreError::Backend(format!("pending drifts: {error}")))
    }
}
