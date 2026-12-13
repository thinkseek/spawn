//! Verifiable workspace checkpoint reads (`spawn_reader` & owner) and human
//! fork/rollback/handoff action bindings (`#736`).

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
    /// Current job ledger state (`queued`, `leased`, `result_pending`, `completed`, ...).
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
    /// Engine name (`claude`, `codex`, `gemini`, ...), if recorded in `spec.inputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model identifier, if recorded in `spec.inputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Base 40-hex commit OID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

/// One confirmed checkpoint in a task's lineage, annotated with its job's
/// engine/model/node context for UI display and fork/rollback selection.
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
    /// Confirmed `spawn-snapshot-v1` / `spawn-commit-v2` digest (`sha256:...`).
    pub snapshot_digest: String,
    /// Confirmed `spawn-tree-v1` digest (`sha256:...`).
    pub tree_digest: String,
    /// Optional context bundle digest (`sha256:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Optional transcript tail digest (`sha256:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_tail_digest: Option<String>,
    /// Checkpoint trigger reason (`periodic`, `pre_drain`, `preempt`, `turn_end`, `final`, `manual`).
    pub reason: String,
    /// Optional short progress summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional uploaded delta byte count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_bytes: Option<i64>,
    /// Confirmation timestamp in Unix milliseconds.
    pub recorded_at_ms: i64,
    /// Engine that produced the checkpoint, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model that produced the checkpoint, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the underlying `spawn_snapshots` row is still `live`.
    pub snapshot_live: bool,
}

/// Complete task checkpoint & sync-risk projection returned by
/// `GET /api/tasks/<n>/checkpoints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpointView {
    /// Task identifier (`mission_tasks.id`).
    pub task_id: i64,
    /// Owning mission identifier (`mission_tasks.mission_id`).
    pub mission_id: i64,
    /// Current task state.
    pub task_state: String,
    /// Latest remote job attached to the task, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job: Option<TaskActiveRemoteJob>,
    /// Honest sync freshness, unsynced risk, and recoverable scope.
    pub sync: TaskSyncAssessment,
    /// Confirmed checkpoints across this task's remote jobs (newest first).
    pub checkpoints: Vec<TaskCheckpointEntry>,
}

/// Authoritative destination node facts loaded from PostgreSQL for
/// server-side cross-model handoff authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffTargetNodeFacts {
    /// Destination node identifier.
    pub node_id: String,
    /// Destination node fleet cell identifier.
    pub cell_id: String,
    /// True only when the destination node is active, not drained, and not lost.
    pub eligible: bool,
    /// Labels advertised by `spawn_node_state.spec.labels`.
    pub labels: Vec<String>,
    /// Models advertised by `spawn_node_state.spec.engine_models[target_engine]`.
    pub authorized_models: Vec<String>,
    /// Classification tier advertised by `spawn_node_state.spec.data_classification`
    /// (defaults to `Internal`).
    pub classification: DataClassification,
}

/// Authoritative source job and destination node facts loaded from PostgreSQL
/// to validate `POST /api/tasks/<n>/checkpoints/action` (`action = "handoff"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffAuthFacts {
    /// Source job cell identifier.
    pub job_cell_id: String,
    /// Source job project identifier (`spec.inputs.workspace.repo`).
    pub job_project: String,
    /// Source job engine (`spec.inputs.engine`).
    pub source_engine: String,
    /// Source job model (`spec.inputs.model`).
    pub source_model: String,
    /// Mandatory labels required by the job (`requires.labels`) and its mission (`node_labels`).
    pub required_labels: Vec<String>,
    /// Resolved destination node facts, if the target node exists in `spawn_node_state`.
    pub target_node: Option<HandoffTargetNodeFacts>,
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

/// Lightweight per-task sync summary embedded on `/api/missions` tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSyncBoardEntry {
    /// Task identifier.
    pub task_id: i64,
    /// Computed sync freshness, unsynced risk, and recoverable scope.
    pub sync: TaskSyncAssessment,
}

impl PostgresStore {
    /// All confirmed checkpoints for `job_id`, newest first (owner only).
    pub fn remote_job_checkpoints(
        &self,
        job_id: &str,
    ) -> Result<Vec<RemoteCheckpointRow>, StoreError> {
        let value: Value = self
            .query_one("select spawn_remote_job_checkpoints($1)", &[&job_id])?
            .get(0);
        serde_json::from_value(value).map_err(|e| StoreError::Corrupt(e.to_string()))
    }

    /// Read full confirmed checkpoint history and sync-risk assessment for
    /// `task_id` (`spawn_reader` or owner).
    pub fn task_checkpoint_view(
        &self,
        task_id: i64,
        now_ms: i64,
    ) -> Result<Option<TaskCheckpointView>, StoreError> {
        let task_row = self.query_opt(
            "select t.id, t.mission_id, t.state, t.updated_at_ms, t.base \
               from mission_tasks t \
              where t.id = $1",
            &[&task_id],
        )?;
        let Some(task_row) = task_row else {
            return Ok(None);
        };
        let mission_id: i64 = task_row.get(1);
        let task_state: String = task_row.get(2);
        let task_updated_at_ms: i64 = task_row.get(3);
        let task_base: Option<String> = task_row.get(4);

        let job_row = self.query_opt(
            "select j.job_id, j.state, j.cell_id, j.node_id, n.name, \
                    coalesce(n.status = 'active' and not n.lost_recorded and not n.drained, false) as node_online, \
                    j.lease_epoch, j.spec #>> '{inputs,engine}' as engine, \
                    j.spec #>> '{inputs,model}' as model, j.base_commit \
               from spawn_remote_jobs j \
               left join spawn_node_state n on n.node_id = j.node_id \
              where j.task_id = $1 and j.kind = 'agent' \
              order by j.enqueued_at_ms desc, j.job_id desc \
              limit 1",
            &[&task_id],
        )?;
        let active_job = job_row.map(|row| TaskActiveRemoteJob {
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

        let checkpoints = self.query_task_checkpoints(task_id)?;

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

    fn query_task_checkpoints(&self, task_id: i64) -> Result<Vec<TaskCheckpointEntry>, StoreError> {
        let rows = self.query(
            "select c.job_id, c.lease_epoch, c.turn_seq, c.node_id, n.name, \
                    c.snapshot_digest, c.tree_digest, c.context_bundle_digest, \
                    c.transcript_tail_digest, c.reason, c.summary, c.delta_bytes, \
                    c.recorded_at_ms, j.spec #>> '{inputs,engine}', \
                    j.spec #>> '{inputs,model}', \
                    coalesce(s.state = 'live', false) \
               from spawn_remote_checkpoints c \
               join spawn_remote_jobs j on j.job_id = c.job_id \
               left join spawn_node_state n on n.node_id = c.node_id \
               left join spawn_snapshots s on s.id = c.snapshot_digest \
              where j.task_id = $1 \
              order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc \
              limit 64",
            &[&task_id],
        )?;
        Ok(rows
            .into_iter()
            .map(|row| TaskCheckpointEntry {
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
            })
            .collect())
    }

    /// Batch sync-risk & confirmed-checkpoint projection for `/api/missions`
    /// (`spawn_reader` or owner).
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
                 select distinct on (j.task_id) \
                        j.task_id, j.state as job_state, j.base_commit, \
                        coalesce(n.status = 'active' and not n.lost_recorded and not n.drained, false) as node_online \
                   from spawn_remote_jobs j \
                   left join spawn_node_state n on n.node_id = j.node_id \
                  where j.task_id = any($1) and j.kind = 'agent' \
                  order by j.task_id, j.enqueued_at_ms desc, j.job_id desc \
             ), \
             ckpt_counts as ( \
                 select j.task_id, count(*)::bigint as ckpt_count \
                   from spawn_remote_checkpoints c \
                   join spawn_remote_jobs j on j.job_id = c.job_id \
                  where j.task_id = any($1) \
                  group by j.task_id \
             ), \
             latest_ckpt as ( \
                 select distinct on (j.task_id) \
                        j.task_id, c.turn_seq, c.snapshot_digest, c.tree_digest, \
                        c.context_bundle_digest is not null as has_context, \
                        c.transcript_tail_digest is not null as has_tail, \
                        c.recorded_at_ms \
                   from spawn_remote_checkpoints c \
                   join spawn_remote_jobs j on j.job_id = c.job_id \
                  where j.task_id = any($1) \
                  order by j.task_id, c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc \
             ) \
             select t.id, t.state, t.updated_at_ms, t.base, \
                    lj.job_state, lj.base_commit, coalesce(lj.node_online, false), \
                    coalesce(cc.ckpt_count, 0), \
                    lc.recorded_at_ms, lc.turn_seq, lc.snapshot_digest, lc.tree_digest, \
                    coalesce(lc.has_context, false), coalesce(lc.has_tail, false) \
               from mission_tasks t \
               left join latest_job lj on lj.task_id = t.id \
               left join ckpt_counts cc on cc.task_id = t.id \
               left join latest_ckpt lc on lc.task_id = t.id \
              where t.id = any($1)",
            &[&task_ids],
        )?;

        let mut out = BTreeMap::new();
        for row in rows {
            let task_id: i64 = row.get(0);
            let task_state: String = row.get(1);
            let updated_at_ms: i64 = row.get(2);
            let task_base: Option<String> = row.get(3);
            let job_state: Option<String> = row.get(4);
            let job_base: Option<String> = row.get(5);
            let node_online: bool = row.get(6);
            let ckpt_count: i64 = row.get(7);
            let last_sync_at_ms: Option<i64> = row.get(8);
            let latest_turn_seq: Option<i64> = row.get(9);
            let latest_snapshot_digest: Option<String> = row.get(10);
            let latest_tree_digest: Option<String> = row.get(11);
            let has_context_bundle: bool = row.get(12);
            let has_transcript_tail: bool = row.get(13);

            let latest_checkpoint = match (
                latest_turn_seq.and_then(|n| u64::try_from(n).ok()),
                latest_snapshot_digest,
                latest_tree_digest,
                last_sync_at_ms,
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
                    attachments: CheckpointAttachments::from_presence(
                        has_context_bundle,
                        has_transcript_tail,
                    ),
                }),
                _ => None,
            };
            let assessment = assess_task_sync(&TaskSyncInput {
                now_ms,
                task_state,
                job_state,
                node_online,
                base_commit: job_base.or(task_base),
                last_activity_at_ms: Some(updated_at_ms),
                checkpoint_count: u64::try_from(ckpt_count).unwrap_or(0),
                latest_checkpoint,
            });
            out.insert(task_id, assessment);
        }
        Ok(out)
    }

    /// Load authoritative source job and destination node facts for server-side
    /// cross-model handoff validation (`spawn_reader` or owner).
    pub fn handoff_auth_facts(
        &self,
        task_id: i64,
        job_id: &str,
        target_node_id: Option<&str>,
        target_engine: &str,
    ) -> Result<Option<HandoffAuthFacts>, StoreError> {
        let job_row = self.query_opt(
            "select j.cell_id, \
                    coalesce(j.spec #>> '{inputs,workspace,repo}', 'default'), \
                    coalesce(j.spec #>> '{inputs,engine}', ''), \
                    coalesce(j.spec #>> '{inputs,model}', ''), \
                    j.requires, j.node_id, \
                    coalesce(j.required_labels, '{}'::text[]), \
                    coalesce(m.node_labels, '{}'::text[]) \
               from spawn_remote_jobs j \
               join mission_tasks t on t.id = j.task_id \
               left join mission_missions m on m.id = t.mission_id \
              where j.job_id = $1 and j.task_id = $2",
            &[&job_id, &task_id],
        )?;
        let Some(job_row) = job_row else {
            return Ok(None);
        };
        let job_cell_id: String = job_row.get(0);
        let job_project: String = job_row.get(1);
        let source_engine: String = job_row.get(2);
        let source_model: String = job_row.get(3);
        let requires: Value = job_row.get(4);
        let job_node_id: Option<String> = job_row.get(5);
        let job_labels: Vec<String> = job_row.get(6);
        let mission_labels: Vec<String> = job_row.get(7);

        let mut required_labels = json_string_array(requires.get("labels"));
        required_labels.extend(job_labels);
        required_labels.extend(mission_labels);
        required_labels.sort();
        required_labels.dedup();

        let effective_node = target_node_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(job_node_id.as_deref());
        let target_node = if let Some(node_id) = effective_node {
            self.query_opt(
                "select n.node_id, n.cell_id, \
                        (n.status = 'active' and not n.drained and not n.lost_recorded), \
                        n.spec \
                   from spawn_node_state n \
                  where n.node_id = $1",
                &[&node_id],
            )?
            .map(|row| {
                let spec: Option<Value> = row.get(3);
                let labels = json_string_array(spec.as_ref().and_then(|s| s.get("labels")));
                let authorized_models = json_string_array(
                    spec.as_ref()
                        .and_then(|s| s.get("engine_models"))
                        .and_then(|em| em.get(target_engine)),
                );
                let classification = parse_node_classification(spec.as_ref());
                HandoffTargetNodeFacts {
                    node_id: row.get(0),
                    cell_id: row.get(1),
                    eligible: row.get(2),
                    labels,
                    authorized_models,
                    classification,
                }
            })
        } else {
            None
        };

        Ok(Some(HandoffAuthFacts {
            job_cell_id,
            job_project,
            source_engine,
            source_model,
            required_labels,
            target_node,
        }))
    }

    /// Execute an idempotent human/owner checkpoint action (`fork`, `rollback`,
    /// or `handoff`) via `spawn_human_task_checkpoint_action`.
    pub fn human_task_checkpoint_action(
        &self,
        task_id: i64,
        action: &Value,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "select spawn_human_task_checkpoint_action($1, $2)",
            &[&task_id, action],
        )
    }
}
