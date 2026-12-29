//! Verifiable workspace checkpoint reads and human fork/rollback/handoff action bindings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::node_proto::handoff::{
    CheckpointAttachments, DataClassification, LatestConfirmedCheckpoint, TaskSyncAssessment,
    TaskSyncInput, assess_task_sync, json_string_array,
};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::remote_jobs::RemoteCheckpointRow;

/// Summary of the latest remote job attached to a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActiveRemoteJob {
    /// Remote job identifier.
    pub job_id: String,
    /// Current job ledger state.
    pub state: String,
    /// Fleet cell identifier.
    pub cell_id: String,
    /// Active holding node id, if leased.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// Active holding node name, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// True if the holding node is active, not lost, and not drained.
    pub node_online: bool,
    /// Current monotonic lease epoch.
    pub lease_epoch: i64,
    /// Engine name recorded in `spec.inputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model identifier recorded in `spec.inputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Base 40-hex commit OID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

/// One confirmed checkpoint in a task's lineage with engine/model/node context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpointEntry {
    /// Job identifier that emitted this checkpoint.
    pub job_id: String,
    /// Lease epoch that confirmed this checkpoint.
    pub lease_epoch: i64,
    /// Monotonic turn sequence.
    pub turn_seq: i64,
    /// Originating node identifier.
    pub node_id: String,
    /// Originating node name, if resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// Confirmed snapshot digest.
    pub snapshot_digest: String,
    /// Confirmed tree digest.
    pub tree_digest: String,
    /// Optional context bundle digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Optional transcript tail digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_tail_digest: Option<String>,
    /// Checkpoint trigger reason.
    pub reason: String,
    /// Optional short progress summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional uploaded delta byte count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_bytes: Option<i64>,
    /// Confirmation timestamp (ms).
    pub recorded_at_ms: i64,
    /// Producing engine, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Producing model, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the underlying `spawn_snapshots` row is still `live`.
    pub snapshot_live: bool,
}

/// Task checkpoint & sync-risk projection returned by `GET /api/tasks/<n>/checkpoints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpointView {
    /// Task identifier.
    pub task_id: i64,
    /// Owning mission identifier.
    pub mission_id: i64,
    /// Current task state.
    pub task_state: String,
    /// Latest remote job attached to the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job: Option<TaskActiveRemoteJob>,
    /// Sync freshness, unsynced risk, and recoverable scope.
    pub sync: TaskSyncAssessment,
    /// Confirmed checkpoints across this task's remote jobs (newest first).
    pub checkpoints: Vec<TaskCheckpointEntry>,
}

/// Authoritative destination node facts for cross-model handoff authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffTargetNodeFacts {
    /// Destination node identifier.
    pub node_id: String,
    /// Destination node fleet cell identifier.
    pub cell_id: String,
    /// True when active, not drained, and not lost.
    pub eligible: bool,
    /// Advertised node labels.
    pub labels: Vec<String>,
    /// Models advertised for `target_engine`.
    pub authorized_models: Vec<String>,
    /// Advertised data classification tier.
    pub classification: DataClassification,
}

/// Authoritative source job and destination node facts for handoff validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffAuthFacts {
    /// Source job cell identifier.
    pub job_cell_id: String,
    /// Source job project identifier.
    pub job_project: String,
    /// Source job engine.
    pub source_engine: String,
    /// Source job model.
    pub source_model: String,
    /// Mandatory labels required by job and mission.
    pub required_labels: Vec<String>,
    /// Resolved destination node facts, if present.
    pub target_node: Option<HandoffTargetNodeFacts>,
}

fn decode_checkpoint_entry(row: &postgres::Row) -> TaskCheckpointEntry {
    TaskCheckpointEntry {
        job_id: row.get(0),
        lease_epoch: row.get(1),
        turn_seq: row.get(2),
        node_id: row.get(3),
        node_name: row.get(4),
        snapshot_digest: row.get(5),
        tree_digest: row.get(6),
        context_bundle_digest: row.get(7),
        transcript_tail_digest: row.get(8),
        reason: row.get(9),
        summary: row.get(10),
        delta_bytes: row.get(11),
        recorded_at_ms: row.get(12),
        engine: row.get(13),
        model: row.get(14),
        snapshot_live: row.get(15),
    }
}

fn parse_node_classification(spec: Option<&Value>) -> DataClassification {
    match spec
        .and_then(|s| s.get("data_classification"))
        .and_then(Value::as_str)
    {
        Some("restricted") => DataClassification::Restricted {},
        Some("confidential") => DataClassification::Confidential {},
        _ => DataClassification::Internal {},
    }
}

impl PostgresStore {
    pg_methods! {
        /// All confirmed checkpoints for `job_id`, newest first.
        pub fn remote_job_checkpoints(&self, job_id: &str) -> Result<Vec<RemoteCheckpointRow>, StoreError> {
            query_decoded("select spawn_remote_job_checkpoints($1)", &job_id)
        }
        /// Execute an idempotent human/owner checkpoint action (`fork`, `rollback`, or `handoff`).
        pub fn human_task_checkpoint_action(&self, task_id: i64, action: &Value) -> Result<Value, StoreError> {
            query_json("select spawn_human_task_checkpoint_action($1, $2)", &task_id, action)
        }
    }

    /// Latest human/owner handoff recorded for this exact source checkpoint.
    pub fn latest_approved_checkpoint_handoff(
        &self,
        task_id: Option<i64>,
        job_id: &str,
        snapshot_digest: &str,
    ) -> Result<Option<Value>, StoreError> {
        self.query_opt_json(
            "select record -> 'handoff' from (\
                 select id, kind #> '{detail,record}' as record from spawn_events \
                 where session_id = 'session_control' and source = 'control' and event_name = 'node.recorded'\
             ) events where record ->> 'type' = 'checkpoint.action' and record ->> 'action' = 'handoff' \
               and record ->> 'job_id' = $2 and record ->> 'snapshot_digest' = $3 \
               and ($1::bigint is null or record -> 'task_id' = to_jsonb($1::bigint)) and record ? 'handoff' \
             order by id desc limit 1",
            &[&task_id, &job_id, &snapshot_digest],
        )
    }

    /// Full confirmed checkpoint history and sync-risk assessment for `task_id`.
    pub fn task_checkpoint_view(
        &self,
        task_id: i64,
        now_ms: i64,
    ) -> Result<Option<TaskCheckpointView>, StoreError> {
        let Some(task_row) = self.query_opt(
            "select t.id, t.mission_id, t.state, t.updated_at_ms, t.base from mission_tasks t where t.id = $1",
            &[&task_id],
        )?
        else {
            return Ok(None);
        };
        let (mission_id, task_state, task_updated_at_ms, task_base): (
            i64,
            String,
            i64,
            Option<String>,
        ) = (
            task_row.get(1),
            task_row.get(2),
            task_row.get(3),
            task_row.get(4),
        );
        let active_job = self
            .query_opt(
                "select j.job_id, j.state, j.cell_id, j.node_id, n.name, \
                        coalesce(n.status = 'active' and not n.lost_recorded and not n.drained, false), \
                        j.lease_epoch, j.spec #>> '{inputs,engine}', j.spec #>> '{inputs,model}', j.base_commit \
                   from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id \
                  where j.task_id = $1 and j.kind = 'agent' \
                  order by j.enqueued_at_ms desc, j.job_id desc limit 1",
                &[&task_id],
            )?
            .map(|row| TaskActiveRemoteJob {
                job_id: row.get(0),
                state: row.get(1),
                cell_id: row.get(2),
                node_id: row.get(3),
                node_name: row.get(4),
                node_online: row.get(5),
                lease_epoch: row.get(6),
                engine: row.get(7),
                model: row.get(8),
                base_commit: row.get(9),
            });
        let checkpoints = self.query_map(
            "select c.job_id, c.lease_epoch, c.turn_seq, c.node_id, n.name, \
                    c.snapshot_digest, c.tree_digest, c.context_bundle_digest, c.transcript_tail_digest, \
                    c.reason, c.summary, c.delta_bytes, c.recorded_at_ms, \
                    j.spec #>> '{inputs,engine}', j.spec #>> '{inputs,model}', coalesce(s.state = 'live', false) \
               from spawn_remote_checkpoints c join spawn_remote_jobs j on j.job_id = c.job_id \
               left join spawn_node_state n on n.node_id = c.node_id \
               left join spawn_snapshots s on s.id = c.snapshot_digest \
              where j.task_id = $1 \
              order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc limit 64",
            &[&task_id],
            decode_checkpoint_entry,
        )?;
        let latest_checkpoint = checkpoints.first().and_then(|c| {
            u64::try_from(c.turn_seq)
                .ok()
                .map(|turn_seq| LatestConfirmedCheckpoint {
                    turn_seq,
                    snapshot_digest: c.snapshot_digest.clone(),
                    tree_digest: c.tree_digest.clone(),
                    recorded_at_ms: c.recorded_at_ms,
                    attachments: CheckpointAttachments::from_presence(
                        c.context_bundle_digest.is_some(),
                        c.transcript_tail_digest.is_some(),
                    ),
                })
        });
        let sync = assess_task_sync(&TaskSyncInput {
            now_ms,
            task_state: task_state.clone(),
            job_state: active_job.as_ref().map(|j| j.state.clone()),
            node_online: active_job.as_ref().is_some_and(|j| j.node_online),
            base_commit: active_job
                .as_ref()
                .and_then(|j| j.base_commit.clone())
                .or(task_base),
            last_activity_at_ms: Some(task_updated_at_ms),
            checkpoint_count: checkpoints.len() as u64,
            latest_checkpoint,
        });
        Ok(Some(TaskCheckpointView {
            task_id,
            mission_id,
            task_state,
            active_job,
            sync,
            checkpoints,
        }))
    }

    /// Batch sync-risk & confirmed-checkpoint projection for `/api/missions`.
    pub fn task_sync_board(
        &self,
        task_ids: &[i64],
        now_ms: i64,
    ) -> Result<BTreeMap<i64, TaskSyncAssessment>, StoreError> {
        if task_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows = self.query(
            "with latest_job as ( \
                 select distinct on (j.task_id) j.task_id, j.state as job_state, j.base_commit, \
                        coalesce(n.status = 'active' and not n.lost_recorded and not n.drained, false) as node_online \
                   from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id \
                  where j.task_id = any($1) and j.kind = 'agent' \
                  order by j.task_id, j.enqueued_at_ms desc, j.job_id desc \
             ), ckpt_counts as ( \
                 select j.task_id, count(*)::bigint as ckpt_count \
                   from spawn_remote_checkpoints c join spawn_remote_jobs j on j.job_id = c.job_id \
                  where j.task_id = any($1) group by j.task_id \
             ), latest_ckpt as ( \
                 select distinct on (j.task_id) j.task_id, c.turn_seq, c.snapshot_digest, c.tree_digest, \
                        c.context_bundle_digest is not null as has_context, \
                        c.transcript_tail_digest is not null as has_tail, c.recorded_at_ms \
                   from spawn_remote_checkpoints c join spawn_remote_jobs j on j.job_id = c.job_id \
                  where j.task_id = any($1) \
                  order by j.task_id, c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc \
             ) \
             select t.id, t.state, t.updated_at_ms, t.base, lj.job_state, lj.base_commit, \
                    coalesce(lj.node_online, false), coalesce(cc.ckpt_count, 0), \
                    lc.recorded_at_ms, lc.turn_seq, lc.snapshot_digest, lc.tree_digest, \
                    coalesce(lc.has_context, false), coalesce(lc.has_tail, false) \
               from mission_tasks t \
               left join latest_job lj on lj.task_id = t.id \
               left join ckpt_counts cc on cc.task_id = t.id \
               left join latest_ckpt lc on lc.task_id = t.id \
              where t.id = any($1)",
            &[&task_ids],
        )?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let latest_checkpoint = match (
                    row.get::<_, Option<i64>>(9)
                        .and_then(|n| u64::try_from(n).ok()),
                    row.get::<_, Option<String>>(10),
                    row.get::<_, Option<String>>(11),
                    row.get::<_, Option<i64>>(8),
                ) {
                    (
                        Some(turn_seq),
                        Some(snapshot_digest),
                        Some(tree_digest),
                        Some(recorded_at_ms),
                    ) => Some(LatestConfirmedCheckpoint {
                        turn_seq,
                        snapshot_digest,
                        tree_digest,
                        recorded_at_ms,
                        attachments: CheckpointAttachments::from_presence(row.get(12), row.get(13)),
                    }),
                    _ => None,
                };
                let task_base: Option<String> = row.get(3);
                let job_base: Option<String> = row.get(5);
                let assessment = assess_task_sync(&TaskSyncInput {
                    now_ms,
                    task_state: row.get(1),
                    job_state: row.get(4),
                    node_online: row.get(6),
                    base_commit: job_base.or(task_base),
                    last_activity_at_ms: Some(row.get(2)),
                    checkpoint_count: u64::try_from(row.get::<_, i64>(7)).unwrap_or(0),
                    latest_checkpoint,
                });
                (row.get::<_, i64>(0), assessment)
            })
            .collect())
    }

    /// Load authoritative source job and destination node facts for cross-model handoff validation.
    pub fn handoff_auth_facts(
        &self,
        task_id: i64,
        job_id: &str,
        target_node_id: Option<&str>,
        target_engine: &str,
    ) -> Result<Option<HandoffAuthFacts>, StoreError> {
        let Some(job_row) = self.query_opt(
            "select j.cell_id, coalesce(j.spec #>> '{inputs,workspace,repo}', 'default'), \
                    coalesce(j.spec #>> '{inputs,engine}', ''), coalesce(j.spec #>> '{inputs,model}', ''), \
                    j.requires, j.node_id, coalesce(j.required_labels, '{}'::text[]), \
                    coalesce(m.node_labels, '{}'::text[]) \
               from spawn_remote_jobs j join mission_tasks t on t.id = j.task_id \
               left join mission_missions m on m.id = t.mission_id \
              where j.job_id = $1 and j.task_id = $2",
            &[&job_id, &task_id],
        )?
        else {
            return Ok(None);
        };
        let requires: Value = job_row.get(4);
        let job_node_id: Option<String> = job_row.get(5);
        let mut required_labels = json_string_array(requires.get("labels"));
        required_labels.extend(job_row.get::<_, Vec<String>>(6));
        required_labels.extend(job_row.get::<_, Vec<String>>(7));
        required_labels.sort();
        required_labels.dedup();
        let effective_node = target_node_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(job_node_id.as_deref());
        let target_node = match effective_node {
            Some(node_id) => self
                .query_opt(
                    "select n.node_id, n.cell_id, \
                            (n.status = 'active' and not n.drained and not n.lost_recorded), n.spec \
                       from spawn_node_state n where n.node_id = $1",
                    &[&node_id],
                )?
                .map(|row| {
                    let spec: Option<Value> = row.get(3);
                    HandoffTargetNodeFacts {
                        node_id: row.get(0),
                        cell_id: row.get(1),
                        eligible: row.get(2),
                        labels: json_string_array(spec.as_ref().and_then(|s| s.get("labels"))),
                        authorized_models: json_string_array(
                            spec.as_ref()
                                .and_then(|s| s.get("engine_models"))
                                .and_then(|em| em.get(target_engine)),
                        ),
                        classification: parse_node_classification(spec.as_ref()),
                    }
                }),
            None => None,
        };
        Ok(Some(HandoffAuthFacts {
            job_cell_id: job_row.get(0),
            job_project: job_row.get(1),
            source_engine: job_row.get(2),
            source_model: job_row.get(3),
            required_labels,
            target_node,
        }))
    }
}
