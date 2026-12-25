//! Read-only JSON queries for the SWE dataset export (`spawn_reader`).
use crate::{PostgresStore, StoreError};
use serde_json::{Value, json};
use std::collections::BTreeSet;
const TASK_SQL: &str = r"select jsonb_build_object('task', to_jsonb(t), 'cost', c, 'remote_jobs', coalesce(j.jobs, '[]'::jsonb),
  'control', coalesce((select jsonb_agg(jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms, 'record', e.kind->'detail'->'record') order by e.id)
     from spawn_events e where e.event_name='control.recorded' and e.kind->'detail'->'record'->>'id'=t.id::text), '[]'::jsonb))
from mission_tasks t
left join (select task_id, sum(input_tokens) input_tokens, sum(output_tokens) output_tokens, sum(cache_write_tokens) cache_write_tokens, sum(cache_read_tokens) cache_read_tokens,
  count(*) message_count, count(usd) priced_count, sum(usd) usd_sum, sum(case when usd is null then input_tokens+output_tokens+cache_write_tokens+cache_read_tokens else 0 end) unpriced_tokens, array_agg(distinct model) models from spawn_cost_messages where task_id is not null group by task_id) c on c.task_id=t.id
left join (select task_id, jsonb_agg(jsonb_build_object('job_id',job_id,'kind',kind,'state',state,'attempts',attempts,'node_id',node_id,'exit_code',exit_code,'enqueued_at_ms',enqueued_at_ms,'finished_at_ms',finished_at_ms,'cost',cost) order by job_id) jobs from spawn_remote_jobs where task_id is not null group by task_id) j on j.task_id=t.id
where ($1::bigint is null or t.updated_at_ms >= $1) and ($2::bigint is null or t.updated_at_ms <= $2) and ($3::bool or t.state in ('landed','accepted','cancelled'))
order by t.id limit $4";
const STEP_SQL: &str = r"select jsonb_build_object('session_id', session_id, 'steps', jsonb_agg(jsonb_build_object('event_id', id, 'seq', session_seq, 'at_ms', recorded_at_ms, 'name', event_name, 'detail', kind->'detail') order by id))
from spawn_events where session_id = any($1::text[]) and event_name = any($2::text[]) group by session_id";
const STATE_SQL: &str = r"select jsonb_build_object('current_user', current_user, 'total', coalesce(sum(n),0), 'by_state', coalesce(jsonb_object_agg(state,n),'{}'::jsonb), 'remote_jobs_total', (select count(*) from spawn_remote_jobs))
from (select state, count(*) n from mission_tasks where ($1::bigint is null or updated_at_ms >= $1) and ($2::bigint is null or updated_at_ms <= $2) group by state) x";
impl PostgresStore {
    /// Task rows with cost, jobs and control records (read-only).
    pub fn swe_dataset_tasks(
        &self,
        since: Option<i64>,
        until: Option<i64>,
        open: bool,
        limit: Option<i64>,
    ) -> Result<Vec<Value>, StoreError> {
        Ok(self
            .query(TASK_SQL, &[&since, &until, &open, &limit])?
            .iter()
            .map(|r| r.get::<_, Value>(0))
            .collect())
    }
    /// Ordered projected step events grouped by session (read-only).
    pub fn swe_dataset_steps(
        &self,
        sessions: &[String],
        names: &[String],
    ) -> Result<Vec<Value>, StoreError> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .query(STEP_SQL, &[&sessions, &names])?
            .iter()
            .map(|r| r.get::<_, Value>(0))
            .collect())
    }
    /// Windowed task-state totals for honest exclusion counts (read-only).
    pub fn swe_dataset_state_counts(
        &self,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.query_one(STATE_SQL, &[&since, &until])
            .map(|r| r.get::<_, Value>(0))
    }
}
fn num(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}
/// Project a raw cost aggregate, keeping `usd_total` null when any row is unpriced.
pub fn cost_view(raw: &Value) -> Value {
    let (msgs, priced) = (num(raw, "message_count"), num(raw, "priced_count"));
    let total = if !raw.is_null() && msgs > 0 && priced == msgs {
        raw["usd_sum"].clone()
    } else {
        Value::Null
    };
    let models = if raw.is_null() {
        json!([])
    } else {
        raw["models"].clone()
    };
    json!({"message_count":msgs,"priced_messages":priced,"unpriced_messages":(msgs-priced).max(0),"unpriced_tokens":num(raw,"unpriced_tokens"),
        "input_tokens":num(raw,"input_tokens"),"output_tokens":num(raw,"output_tokens"),"cache_read_tokens":num(raw,"cache_read_tokens"),
        "cache_write_tokens":num(raw,"cache_write_tokens"),"usd_total":total,"models":models})
}
/// Aggregate token and cost totals for exported records without hiding unpriced rows.
pub fn cost_totals(records: &[Value]) -> (Value, Value) {
    let token = |k: &str| records.iter().map(|r| num(&r["cost"], k)).sum::<i64>();
    let costs: Vec<&Value> = records
        .iter()
        .map(|r| &r["cost"])
        .filter(|c| num(c, "message_count") > 0)
        .collect();
    let priced = costs.iter().map(|c| num(c, "priced_messages")).sum::<i64>();
    let unpriced = costs
        .iter()
        .map(|c| num(c, "message_count") - num(c, "priced_messages"))
        .sum::<i64>();
    let utokens = costs.iter().map(|c| num(c, "unpriced_tokens")).sum::<i64>();
    let sum = costs
        .iter()
        .filter_map(|c| c["usd_total"].as_f64())
        .sum::<f64>();
    let all = costs.iter().all(|c| c["usd_total"].as_f64().is_some());
    let models = costs
        .iter()
        .filter_map(|c| c["models"].as_array())
        .flat_map(|a| a.iter())
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let usd = if all && priced > 0 {
        json!(sum)
    } else {
        Value::Null
    };
    let tokens = json!({"input":token("input_tokens"),"output":token("output_tokens"),
        "cache_read":token("cache_read_tokens"),"cache_write":token("cache_write_tokens")});
    let cost = json!({"usd_total":usd,"usd_priced_messages":priced,"usd_unpriced_messages":unpriced,
        "usd_unpriced_tokens":utokens,"models":models.into_iter().collect::<Vec<_>>()});
    (tokens, cost)
}
/// Project explicit task reissue/continuation links into stable edge objects.
pub fn task_lineage(task: &Value) -> Value {
    let edges = ["reissue_of", "continues", "reassign_of"]
        .into_iter()
        .filter_map(|col| {
            task[col]
                .as_i64()
                .map(|id| json!({"edge": col, "task_id": id}))
        })
        .collect::<Vec<_>>();
    json!(edges)
}
