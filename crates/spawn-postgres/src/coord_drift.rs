//! Drift detection targets, lease holders, and pending drift reads/writes.

use serde::Deserialize;
use spawn_core::control::{ControlRecord, TaskDriftedRecord};
use spawn_core::coord::{DriftAction, DriftCause, FileLockLease};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::coord_read::{HeldContract, sibling};

/// Open contracted task on a source for drift detection.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriftTarget {
    /// Task id.
    pub task: i64,
    /// Mission id.
    pub mission: i64,
    /// Worker session id.
    pub session_id: String,
    /// Latest checkpoint commit since assignment, if any.
    #[serde(default)]
    pub head: Option<String>,
    /// Event id of `head`.
    #[serde(default)]
    pub head_event: Option<i64>,
    /// Latest held contract.
    pub held: HeldContract,
}

/// Open task drift under a still-held contract revision.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingDrift {
    /// Drifted task id.
    pub task: i64,
    /// Mission id.
    pub mission: i64,
    /// Worker agent id.
    pub agent_id: String,
    /// Worker session id.
    pub session_id: String,
    /// `task.drifted` event id.
    pub event: i64,
    /// Drift cause.
    pub cause: DriftCause,
    /// Requested dispatcher action.
    pub action: DriftAction,
    /// Whether main was merged into the task branch since the drift.
    pub merged: bool,
}

const DRIFT_TARGETS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', k.id, 'mission', k.mission_id, 'session_id', k.session_id,
         'head', h.commit, 'head_event', h.id,
         'held', jsonb_build_object('revision', c.revision, 'digest', c.digest, 'contract', c.contract))
       order by k.id), '[]'::jsonb)
  from mission_tasks k
  cross join lateral (select l.revision, l.digest, l.contract, l.source from coord_contracts l
                       where l.task = k.id order by l.revision desc limit 1) c
  left join lateral (select e.id, e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
                       from spawn_events e
                      where e.session_id = k.session_id and e.event_name = 'artifact.committed'
                        and e.id > coalesce((select min(a.id) from spawn_events a
                              where a.session_id = 'session_control' and a.event_name = 'control.recorded'
                                and a.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                                and a.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'), 0)
                      order by e.id desc limit 1) h on true
 where ($1::text is null or c.source = $1) and k.id is distinct from $2::bigint
   and spawn_coord_task_open(k.id)";

const LEASE_HOLDERS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', l.task, 'kind', l.kind, 'path', l.path, 'mode', l.mode)
       order by l.task, l.kind, l.path), '[]'::jsonb)
  from coord_leases l where l.source = $1 and l.task <> $2";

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
  cross join lateral (select spawn_coord_held_digests(l.task, l.revision) as valid_digests
                        from (select c.task, c.revision from coord_contracts c where c.task = k.id
                               order by c.revision desc limit 1) l) c
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.drifted'
   and e.kind -> 'detail' -> 'record' ->> 'contract' = any(c.valid_digests)
   and spawn_coord_task_open(k.id)";

impl PostgresStore {
    /// Open contracted tasks on `source` (or all sources) excluding `except`, digest-verified.
    pub fn drift_targets(
        &self,
        source: Option<&str>,
        except: Option<i64>,
    ) -> Result<Vec<DriftTarget>, StoreError> {
        let targets: Vec<DriftTarget> =
            serde_json::from_value(self.query_json(DRIFT_TARGETS, &[&source, &except])?)
                .map_err(|e| StoreError::Backend(format!("drift targets: {e}")))?;
        for target in &targets {
            target
                .held
                .check(target.task)
                .map_err(StoreError::Backend)?;
        }
        Ok(targets)
    }

    /// Active leases held on `source` by open tasks other than `task`.
    pub fn lease_holders(
        &self,
        source: &str,
        task: i64,
    ) -> Result<Vec<(i64, FileLockLease)>, StoreError> {
        self.query_json(LEASE_HOLDERS, &[&source, &task])?
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(sibling)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| StoreError::Backend(format!("the leases on {source}: {e}")))
    }

    /// Record `task.drifted` and return its event id.
    pub fn task_drifted(&self, drift: &TaskDriftedRecord) -> Result<i64, StoreError> {
        let reject =
            |e: &dyn std::fmt::Display| StoreError::Rejected(format!("drift refused: {e}"));
        drift.check().map_err(|e| reject(&e))?;
        let record = serde_json::to_value(ControlRecord::TaskDrifted(Box::new(drift.clone())))
            .map_err(|e| reject(&e))?;
        self.query_scalar("select spawn_task_drifted($1)", &[&record])
    }

    /// All pending drifts for open tasks under still-held contract revisions.
    pub fn pending_drifts(&self) -> Result<Vec<PendingDrift>, StoreError> {
        serde_json::from_value(self.query_json(PENDING_DRIFTS, &[])?)
            .map_err(|e| StoreError::Backend(format!("pending drifts: {e}")))
    }
}
