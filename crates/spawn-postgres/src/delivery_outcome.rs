//! Read-only delivery outcome report over `mission_tasks`, `mission_missions`, `spawn_events`,
//! `spawn_commands`, and `spawn_remote_jobs`.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Target window coverage rate (95%).
pub const DELIVERY_COVERAGE_TARGET: f64 = 0.95;

/// Known PostgreSQL-only observability boundaries surfaced in every report.
pub const SIGNAL_LIMITATIONS: &[&str] = &[
    "Human intervention rate is a lower bound from PG ledger signals (spawn_commands human/spawn, manual restart/reassign/cancel/steal, human mission.resumed); out-of-band raw PTY keystrokes over WebSocket or direct SSH edits are not logged as structured task interventions.",
    "CLI `spawn submit` defaults to principal `spawn`, so automated scripts omitting `--principal` appear under `steer_command`; pass a dedicated non-human `--principal` in benchmarks/harnesses to keep operator steers isolated.",
    "Mission-wide drops (`mission_missions.state = 'dropped'`) are classified under failure reason `mission_dropped` and excluded from per-task `manual_cancel` intervention unless cancelled from `landing`.",
];

const DELIVERY_TASKS_SQL: &str = concat!(
    "with cohort as materialized (select t.id, t.mission_id, t.kind, t.session_id, t.state, t.created_at_ms, t.updated_at_ms, t.objective, t.quality_rejections, t.reassign_of, t.candidate, m.text as mission_text, m.state as mission_state, m.accept as mission_accept, (m.gate is not null) as mission_gated from mission_tasks t left join mission_missions m on m.id = t.mission_id where t.created_at_ms >= $1 and t.created_at_ms < $2 and ($3::bigint is null or t.mission_id = $3)), ",
    "task_ids as materialized (select id, id::text as tid from cohort), ",
    "ctrl as materialized (select e.id as event_id, e.recorded_at_ms, t.id as task_id, e.kind->'detail'->'record' as r, e.kind->'detail'->'record'->>'type' as rec_type from task_ids t join spawn_events e on e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind->'detail'->'record'->>'id' = t.tid where e.kind->'detail'->'record'->>'type' in ('task.delivered','task.reported','task.landed','task.reviewed','task.gated','task.cancelled','task.aborted','task.over_budget','task.stolen') union all select e.id, e.recorded_at_ms, t.id, e.kind->'detail'->'record', 'task.restarted'::text from spawn_events e join task_ids t on coalesce(e.kind->'detail'->'record'->>'task', e.kind->'detail'->'record'->>'id') = t.tid where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind->'detail'->'record'->>'type' = 'task.restarted' and e.recorded_at_ms >= $1), ",
    "te as materialized (select c.id as task_id, max(e.recorded_at_ms) filter (where e.rec_type = 'task.landed') as landed_at_ms, max(e.recorded_at_ms) filter (where e.rec_type = 'task.reviewed' and (e.r->'accepted') = 'true'::jsonb) as review_accepted_at_ms, max(e.recorded_at_ms) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')) as cancelled_at_ms, bool_or(e.rec_type = 'task.over_budget') as has_over_budget, bool_or(e.rec_type = 'task.aborted') as has_aborted, count(*) filter (where e.rec_type = 'task.restarted' and (e.r->>'by') in ('human','owner'))::bigint as human_restarts, count(*) filter (where e.rec_type = 'task.stolen' and (e.r->>'by') in ('human','owner'))::bigint as human_steals, (array_agg(e.r->>'by' order by e.event_id desc) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')))[1] as cancel_by, (array_agg(e.r->>'reason' order by e.event_id desc) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')))[1] as cancel_reason, bool_or(e.rec_type = 'task.cancelled' and e.r ? 'reissued_as') as cancel_reissued_as, bool_or(e.rec_type = 'task.cancelled' and e.r ? 'reassigned_as') as cancel_reassigned_as, bool_or(e.rec_type = 'task.cancelled' and e.r ? 'reassigned_as' and (e.r->>'by') in ('human','owner')) as human_reassigned_out, bool_or(e.rec_type = 'task.cancelled' and (e.r->'from_landing') = 'true'::jsonb) as cancel_from_landing, (array_agg(e.r->>'verdict' order by e.event_id desc) filter (where e.rec_type = 'task.gated'))[1] as last_gate_verdict, (array_agg((e.r->>'accepted')::boolean order by e.event_id desc) filter (where e.rec_type = 'task.reviewed'))[1] as last_review_accepted, (array_agg((e.r->>'quality')::boolean order by e.event_id desc) filter (where e.rec_type = 'task.reviewed'))[1] as last_review_quality from cohort c left join ctrl e on e.task_id = c.id group by c.id), ",
    "fric_rows as materialized (select f.task_id, case when f.rec_type = 'task.gated' and (f.r->>'verdict') in ('conflict','incompatible') then 'lease_or_patch_cap' when f.rec_type = 'task.gated' and (f.r->>'verdict') in ('aborted','no_room','host_fault') then 'controller_host_fault' when f.rec_type = 'task.reviewed' and (f.r->'quality') = 'false'::jsonb and (f.r->>'refusal_kind') = 'classifier_trip' then 'prompt_safety_trip' when f.rec_type = 'task.reviewed' and (f.r->'quality') = 'false'::jsonb then 'handoff_schema_reject' end as bucket, case when f.rec_type = 'task.gated' then coalesce(case when jsonb_typeof(f.r->'gate_ms') = 'number' and (f.r->>'gate_ms')::numeric >= 0 then (f.r->>'gate_ms')::numeric::bigint end, (select (s.m[1])::bigint from regexp_matches(f.r->>'log', '^[ \\t]*\\| stage gate [^ \\t\\n]+ ([0-9]{1,15})ms total[ \\t\\r]*$', 'gn') with ordinality as s(m, i) order by s.i desc limit 1), (select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms)) from spawn_remote_jobs j where j.task_id = f.task_id and j.kind = 'gate' and j.finished_at_ms is not null and j.finished_at_ms <= f.recorded_at_ms and (prev.prev_gate_ms is null or j.finished_at_ms > prev.prev_gate_ms) order by j.finished_at_ms desc, j.job_id desc limit 1), 0) else coalesce((select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms)) from spawn_remote_jobs j where j.task_id = f.task_id and j.kind = 'agent' and j.finished_at_ms is not null and j.finished_at_ms <= f.recorded_at_ms and (prev.prev_review_ms is null or j.finished_at_ms > prev.prev_review_ms) and (prev.prev_deliver_ms is null or j.finished_at_ms > prev.prev_deliver_ms or (j.job_id = prev.prev_deliver_job and (prev.prev_review_ms is null or prev.prev_deliver_ms > prev.prev_review_ms))) order by j.finished_at_ms desc, j.job_id desc limit 1), case when prev.prev_review_any_ms is not null then least(f.recorded_at_ms - prev.prev_review_any_ms, 86400000) end, case when c.created_at_ms is not null and f.recorded_at_ms > c.created_at_ms then least(f.recorded_at_ms - c.created_at_ms, 86400000) end, 0) end as wasted_ms from ctrl f join cohort c on c.id = f.task_id left join lateral (select max(p.recorded_at_ms) filter (where p.rec_type in ('task.gated','task.reported')) as prev_gate_ms, max(p.recorded_at_ms) filter (where p.rec_type = 'task.reviewed') as prev_review_ms, max(p.recorded_at_ms) filter (where p.rec_type = 'task.delivered') as prev_deliver_ms, (array_agg(p.r->>'remote_job' order by p.event_id desc) filter (where p.rec_type = 'task.delivered'))[1] as prev_deliver_job, max(p.recorded_at_ms) filter (where p.rec_type in ('task.delivered','task.reported','task.reviewed')) as prev_review_any_ms from ctrl p where p.task_id = f.task_id and p.event_id < f.event_id and p.recorded_at_ms <= f.recorded_at_ms) prev on true where (f.rec_type = 'task.gated' and (f.r->>'verdict') in ('conflict','incompatible','aborted','no_room','host_fault')) or (f.rec_type = 'task.reviewed' and (f.r->'quality') = 'false'::jsonb)), ",
    "frictions as materialized (select task_id, coalesce(sum(bms), 0)::bigint as total_ms, coalesce(jsonb_object_agg(bucket, bms), '{}'::jsonb) as by_bucket from (select task_id, bucket, sum(wasted_ms)::bigint as bms from fric_rows where bucket is not null group by task_id, bucket) x group by task_id), ",
    "resumes as materialized (select (e.kind->'detail'->'record'->>'id')::bigint as mission_id, e.recorded_at_ms from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind->'detail'->'record'->>'type' = 'mission.resumed' and e.recorded_at_ms >= $1 and (e.kind->'detail'->'record'->>'id') ~ '^[0-9]+$' and coalesce(e.kind->'detail'->'record'->>'by', 'human') in ('human','owner')), ",
    "e as (select c.*, te.landed_at_ms, te.review_accepted_at_ms, te.cancel_by, te.cancel_reason, te.last_gate_verdict, te.last_review_accepted, te.last_review_quality, coalesce(te.has_over_budget, false) as has_over_budget, coalesce(te.has_aborted, false) as has_aborted, coalesce(te.human_reassigned_out, false) as human_reassigned_out, coalesce(te.cancel_from_landing, false) as cancel_from_landing, coalesce(te.human_restarts, 0) as human_restarts, coalesce(te.human_steals, 0) as human_steals, coalesce(te.cancel_reissued_as, false) or exists (select 1 from mission_tasks s where s.reissue_of = c.id) as reissued_out, coalesce(te.cancel_reassigned_as, false) or exists (select 1 from mission_tasks s where s.reassign_of = c.id) as reassigned_out, (c.reassign_of is not null and exists (select 1 from spawn_events pe where pe.session_id = 'session_control' and pe.event_name = 'control.recorded' and pe.kind->'detail'->'record'->>'id' = c.reassign_of::text and pe.kind->'detail'->'record'->>'type' = 'task.cancelled' and pe.kind->'detail'->'record' ? 'reassigned_as' and (pe.kind->'detail'->'record'->>'by') in ('human','owner'))) as human_reassigned_in, case when c.state = 'landed' then coalesce(te.landed_at_ms, c.updated_at_ms) when c.state = 'accepted' and c.mission_gated is false then coalesce(te.review_accepted_at_ms, c.updated_at_ms) when c.state = 'cancelled' then coalesce(te.cancelled_at_ms, c.updated_at_ms) else null end as closed_at_ms, coalesce(fr.total_ms, 0)::bigint as wasted_ms, coalesce(fr.by_bucket, '{}'::jsonb) as by_bucket from cohort c join te on te.task_id = c.id left join frictions fr on fr.task_id = c.id) ",
    "select jsonb_build_object('task_id', e.id, 'mission_id', e.mission_id, 'mission_title', left(btrim(regexp_replace(coalesce(nullif(split_part(regexp_replace(ltrim(coalesce(e.mission_text, '')), '^(\\[workspace:(code|media|factory|general)\\]\\s*)+', ''), E'\\n', 1), ''), ''), '^#+\\s*', '')), 120), 'workspace_kind', coalesce(substring(ltrim(coalesce(e.mission_text, '')) from '^\\[workspace:(code|media|factory|general)\\](?:\\s|$)'), 'code'), 'accept_mode', coalesce(e.mission_accept, 'unknown'), 'mission_state', coalesce(e.mission_state, 'unknown'), 'task_type', case when e.mission_gated is null then 'unknown' when e.mission_gated and e.objective is not null then 'gated_objective' when e.mission_gated then 'gated_adhoc' when e.objective is not null then 'review_objective' else 'review_adhoc' end, 'raw_state', e.state, 'worker_kind', e.kind, 'created_at_ms', e.created_at_ms, 'candidate', e.candidate, 'accepted_at_ms', case when e.state = 'landed' then e.landed_at_ms when e.state = 'accepted' and e.mission_gated is false then e.review_accepted_at_ms else null end, ",
    "'outcome', case when e.mission_state is null or e.mission_gated is null then jsonb_build_object('outcome','unknown','gap','missing_mission') when e.state = 'landed' then case when e.landed_at_ms >= e.created_at_ms then jsonb_build_object('outcome','accepted','delivery_ms', e.landed_at_ms - e.created_at_ms) else jsonb_build_object('outcome','unknown','gap','missing_accepted_timestamp') end when e.state = 'accepted' and e.mission_gated then jsonb_build_object('outcome','in_flight') when e.state = 'accepted' then case when e.review_accepted_at_ms >= e.created_at_ms then jsonb_build_object('outcome','accepted','delivery_ms', e.review_accepted_at_ms - e.created_at_ms) else jsonb_build_object('outcome','unknown','gap','missing_accepted_timestamp') end when e.state in ('assigned','delivered','reported','revise','landing') then jsonb_build_object('outcome','in_flight') when e.state = 'cancelled' then jsonb_build_object('outcome','failed','reason', case when e.has_over_budget then 'over_budget' when e.has_aborted then 'gate_aborted' when e.reissued_out then 'delivery_reissued' when e.reassigned_out then 'reassigned' when e.cancel_by = 'spawn-migrate' then 'migration_cleanup' when coalesce(lower(e.cancel_reason), '') like '%solved on the base%' then 'already_solved_on_base' when e.last_gate_verdict = 'rejected' or (e.last_review_accepted is false and e.last_review_quality is distinct from false) or e.quality_rejections > 0 then 'quality_rejected' when (e.last_gate_verdict in ('conflict','incompatible','aborted','no_room','host_fault','stale') and e.mission_state is distinct from 'dropped') or (e.last_review_accepted is false and e.last_review_quality is false) then 'infra_friction' when e.mission_state = 'dropped' then 'mission_dropped' when e.cancel_by in ('human','owner') then 'manual_cancel' when e.cancel_by = 'spawn_supervisor' then 'supervisor_cancel' when e.cancel_by in ('spawn-integrate','spawn-dispatch') then 'system_cancel' else 'unknown' end) else jsonb_build_object('outcome','unknown','gap','unknown_task_state') end, ",
    "'interventions', jsonb_strip_nulls(jsonb_build_object('steer_command', nullif((select count(*)::bigint from spawn_commands cmd where cmd.session_id = e.session_id and cmd.principal in ('human','spawn') and cmd.created_at_ms >= e.created_at_ms and (e.closed_at_ms is null or cmd.created_at_ms <= e.closed_at_ms) and (select t2.id from mission_tasks t2 where t2.session_id = cmd.session_id and t2.created_at_ms <= cmd.created_at_ms and (t2.state in ('assigned','delivered','reported','revise','landing') or t2.updated_at_ms >= cmd.created_at_ms) order by (t2.delivered_at_ms is not null and t2.delivered_at_ms <= cmd.created_at_ms) desc, coalesce(t2.delivered_at_ms, t2.created_at_ms) desc, t2.id desc limit 1) = e.id), 0), 'manual_restart', nullif(e.human_restarts, 0), 'manual_steal', nullif(e.human_steals, 0), 'mission_resume', nullif((select count(*)::bigint from resumes mr where mr.mission_id = e.mission_id and mr.recorded_at_ms >= e.created_at_ms and (e.closed_at_ms is null or mr.recorded_at_ms <= e.closed_at_ms)), 0), 'manual_reassign', nullif((case when e.human_reassigned_out then 1 else 0 end) + (case when e.human_reassigned_in then 1 else 0 end), 0), 'manual_cancel', case when e.state = 'cancelled' and e.cancel_by in ('human','owner') and not e.human_reassigned_out and (e.mission_state is distinct from 'dropped' or e.cancel_from_landing) then 1 end)), 'system_wasted_ms', e.wasted_ms, 'friction_wasted_ms', e.by_bucket) from e order by e.created_at_ms asc, e.id asc"
);

fn rate(num: u64, den: u64) -> Option<f64> {
    #[allow(clippy::cast_precision_loss)]
    (den > 0).then(|| ((num as f64 / den as f64) * 10_000.0).round() / 10_000.0)
}

fn tally(dst: &mut BTreeMap<String, u64>, src: &Value) -> u64 {
    let mut sum = 0u64;
    for (k, v) in src.as_object().into_iter().flatten() {
        let n = v.as_u64().unwrap_or(0);
        *dst.entry(k.clone()).or_insert(0) += n;
        sum = sum.saturating_add(n);
    }
    sum
}

fn inc(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.into()).or_insert(0) += 1;
}

fn summarize_scope(facts: &[&Value]) -> (Value, BTreeMap<String, u64>) {
    let (mut acc, mut fail, mut inf, mut unk, mut cls) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut iv_t, mut auto_a, mut iv_e, mut wasted) = (0u64, 0u64, 0u64, 0u64);
    let (mut durs, mut sigs, mut fails) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
    let (mut bms, mut gaps) = (BTreeMap::new(), BTreeMap::new());
    for f in facts {
        wasted = wasted.saturating_add(f["system_wasted_ms"].as_u64().unwrap_or(0));
        tally(&mut bms, &f["friction_wasted_ms"]);
        let iv: u64 = f["interventions"]
            .as_object()
            .map_or(0, |o| o.values().filter_map(Value::as_u64).sum());
        let out = &f["outcome"];
        let closed = match out["outcome"].as_str() {
            Some("accepted") => {
                (acc, cls, auto_a) = (acc + 1, cls + 1, auto_a + u64::from(iv == 0));
                durs.extend(out["delivery_ms"].as_u64());
                true
            }
            Some("failed") => {
                fail += 1;
                let r = out["reason"].as_str().unwrap_or("unknown");
                inc(&mut fails, r);
                if r == "unknown" {
                    unk += 1;
                    inc(&mut gaps, "unknown_failure_reason");
                } else {
                    cls += 1;
                }
                true
            }
            Some("in_flight") => {
                inf += 1;
                inc(&mut gaps, "in_flight");
                false
            }
            _ => {
                unk += 1;
                inc(&mut gaps, out["gap"].as_str().unwrap_or("unknown"));
                false
            }
        };
        if closed && iv > 0 {
            iv_t += 1;
            iv_e = iv_e.saturating_add(tally(&mut sigs, &f["interventions"]));
        }
    }
    durs.sort_unstable();
    let pct =
        |p: usize| (!durs.is_empty()).then(|| durs[(p * durs.len()).div_ceil(100).max(1) - 1]);
    let (win, closed) = (u64::try_from(facts.len()).unwrap_or(u64::MAX), acc + fail);
    let bsecs: BTreeMap<_, _> = bms.into_iter().map(|(k, ms)| (k, ms / 1000)).collect();
    let s = json!({
        "window_tasks": win, "classified_tasks": cls, "closed_tasks": closed,
        "accepted_tasks": acc, "failed_tasks": fail, "in_flight_tasks": inf, "unknown_tasks": unk,
        "success_rate": rate(acc, closed), "delivery_samples": durs.len(),
        "delivery_p50_ms": pct(50), "delivery_p95_ms": pct(95), "intervened_tasks": iv_t,
        "autonomous_accepted_tasks": auto_a, "human_intervention_events": iv_e,
        "human_intervention_rate": rate(iv_t, closed), "interventions_by_signal": sigs,
        "failure_reasons": fails, "system_wasted_ms": wasted, "system_wasted_secs": wasted / 1000,
        "system_wasted_by_bucket_secs": bsecs,
    });
    (s, gaps)
}

fn with_fields(extra: &[(&str, Value)], scope: Value) -> Value {
    let mut obj: Map<String, Value> = extra
        .iter()
        .map(|(k, v)| ((*k).into(), v.clone()))
        .collect();
    if let Value::Object(m) = scope {
        obj.extend(m);
    }
    Value::Object(obj)
}

/// Fold per-task delivery facts into the structured delivery outcome report JSON.
#[must_use]
pub fn summarize_delivery_outcomes(
    since_ms: i64,
    until_ms: i64,
    mission_id: Option<i64>,
    facts: &[Value],
) -> Value {
    let all_refs: Vec<&Value> = facts.iter().collect();
    let (overall, gaps) = summarize_scope(&all_refs);
    let (mut by_t, mut by_m) = (BTreeMap::new(), BTreeMap::new());
    for f in facts {
        by_t.entry(f["task_type"].as_str().unwrap_or("unknown"))
            .or_insert_with(Vec::new)
            .push(f);
        by_m.entry(f["mission_id"].as_i64().unwrap_or(0))
            .or_insert_with(Vec::new)
            .push(f);
    }
    let by_task_type: Vec<_> = by_t
        .into_iter()
        .map(|(k, g)| with_fields(&[("task_type", json!(k))], summarize_scope(&g).0))
        .collect();
    let mut ms: Vec<_> = by_m
        .into_iter()
        .map(|(mid, g)| {
            let (f0, s) = (g[0], summarize_scope(&g).0);
            let n = s["window_tasks"].as_u64().unwrap_or(0);
            let meta = [
                ("mission_id", json!(mid)),
                ("title", f0["mission_title"].clone()),
                ("workspace_kind", f0["workspace_kind"].clone()),
                ("accept_mode", f0["accept_mode"].clone()),
                ("mission_state", f0["mission_state"].clone()),
            ];
            (n, mid, with_fields(&meta, s))
        })
        .collect();
    ms.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let win = overall["window_tasks"].as_u64().unwrap_or(0);
    let cls = overall["classified_tasks"].as_u64().unwrap_or(0);
    let cov = rate(cls, win);
    let by_mission: Vec<_> = ms.into_iter().map(|(_, _, r)| r).collect();
    json!({
        "since_ms": since_ms, "until_ms": until_ms, "mission_id": mission_id,
        "coverage": {
            "window_tasks": win, "classified_tasks": cls,
            "in_flight_tasks": overall["in_flight_tasks"],
            "unknown_tasks": overall["unknown_tasks"],
            "coverage_rate": cov, "target_coverage_rate": DELIVERY_COVERAGE_TARGET,
            "meets_target": cov.map(|r| r >= DELIVERY_COVERAGE_TARGET), "gaps": gaps,
        },
        "overall": overall, "by_task_type": by_task_type, "by_mission": by_mission,
        "signal_limitations": SIGNAL_LIMITATIONS,
    })
}

impl PostgresStore {
    /// Read per-task delivery outcome facts in `[since_ms, until_ms)` inside a read-only tx.
    pub fn delivery_outcome_tasks(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Vec<Value>, StoreError> {
        self.in_ro_tx(|tx| {
            let rows = tx.query(DELIVERY_TASKS_SQL, &[&since_ms, &until_ms, &mission_id]);
            Ok(rows
                .map_err(|e| crate::backend(&e))?
                .iter()
                .map(|r| r.get(0))
                .collect())
        })
    }

    /// Compute the delivery outcome report over `[since_ms, until_ms)` inside a read-only tx.
    pub fn delivery_outcome_report(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        let tasks = self.delivery_outcome_tasks(since_ms, until_ms, mission_id)?;
        Ok(summarize_delivery_outcomes(
            since_ms, until_ms, mission_id, &tasks,
        ))
    }
}
