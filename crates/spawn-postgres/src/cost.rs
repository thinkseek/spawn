//! Fleet model-call cost accounting, coverage, budgets, and bill reconciliation.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use spawn_core::cost_reconcile::{AllocationBasis, BillLine, VerifiedAttestation};
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! total_tokens_sql {
    () => {
        "c.input_tokens::numeric + c.output_tokens::numeric + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric"
    };
}

macro_rules! canonical_model_sql {
    ($col:expr) => {
        concat!(
            "case \
               when lower(btrim(",
            $col,
            ")) ~ '^((passthrough/)?accounts/fireworks/(models|routers)|passthrough)/(deepseek|glm-|coze-|qwen|kimi|doubao-)' \
                 then regexp_replace(lower(btrim(",
            $col,
            ")), '^((passthrough/)?accounts/fireworks/(models|routers)|passthrough)/', '') \
               when lower(btrim(",
            $col,
            ")) ~ '^(anthropic|openai|google|deepseek|openrouter|vertex_ai|gemini|cursor|xai)/.+' \
                 then regexp_replace(lower(btrim(",
            $col,
            ")), '^(anthropic|openai|google|deepseek|openrouter|vertex_ai|gemini|cursor|xai)/', '') \
               else lower(btrim(",
            $col,
            ")) \
             end"
        )
    };
}

macro_rules! effective_node_usage_cte {
    ($gate:expr) => {
        concat!(
            "raw_buckets as materialized ( \
               select node, source, ",
            canonical_model_sql!("model"),
            " as model, bucket_ms, messages, input_tokens, output_tokens, \
                      cache_write_tokens, cache_read_tokens, usd, \
                      (input_tokens::numeric + output_tokens::numeric + cache_write_tokens::numeric + cache_read_tokens::numeric) as total \
                 from spawn_node_usage_buckets \
                where ",
            $gate,
            " and bucket_ms >= ($1::bigint - ($1::bigint % 3600000)) \
                  and bucket_ms < $2::bigint \
             ), \
             fleet_cov as materialized ( \
               select bucket_ms, model, sum(tok) as fleet_total \
                 from ( \
                   select bucket_ms, model, total as tok \
                     from raw_buckets \
                    where source in ('claude', 'codex', 'agy', 't3') \
                      and exists (select 1 from raw_buckets where source = 'astergate') \
                   union all \
                   select (c.at_ms - (c.at_ms % 3600000)) as bucket_ms, ",
            canonical_model_sql!("c.model"),
            " as model, (",
            total_tokens_sql!(),
            ") as tok \
                     from spawn_cost_messages c \
                    where ",
            $gate,
            " and exists (select 1 from raw_buckets where source = 'astergate') \
                      and c.at_ms >= ($1::bigint - ($1::bigint % 3600000)) \
                      and c.at_ms < $2::bigint \
                 ) fc \
                group by bucket_ms, model \
             ), \
             proxy_agg as materialized ( \
               select bucket_ms, model, sum(total) as proxy_total \
                 from raw_buckets \
                where source = 'astergate' \
                group by bucket_ms, model \
             ), \
             scaled_raw as materialized ( \
               select r.node, r.source, r.model, r.bucket_ms, r.usd as raw_usd, r.total as raw_total, \
                      case when r.source = 'astergate' then \
                        case when coalesce(pa.proxy_total, 0) > 0 \
                             then greatest(0::numeric, pa.proxy_total - coalesce(fc.fleet_total, 0)) / pa.proxy_total \
                             else 0::numeric end \
                      else 1::numeric end as ratio, \
                      r.messages as raw_messages, r.input_tokens as raw_in, \
                      r.output_tokens as raw_out, r.cache_write_tokens as raw_cw, \
                      r.cache_read_tokens as raw_cr \
                 from raw_buckets r \
                 left join proxy_agg pa on r.source = 'astergate' and pa.bucket_ms = r.bucket_ms and pa.model = r.model \
                 left join fleet_cov fc on r.source = 'astergate' and fc.bucket_ms = r.bucket_ms and fc.model = r.model \
             ), \
             scaled_tokens as materialized ( \
               select node, source, model, bucket_ms, raw_total, \
                      case when source = 'astergate' then \
                        case when raw_messages > 0 and ratio > 0 \
                             then least(raw_messages, greatest(1::bigint, round(raw_messages::numeric * ratio)::bigint)) \
                             else 0::bigint end \
                      else raw_messages end as messages, \
                      case when source = 'astergate' then round(raw_in::numeric * ratio)::bigint else raw_in end as input_tokens, \
                      case when source = 'astergate' then round(raw_out::numeric * ratio)::bigint else raw_out end as output_tokens, \
                      case when source = 'astergate' then round(raw_cw::numeric * ratio)::bigint else raw_cw end as cache_write_tokens, \
                      case when source = 'astergate' then round(raw_cr::numeric * ratio)::bigint else raw_cr end as cache_read_tokens, \
                      case when source = 'astergate' and raw_usd is not null then raw_usd * ratio else raw_usd end as usd \
                 from scaled_raw \
             ), \
             rows as materialized ( \
               select node, source, model, bucket_ms, messages, \
                      input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, \
                      (input_tokens::numeric + output_tokens::numeric + cache_write_tokens::numeric + cache_read_tokens::numeric) as total, \
                      case when source = 'astergate' \
                           then greatest(0::numeric, raw_total - (input_tokens::numeric + output_tokens::numeric + cache_write_tokens::numeric + cache_read_tokens::numeric)) \
                           else 0::numeric end as deduped_tokens \
                 from scaled_tokens \
             )"
        )
    };
}

macro_rules! tokens_sum_sql {
    () => {
        "jsonb_build_object('input', sum(input_tokens), 'output', sum(output_tokens), 'cache_write', sum(cache_write_tokens), 'cache_read', sum(cache_read_tokens))"
    };
}

macro_rules! total_json_sql {
    () => {
        "(select jsonb_build_object( \
           'usd', coalesce(sum(usd), 0), \
           'tokens', jsonb_build_object( \
             'input', coalesce(sum(input_tokens), 0), \
             'output', coalesce(sum(output_tokens), 0), \
             'cache_write', coalesce(sum(cache_write_tokens), 0), \
             'cache_read', coalesce(sum(cache_read_tokens), 0)), \
           'unpriced_tokens', coalesce(sum(total) filter (where usd is null), 0)) from m)"
    };
}

macro_rules! landings_cte_sql {
    () => {
        "landings as materialized ( \
           select s.mission_id, count(distinct s.task_id) as landed \
             from spawn_task_spans s \
            where s.outcome in ('landed', 'accepted') \
              and s.closed_at_ms >= $1 and s.closed_at_ms < $2 \
              and ($3::bigint is null or s.mission_id = $3::bigint) \
            group by s.mission_id)"
    };
}

macro_rules! landed_fields_sql {
    () => {
        "'landed', (select coalesce(sum(landed), 0) from landings), \
         'usd_per_landing', (select coalesce(sum(m.usd), 0) / nullif((select sum(landed) from landings), 0) from m)"
    };
}

macro_rules! job_outcome_sql {
    () => {
        "case \
           when j.state = 'cancelled' then 'cancelled' \
           when j.state = 'fallback_local' then 'fallback_local' \
           when j.state = 'dead_letter' then 'failed' \
           when j.state = 'completed' and coalesce(j.exit_code, 0) = 0 then 'completed' \
           when j.state = 'completed' then 'failed' \
           else j.state \
         end as outcome"
    };
}

const WINDOW: &str = concat!(
    "with m as materialized ( \
       select c.execution_id, c.agent_id, c.mission_id, c.task_id, c.model, \
              c.at_ms, c.message_id, c.usd, c.input_tokens, c.output_tokens, \
              c.cache_write_tokens, c.cache_read_tokens, ",
    total_tokens_sql!(),
    " as total \
         from spawn_cost_messages c \
        where c.at_ms >= $1 and c.at_ms < $2 \
          and ($3::bigint is null or c.mission_id = $3::bigint) \
     ), ",
    landings_cte_sql!(),
    ", by_execution_model as materialized ( \
       select execution_id, model, max(agent_id) as agent_id, sum(usd) as usd, \
              sum(input_tokens) as input_tokens, sum(output_tokens) as output_tokens, \
              sum(cache_write_tokens) as cache_write_tokens, sum(cache_read_tokens) as cache_read_tokens, \
              coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens \
         from m group by execution_id, model \
     ), execution_models as ( \
       select execution_id, \
              jsonb_agg(jsonb_build_object('model', model, 'usd', usd, \
                                           'tokens', jsonb_build_object('input', input_tokens, 'output', output_tokens, \
                                                                        'cache_write', cache_write_tokens, 'cache_read', cache_read_tokens), \
                                           'unpriced_tokens', unpriced_tokens) \
                        order by usd desc nulls last, model) as models \
         from by_execution_model group by execution_id \
     ), latest_exec_task as ( \
       select distinct on (execution_id) execution_id, task_id \
         from m where task_id is not null \
        order by execution_id, at_ms desc, message_id \
     ), totals as materialized ( \
       select coalesce(sum(usd), 0) as usd, coalesce(sum(input_tokens), 0) as input_tokens, \
              coalesce(sum(output_tokens), 0) as output_tokens, coalesce(sum(cache_write_tokens), 0) as cache_write_tokens, \
              coalesce(sum(cache_read_tokens), 0) as cache_read_tokens, coalesce(sum(unpriced_tokens), 0) as unpriced_tokens \
         from by_execution_model \
     ), total_landed as materialized ( \
       select coalesce(sum(landed), 0) as landed from landings \
     ) \
     select jsonb_build_object( \
       'total', (select jsonb_build_object('usd', usd, 'tokens', jsonb_build_object('input', input_tokens, \
                   'output', output_tokens, 'cache_write', cache_write_tokens, 'cache_read', cache_read_tokens), \
                   'unpriced_tokens', unpriced_tokens) from totals), \
       'models', coalesce((select jsonb_agg(jsonb_build_object( \
                     'model', model, 'usd', usd, 'tokens', tokens, 'unpriced_tokens', unpriced_tokens) \
                     order by usd desc nulls last, model) \
                   from (select model, sum(usd) as usd, ",
    tokens_sum_sql!(),
    " as tokens, coalesce(sum(unpriced_tokens), 0) as unpriced_tokens \
                           from by_execution_model group by model) g), '[]'::jsonb), \
       'landed', (select landed from total_landed), \
       'usd_per_landing', (select t.usd / nullif(l.landed, 0) from totals t, total_landed l), \
       'missions', coalesce((select jsonb_agg(jsonb_build_object( \
                     'mission', g.mission_id, 'usd', g.usd, 'tokens', g.tokens, \
                     'unpriced_tokens', g.unpriced_tokens, 'landed', coalesce(l.landed, 0), \
                     'usd_per_landing', g.usd / nullif(l.landed, 0)) \
                     order by g.usd desc, g.unpriced_tokens desc, g.mission_id) \
                   from (select mission_id, coalesce(sum(usd), 0) as usd, ",
    tokens_sum_sql!(),
    " as tokens, coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens \
                           from m where mission_id is not null group by mission_id) g \
                   left join landings l on l.mission_id = g.mission_id), '[]'::jsonb), \
       'tasks', coalesce((select jsonb_agg(jsonb_build_object( \
                     'task', task_id, 'mission', mission_id, 'usd', usd, 'tokens', tokens, \
                     'unpriced_tokens', unpriced_tokens) \
                     order by usd desc, unpriced_tokens desc, task_id) \
                   from (select task_id, max(mission_id) as mission_id, coalesce(sum(usd), 0) as usd, ",
    tokens_sum_sql!(),
    " as tokens, coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens \
                           from m where task_id is not null group by task_id) g), '[]'::jsonb), \
       'agents', coalesce((select jsonb_agg(jsonb_build_object( \
                     'agent', agent_id, 'usd', usd, 'tokens', tokens, 'unpriced_tokens', unpriced_tokens) \
                     order by usd desc, unpriced_tokens desc, agent_id) \
                   from (select agent_id, coalesce(sum(usd), 0) as usd, ",
    tokens_sum_sql!(),
    " as tokens, coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens \
                           from m group by agent_id) g), '[]'::jsonb), \
       'executions', coalesce((select jsonb_agg(jsonb_build_object( \
                     'execution', g.execution_id, 'agent', g.agent_id, 'task', lt.task_id, \
                     'usd', g.usd, 'tokens', g.tokens, 'unpriced_tokens', g.unpriced_tokens, \
                     'models', coalesce(e.models, '[]'::jsonb)) \
                     order by g.usd desc, g.unpriced_tokens desc, g.execution_id) \
                   from (select execution_id, max(agent_id) as agent_id, coalesce(sum(usd), 0) as usd, ",
    tokens_sum_sql!(),
    " as tokens, coalesce(sum(unpriced_tokens), 0) as unpriced_tokens \
                           from by_execution_model group by execution_id) g \
                   left join latest_exec_task lt on lt.execution_id = g.execution_id \
                   left join execution_models e on e.execution_id = g.execution_id), '[]'::jsonb), \
       'counted_since_ms', (select min(at_ms) from spawn_cost_messages))"
);

const SUMMARY: &str = concat!(
    "with m as materialized ( \
       select c.usd, c.input_tokens, c.output_tokens, c.cache_write_tokens, c.cache_read_tokens, ",
    total_tokens_sql!(),
    " as total \
         from spawn_cost_messages c \
        where c.at_ms >= $1 and c.at_ms < $2 \
          and ($3::bigint is null or c.mission_id = $3::bigint) \
     ), ",
    landings_cte_sql!(),
    " \
     select jsonb_build_object('total', ",
    total_json_sql!(),
    ", ",
    landed_fields_sql!(),
    ")"
);

const SCORECARD_BATCH: &str = concat!(
    "with m as materialized ( \
       select c.mission_id, (c.at_ms >= $2) as is_cur, \
              coalesce(sum(c.usd), 0) as usd, \
              coalesce(sum(c.input_tokens + c.output_tokens + c.cache_write_tokens + c.cache_read_tokens), 0)::bigint as pg_tokens, \
              coalesce(sum(",
    total_tokens_sql!(),
    ") filter (where c.usd is null), 0) as unpriced_tokens \
         from spawn_cost_messages c \
        where c.at_ms >= $1 and c.at_ms < $3 \
          and ($4::bigint is null or c.mission_id = $4::bigint) \
        group by c.mission_id, (c.at_ms >= $2) \
     ), l as materialized ( \
       select s.mission_id, (s.closed_at_ms >= $2) as is_cur, \
              count(distinct s.task_id) as landed \
         from spawn_task_spans s \
        where s.outcome in ('landed', 'accepted') \
          and s.closed_at_ms >= $1 and s.closed_at_ms < $3 \
          and ($4::bigint is null or s.mission_id = $4::bigint) \
        group by s.mission_id, (s.closed_at_ms >= $2) \
     ), fleet_m as ( \
       select coalesce(sum(usd) filter (where is_cur), 0) as cur_usd, \
              coalesce(sum(usd) filter (where not is_cur), 0) as prev_usd, \
              coalesce(sum(pg_tokens) filter (where is_cur), 0)::bigint as pg_tokens, \
              coalesce(sum(unpriced_tokens) filter (where is_cur), 0) as unpriced_tokens \
         from m \
     ), fleet_l as ( \
       select sum(landed) filter (where is_cur) as cur_landed, \
              sum(landed) filter (where not is_cur) as prev_landed \
         from l \
     ), mids as ( \
       select mission_id from m where mission_id is not null \
       union \
       select mission_id from l where mission_id is not null \
     ), per_m as ( \
       select id.mission_id, \
              coalesce(cm.usd, 0) as cur_usd, \
              coalesce(cm.pg_tokens, 0)::bigint as pg_tokens, \
              coalesce(cm.unpriced_tokens, 0) as unpriced_tokens, \
              coalesce(cm.usd, 0) / nullif(cl.landed, 0) as usd_per_landing, \
              coalesce(pm.usd, 0) / nullif(pl.landed, 0) as prev_usd_per_landing \
         from mids id \
         left join m cm on cm.mission_id = id.mission_id and cm.is_cur \
         left join m pm on pm.mission_id = id.mission_id and not pm.is_cur \
         left join l cl on cl.mission_id = id.mission_id and cl.is_cur \
         left join l pl on pl.mission_id = id.mission_id and not pl.is_cur \
     ) \
     select jsonb_build_object( \
       'fleet', (select jsonb_build_object( \
                   'usd_total', fm.cur_usd, 'pg_tokens', fm.pg_tokens, \
                   'unpriced_tokens', fm.unpriced_tokens, \
                   'usd_per_landing', fm.cur_usd / nullif(fl.cur_landed, 0), \
                   'prev_usd_per_landing', fm.prev_usd / nullif(fl.prev_landed, 0)) \
                 from fleet_m fm, fleet_l fl), \
       'missions', coalesce((select jsonb_object_agg(mission_id::text, jsonb_build_object( \
                     'usd_total', cur_usd, 'pg_tokens', pg_tokens, \
                     'unpriced_tokens', unpriced_tokens, \
                     'usd_per_landing', usd_per_landing, \
                     'prev_usd_per_landing', prev_usd_per_landing)) from per_m), '{}'::jsonb))"
);

const COVERAGE: &str = concat!(
    "with jobs as materialized ( \
       select 'exec_' || j.job_id as execution, j.job_id as job, coalesce(n.name, j.node_id) as node, \
              n.beat ->> 'node_version' as node_version, nullif(j.spec #>> '{inputs,engine}', '') as engine, \
              nullif(j.spec #>> '{inputs,model}', '') as requested_model, \
              j.task_id, j.mission_id, j.attempts, j.enqueued_at_ms as queued_at_ms, j.finished_at_ms as ended_at_ms, \
              ",
    job_outcome_sql!(),
    " \
         from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id \
        where j.kind = 'agent' and j.finished_at_ms >= $1 and j.finished_at_ms < $2 \
          and ($4::bigint is null or j.mission_id = $4::bigint) \
     ), usage_by_model as materialized ( \
       select c.execution_id, c.model, count(*) as messages, count(*) filter (where c.usd is null) as unpriced_messages, \
              coalesce(sum(c.usd), 0) as usd, coalesce(sum(c.input_tokens), 0) as input_tokens, \
              coalesce(sum(c.output_tokens), 0) as output_tokens, \
              coalesce(sum(c.cache_write_tokens), 0) as cache_write_tokens, \
              coalesce(sum(c.cache_read_tokens), 0) as cache_read_tokens, \
              coalesce(sum((c.input_tokens + c.output_tokens + c.cache_write_tokens + c.cache_read_tokens)::numeric) filter (where c.usd is null), 0) as unpriced_tokens \
         from spawn_cost_messages c where c.execution_id in (select execution from jobs) group by c.execution_id, c.model \
     ), distinct_pairs as materialized ( \
       select distinct g.requested_model, u.model from jobs g join usage_by_model u on u.execution_id = g.execution where g.requested_model is not null \
     ), pair_mismatch as materialized ( \
       select requested_model, model, spawn_cost_model_mismatch(requested_model, model, null) as mismatch from distinct_pairs \
     ), exec_mismatch as ( \
       select g.execution, bool_or(pm.mismatch) as mismatch \
         from jobs g join usage_by_model u on u.execution_id = g.execution \
         join pair_mismatch pm on pm.requested_model = g.requested_model and pm.model = u.model \
        where g.requested_model is not null group by g.execution \
     ), usage as materialized ( \
       select u.execution_id, sum(u.messages)::bigint as messages, sum(u.unpriced_messages)::bigint as unpriced_messages, \
              coalesce(sum(u.usd), 0) as usd, coalesce(sum(u.input_tokens), 0)::bigint as input_tokens, \
              coalesce(sum(u.output_tokens), 0)::bigint as output_tokens, \
              coalesce(sum(u.cache_write_tokens), 0)::bigint as cache_write_tokens, \
              coalesce(sum(u.cache_read_tokens), 0)::bigint as cache_read_tokens, \
              coalesce(sum(u.unpriced_tokens), 0) as unpriced_tokens, \
              coalesce(jsonb_agg(u.model order by u.model), '[]'::jsonb) as reported_models \
         from usage_by_model u group by u.execution_id \
     ), observed as materialized ( \
       select e.execution_id, \
              bool_or(e.event_name = 'model.usage' or (e.event_name = 'agent.observed' and e.kind -> 'detail' ->> 'fidelity' = 'session_enriched')) as source_reading \
         from spawn_events e \
        where e.execution_id in (select execution from jobs) and e.event_name in ('agent.observed', 'model.usage') \
        group by e.execution_id \
     ), rows as ( \
       select g.*, coalesce(u.messages, 0) as messages, coalesce(u.unpriced_messages, 0) as unpriced_messages, u.usd, \
              coalesce(u.input_tokens, 0) as input_tokens, coalesce(u.output_tokens, 0) as output_tokens, \
              coalesce(u.cache_write_tokens, 0) as cache_write_tokens, coalesce(u.cache_read_tokens, 0) as cache_read_tokens, \
              coalesce(u.unpriced_tokens, 0) as unpriced_tokens, coalesce(u.reported_models, '[]'::jsonb) as reported_models, \
              o.execution_id is not null as has_events, coalesce(o.source_reading, false) as source_reading, \
              case when coalesce(u.messages, 0) > 0 then null \
                   when o.execution_id is null then 'no_execution' \
                   when not coalesce(o.source_reading, false) then 'unsupported' \
                   when g.outcome in ('failed', 'cancelled', 'fallback_local') then 'failed' \
                   else 'unknown' end as reason, em.mismatch as exec_mismatch_flag \
         from jobs g left join usage u on u.execution_id = g.execution \
         left join observed o on o.execution_id = g.execution left join exec_mismatch em on em.execution = g.execution \
     ), classified as materialized ( \
       select r.*, \
              case when r.messages > 0 and r.unpriced_messages = 0 then 'collected' \
                   when r.messages > 0 then 'collected_unpriced' \
                   when r.reason = 'failed' then 'collection_failed' \
                   else 'not_provided' end as coverage, \
              case when r.requested_model is null then null else coalesce(r.exec_mismatch_flag, false) end as model_mismatch \
         from rows r \
     ), counts as ( \
       select count(*) as total, \
              count(*) filter (where coverage = 'collected') as collected, \
              count(*) filter (where coverage = 'collected_unpriced') as collected_unpriced, \
              count(*) filter (where coverage = 'not_provided') as not_provided, \
              count(*) filter (where coverage = 'collection_failed') as collection_failed, \
              count(*) filter (where messages > 0) as with_usage, \
              count(*) filter (where messages = 0) as missing, \
              count(*) filter (where unpriced_messages > 0) as unpriced, \
              count(*) filter (where model_mismatch) as model_mismatch, \
              count(*) filter (where attempts > 1) as retried, \
              count(*) filter (where reason = 'unsupported') as r_unsupported, \
              count(*) filter (where reason = 'unknown') as r_unknown, \
              count(*) filter (where reason = 'no_execution') as r_no_execution, \
              count(*) filter (where reason = 'failed') as r_failed, \
              count(*) filter (where outcome = 'completed') as o_completed, \
              count(*) filter (where outcome = 'failed') as o_failed, \
              count(*) filter (where outcome = 'cancelled') as o_cancelled, \
              count(*) filter (where outcome = 'fallback_local') as o_fallback_local \
         from classified \
     ) \
     select jsonb_build_object( \
       'total', s.total, 'collected', s.collected, 'collected_unpriced', s.collected_unpriced, \
       'not_provided', s.not_provided, 'collection_failed', s.collection_failed, \
       'with_usage', s.with_usage, 'missing', s.missing, 'unpriced', s.unpriced, \
       'model_mismatch', s.model_mismatch, 'retried', s.retried, \
       'reasons', jsonb_build_object('unsupported', s.r_unsupported, 'unknown', s.r_unknown, \
           'no_execution', s.r_no_execution, 'failed', s.r_failed), \
       'outcomes', jsonb_build_object('completed', s.o_completed, 'failed', s.o_failed, \
           'cancelled', s.o_cancelled, 'fallback_local', s.o_fallback_local), \
       'listed', least(s.total, greatest($3::bigint, 0)), 'truncated', s.total > $3::bigint, \
       'executions', coalesce((select jsonb_agg(jsonb_build_object( \
             'execution', c.execution, 'job', c.job, 'node', c.node, 'node_version', c.node_version, \
             'engine', c.engine, 'requested_model', c.requested_model, 'reported_models', c.reported_models, \
             'model_mismatch', c.model_mismatch, 'task', c.task_id, 'mission', c.mission_id, \
             'queued_at_ms', c.queued_at_ms, 'ended_at_ms', c.ended_at_ms, 'outcome', c.outcome, \
             'attempts', c.attempts, 'has_execution', c.has_events, 'coverage', c.coverage, \
             'reason', c.reason, 'messages', c.messages, \
             'tokens', jsonb_build_object('input', c.input_tokens, 'output', c.output_tokens, \
                 'cache_write', c.cache_write_tokens, 'cache_read', c.cache_read_tokens), \
             'unpriced_tokens', c.unpriced_tokens, \
             'estimate_usd', case when c.messages > 0 then coalesce(c.usd, 0) end) \
             order by c.ended_at_ms desc, c.execution desc) \
           from (select * from classified order by ended_at_ms desc, execution desc limit $3) c), '[]'::jsonb)) from counts s"
);

const COVERAGE_ROWS: i64 = 500;

const TREND: &str = concat!(
    "with ",
    effective_node_usage_cte!("$4::bigint is null"),
    " select coalesce(jsonb_agg(jsonb_build_object( \
       'since_ms', $1::bigint + s.i * $3::bigint, 'usd', coalesce(b.usd, 0), \
       'unpriced_tokens', coalesce(b.unpriced_tokens, 0)) order by s.i), '[]'::jsonb) \
     from generate_series(0::bigint, ($2::bigint - $1::bigint - 1) / $3::bigint) as s(i) \
     left join (select i, coalesce(sum(usd), 0) as usd, coalesce(sum(unpriced_tokens), 0) as unpriced_tokens \
                  from (select (c.at_ms - $1::bigint) / $3::bigint as i, c.usd, \
                               case when c.usd is null then ",
    total_tokens_sql!(),
    " else 0 end as unpriced_tokens \
                          from spawn_cost_messages c \
                         where c.at_ms >= $1::bigint and c.at_ms < $2::bigint \
                           and ($4::bigint is null or c.mission_id = $4::bigint) \
                        union all \
                        select (greatest(c.bucket_ms, $1::bigint) - $1::bigint) / $3::bigint as i, c.usd, \
                               case when c.usd is null then c.total else 0 end as unpriced_tokens \
                          from rows c \
                         where $4::bigint is null \
                           and c.source <> 'astergate_ext') src \
                 group by 1) b on b.i = s.i"
);

const TOKEN_TREND: &str = concat!(
    "select coalesce(jsonb_agg(jsonb_build_object( \
       'since_ms', $1::bigint + s.i * $3::bigint, 'tokens', coalesce(b.tokens, 0), \
       'input_tokens', coalesce(b.input_tokens, 0), 'output_tokens', coalesce(b.output_tokens, 0), \
       'cache_write_tokens', coalesce(b.cache_write_tokens, 0), \
       'cache_read_tokens', coalesce(b.cache_read_tokens, 0), 'usd', coalesce(b.usd, 0)) order by s.i), '[]'::jsonb) \
     from generate_series(0::bigint, ($2::bigint - $1::bigint - 1) / $3::bigint) as s(i) \
     left join (select (c.at_ms - $1::bigint) / $3::bigint as i, \
                       coalesce(sum(c.input_tokens), 0) as input_tokens, \
                       coalesce(sum(c.output_tokens), 0) as output_tokens, \
                       coalesce(sum(c.cache_write_tokens), 0) as cache_write_tokens, \
                       coalesce(sum(c.cache_read_tokens), 0) as cache_read_tokens, \
                       coalesce(sum(",
    total_tokens_sql!(),
    "), 0) as tokens, \
                       coalesce(sum(c.usd), 0) as usd \
                  from spawn_cost_messages c \
                 where c.at_ms >= $1::bigint and c.at_ms < $2::bigint group by 1) b on b.i = s.i"
);

const NODE_USAGE: &str = concat!(
    "with ",
    effective_node_usage_cte!("true"),
    ", \
     owner_rows as (select * from rows where source <> 'astergate_ext'), \
     node_agg as ( \
       select node, \
              coalesce(sum(messages) filter (where source <> 'astergate_ext'), 0) as messages, \
              coalesce(sum(usd) filter (where source <> 'astergate_ext'), 0) as usd, \
              jsonb_build_object( \
                'input', coalesce(sum(input_tokens) filter (where source <> 'astergate_ext'), 0), \
                'output', coalesce(sum(output_tokens) filter (where source <> 'astergate_ext'), 0), \
                'cache_write', coalesce(sum(cache_write_tokens) filter (where source <> 'astergate_ext'), 0), \
                'cache_read', coalesce(sum(cache_read_tokens) filter (where source <> 'astergate_ext'), 0) \
              ) as tokens, \
              coalesce(sum(deduped_tokens), 0) as deduped_tokens, \
              coalesce(jsonb_agg(distinct source order by source), '[]'::jsonb) as sources \
         from rows group by node \
     ), \
     latest_seen as ( \
       select node, max(recorded_at_ms) as last_recorded_at_ms \
         from spawn_node_usage_buckets group by node \
     ), \
     active_nodes as ( \
       select name, last_beat_ms, lost_recorded \
         from spawn_node_state where status = 'active' \
     ), \
     listed_nodes as ( \
       select name, last_beat_ms, lost_recorded from active_nodes \
       union all \
       select distinct b.node as name, null::bigint as last_beat_ms, false as lost_recorded \
         from spawn_node_usage_buckets b \
        where b.source in ('astergate', 'astergate_ext') \
          and b.node not in (select name from active_nodes) \
     ) \
     select jsonb_build_object( \
       'total', jsonb_build_object( \
         'usd', (select coalesce(sum(usd), 0) from owner_rows), \
         'messages', (select coalesce(sum(messages), 0) from owner_rows), \
         'tokens', (select jsonb_build_object( \
           'input', coalesce(sum(input_tokens), 0), \
           'output', coalesce(sum(output_tokens), 0), \
           'cache_write', coalesce(sum(cache_write_tokens), 0), \
           'cache_read', coalesce(sum(cache_read_tokens), 0)) from owner_rows), \
         'unpriced_tokens', (select coalesce(sum(total) filter (where usd is null), 0) from owner_rows), \
         'deduped_tokens', (select coalesce(sum(deduped_tokens), 0) from rows)), \
       'by_node', coalesce(( \
         select jsonb_agg(jsonb_build_object( \
           'node', n.name, \
           'status', case \
             when ls.last_recorded_at_ms >= $3::bigint - 900000 then 'reported' \
             when ls.last_recorded_at_ms is not null then 'stale' \
             when not n.lost_recorded and n.last_beat_ms >= $3::bigint - 120000 then 'no_collector' \
             else 'unreachable' \
           end, \
           'last_recorded_at_ms', ls.last_recorded_at_ms, \
           'messages', coalesce(a.messages, 0), \
           'tokens', coalesce(a.tokens, '{\"input\":0,\"output\":0,\"cache_write\":0,\"cache_read\":0}'::jsonb), \
           'usd', coalesce(a.usd, 0), \
           'deduped_tokens', coalesce(a.deduped_tokens, 0), \
           'sources', coalesce(a.sources, '[]'::jsonb)) order by n.name) \
           from listed_nodes n \
           left join node_agg a on a.node = n.name \
           left join latest_seen ls on ls.node = n.name), '[]'::jsonb), \
       'by_model', coalesce(( \
         select jsonb_agg(jsonb_build_object( \
           'model', model, 'source', source, 'messages', messages, 'tokens', tokens, \
           'usd', usd, 'unpriced_tokens', unpriced_tokens) \
           order by usd desc nulls last, model, source) \
           from ( \
             select model, source, sum(messages) as messages, sum(usd) as usd, \
                    jsonb_build_object( \
                      'input', coalesce(sum(input_tokens), 0), \
                      'output', coalesce(sum(output_tokens), 0), \
                      'cache_write', coalesce(sum(cache_write_tokens), 0), \
                      'cache_read', coalesce(sum(cache_read_tokens), 0) \
                    ) as tokens, \
                    coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens \
               from rows group by model, source \
              having sum(messages) > 0 or sum(total) > 0) g), '[]'::jsonb))"
);

const BUDGETS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'mission', m.id, 'budget_usd', m.budget -> 'daily_usd',
         'spent_usd', coalesce((select sum(c.usd) from spawn_cost_messages c
                                 where c.mission_id = m.id and c.at_ms >= $1 and c.at_ms < $2), 0))
         order by m.id), '[]'::jsonb)
  from mission_missions m
 where jsonb_typeof(m.budget -> 'daily_usd') = 'number'
   and ($3::bigint is null or m.id = $3::bigint)";

const COST_RECORD_SCHEMA: &str = "select c.relnamespace::regnamespace::text from pg_class c where c.oid = 'spawn_cost_messages'::regclass";

const RECONCILIATION: &str = concat!(
    "with wm as ( \
       select coalesce($3::bigint, (select coalesce(max(id), 0) from spawn_events)) as event_id, \
              coalesce($4::bigint, (extract(epoch from clock_timestamp()) * 1000)::bigint) as as_of_ms \
     ), msgs as materialized ( \
       select c.execution_id, c.agent_id, c.task_id, c.mission_id, c.at_ms, c.message_id, \
              c.usage_source, c.model, c.requested_model, c.attested_model, \
              c.attestation_kind, c.attestation_ref, c.usd, \
              c.input_tokens, c.output_tokens, c.cache_write_tokens, c.cache_read_tokens, ",
    total_tokens_sql!(),
    " as total_tokens \
         from spawn_cost_messages c \
        where c.at_ms >= $1::bigint and c.at_ms < $2::bigint \
          and ($3::bigint is null or c.first_event_id <= $3::bigint) \
          and ($4::bigint is null or c.recorded_at_ms <= $4::bigint) \
          and ($6::bigint is null or c.task_id = $6::bigint) \
          and ($8::bigint is null or c.mission_id = $8::bigint) \
     ), jobs as materialized ( \
       select 'exec_' || j.job_id as execution_id, j.job_id, j.task_id, j.mission_id, j.attempts, \
              j.state, j.exit_code, j.enqueued_at_ms, j.finished_at_ms, \
              nullif(btrim(j.spec #>> '{inputs,model}'), '') as requested_model, \
              ",
    job_outcome_sql!(),
    ", \
              (j.exit_code = 124 \
               or coalesce(j.result ->> 'reason', j.result ->> 'error', j.result ->> 'status', '') ~* '(timeout|timed_out|lease_expired|uncertain)' \
               or coalesce((j.cost ->> 'charge_uncertain')::boolean, false) \
               or coalesce((j.spec ->> 'timeout_possible_charge')::boolean, false)) as timed_out_possible_charge \
         from spawn_remote_jobs j \
        where j.kind = 'agent' \
          and (($6::bigint is not null and j.task_id = $6::bigint) \
               or (coalesce(j.finished_at_ms, j.enqueued_at_ms) >= $1::bigint \
                   and coalesce(j.finished_at_ms, j.enqueued_at_ms) < $2::bigint)) \
          and ($4::bigint is null or j.enqueued_at_ms <= $4::bigint) \
          and ($8::bigint is null or j.mission_id = $8::bigint) \
     ), distinct_triples as materialized ( \
       select distinct requested_model, model, attested_model from msgs \
     ), msg_triples as materialized ( \
       select requested_model, model, attested_model, \
              spawn_cost_model_mismatch(requested_model, model, attested_model) as mismatch \
         from distinct_triples \
     ), exec_mismatch as ( \
       select c.execution_id, bool_or(t.mismatch) as msg_mismatch \
         from (select distinct execution_id, requested_model, model, attested_model from msgs) c \
         join msg_triples t \
           on t.requested_model is not distinct from c.requested_model \
          and t.model is not distinct from c.model \
          and t.attested_model is not distinct from c.attested_model \
        group by c.execution_id \
     ), exec_msgs as materialized ( \
       select c.execution_id, max(c.agent_id) as agent_id, \
              (array_agg(c.task_id order by c.at_ms desc, c.message_id) filter (where c.task_id is not null))[1] as task_id, \
              (array_agg(c.mission_id order by c.at_ms desc, c.message_id) filter (where c.mission_id is not null))[1] as mission_id, \
              count(*) as messages, count(*) filter (where c.usd is null) as unpriced_messages, \
              case when count(*) filter (where c.usd is not null) > 0 then sum(c.usd) else null end as estimated_usd, \
              sum(c.input_tokens) as input_tokens, sum(c.output_tokens) as output_tokens, \
              sum(c.cache_write_tokens) as cache_write_tokens, sum(c.cache_read_tokens) as cache_read_tokens, \
              sum(c.total_tokens) as total_tokens, \
              coalesce(sum(c.total_tokens) filter (where c.usd is null), 0) as unpriced_tokens, \
              (array_agg(c.requested_model order by c.at_ms desc, c.message_id) filter (where c.requested_model is not null))[1] as requested_model, \
              (array_agg(c.model order by c.at_ms desc, c.message_id))[1] as reported_model, \
              coalesce(jsonb_agg(distinct c.model order by c.model), '[]'::jsonb) as reported_models, \
              (array_agg(c.attested_model order by c.at_ms desc, c.message_id) filter (where c.attested_model is not null))[1] as attested_model, \
              (array_agg(c.attestation_kind order by c.at_ms desc, c.message_id) filter (where c.attested_model is not null))[1] as attestation_kind, \
              (array_agg(c.attestation_ref order by c.at_ms desc, c.message_id) filter (where c.attested_model is not null))[1] as attestation_ref, \
              coalesce(max(em.msg_mismatch::int), 0) = 1 as msg_mismatch, \
              coalesce(jsonb_agg(distinct c.usage_source order by c.usage_source), '[]'::jsonb) as usage_sources, \
              min(c.at_ms) as earliest_at_ms, max(c.at_ms) as latest_at_ms \
         from msgs c left join exec_mismatch em on em.execution_id = c.execution_id group by c.execution_id \
     ), all_execs as materialized ( \
       select execution_id from exec_msgs union select execution_id from jobs \
     ), ev_core as ( \
       select e.execution_id, max(e.agent_id) as agent_id, min(e.recorded_at_ms) as first_event_at_ms, \
              bool_or(e.event_name in ('agent.observed', 'model.usage')) as has_obs, \
              bool_or(e.event_name = 'model.usage' or (e.event_name = 'agent.observed' and e.kind -> 'detail' ->> 'fidelity' = 'session_enriched')) as source_reading, \
              bool_or((e.event_name = 'execution.ended' \
                       and (e.kind -> 'detail' ->> 'cause' = 'lost' \
                            or coalesce(e.kind -> 'detail' ->> 'evidence', '') ~* '(timeout|timed_out|uncertain)')) \
                      or (e.event_name = 'agent.observed' \
                          and (e.kind -> 'detail' ->> 'event_kind' in ('request_timeout', 'lease_expired') \
                               or coalesce(e.kind -> 'detail' -> 'metadata' ->> 'timeout', '') = 'true' \
                               or coalesce(e.kind -> 'detail' -> 'metadata' ->> 'fault', '') in ('request_timeout')))) as event_timeout \
         from spawn_events e \
        where e.execution_id in (select execution_id from all_execs) \
          and e.event_name in ('agent.observed', 'model.usage', 'execution.started', 'execution.ended') \
          and ($3::bigint is null or e.id <= $3::bigint) group by e.execution_id \
     ), ev_reports_raw as materialized ( \
       select e.execution_id, e.id, \
              nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reported_model'), '') as reported_model, \
              nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reason'), '') as reason \
         from spawn_events e \
        where e.execution_id in (select execution_id from all_execs) \
          and e.event_name = 'agent.observed' and e.kind -> 'detail' ->> 'event_kind' = 'usage_report' \
          and ($3::bigint is null or e.id <= $3::bigint) \
     ), ev_reported_model as ( \
       select distinct on (execution_id) execution_id, reported_model as report_reported_model \
         from ev_reports_raw where reported_model is not null order by execution_id, id desc \
     ), ev_report_reason as ( \
       select distinct on (execution_id) execution_id, reason as report_reason \
         from ev_reports_raw where reason is not null order by execution_id, id desc \
     ), ev as materialized ( \
       select c.execution_id, c.agent_id, c.first_event_at_ms, c.has_obs, c.source_reading, \
              rm.report_reported_model, rr.report_reason, c.event_timeout \
         from ev_core c left join ev_reported_model rm on rm.execution_id = c.execution_id \
         left join ev_report_reason rr on rr.execution_id = c.execution_id \
     ), bills_raw as materialized ( \
       select b.*, \
              case when b.currency = 'USD' then 1::numeric \
                   when b.fx_rate_to_usd is not null then b.fx_rate_to_usd \
                   else (select f.rate_to_usd from spawn_cost_fx_rates f \
                          where f.currency = b.currency and f.effective_ms <= b.period_end_ms \
                            and ($4::bigint is null or f.ingested_at_ms <= $4::bigint) \
                          order by f.effective_ms desc limit 1) end as effective_fx \
         from spawn_cost_bills b \
        where b.period_start_ms < $2::bigint and b.period_end_ms > $1::bigint \
          and ($4::bigint is null or b.ingested_at_ms <= $4::bigint) \
          and (($6::bigint is null and $8::bigint is null) \
               or (b.execution_id is null and b.message_id is null) \
               or b.execution_id in (select execution_id from all_execs) \
               or exists (select 1 from msgs m where m.message_id = b.message_id \
                             and (b.usage_source is null or m.usage_source = b.usage_source))) \
     ), bills as materialized ( \
       select br.*, \
              case when br.effective_fx is not null then br.amount * br.effective_fx else null end as actual_usd, \
              coalesce(br.execution_id, \
                (select m.execution_id from msgs m \
                  where br.message_id is not null and m.message_id = br.message_id \
                    and (br.usage_source is null or m.usage_source = br.usage_source) \
                  order by m.at_ms, m.usage_source limit 1)) as matched_execution_id \
         from bills_raw br \
     ), bill_totals as ( \
       select count(*) as line_count, bool_or(effective_fx is null) as has_missing_fx, \
              case when count(*) > 0 and not bool_or(effective_fx is null) then sum(actual_usd) else null end as actual_usd, \
              coalesce(sum(actual_usd) filter (where matched_execution_id is null), 0) as pool_actual_usd, \
              coalesce(jsonb_agg(distinct 'missing_fx:' || currency order by 'missing_fx:' || currency) \
                       filter (where effective_fx is null), '[]'::jsonb) as missing_fx_reasons \
         from bills \
     ), direct_bill_by_exec as ( \
       select matched_execution_id as execution_id, count(*) as bill_lines, bool_or(effective_fx is null) as missing_fx, \
              case when not bool_or(effective_fx is null) then sum(actual_usd) else null end as direct_actual_usd \
         from bills where matched_execution_id is not null group by matched_execution_id \
     ), window_est as ( \
       select case when count(*) filter (where usd is not null) > 0 then sum(usd) else null end as estimated_usd, \
              coalesce(sum(total_tokens), 0) as total_tokens from msgs \
     ), exec_base as materialized ( \
       select a.execution_id, coalesce(m.task_id, j.task_id) as task_id, coalesce(m.mission_id, j.mission_id) as mission_id, \
              coalesce(m.agent_id, ev.agent_id) as agent_id, j.job_id, coalesce(j.attempts, 1) as attempts, \
              coalesce(j.outcome, case when coalesce(m.messages, 0) > 0 then 'completed' else 'unknown' end) as outcome, \
              coalesce(j.enqueued_at_ms, ev.first_event_at_ms, m.earliest_at_ms) as sort_at_ms, \
              coalesce(m.requested_model, j.requested_model) as requested_model, \
              coalesce(m.reported_model, ev.report_reported_model) as reported_model, \
              coalesce(m.reported_models, case when ev.report_reported_model is not null then jsonb_build_array(ev.report_reported_model) else '[]'::jsonb end) as reported_models, \
              m.attested_model, m.attestation_kind, m.attestation_ref, \
              coalesce(m.msg_mismatch, false) or spawn_cost_model_mismatch(coalesce(m.requested_model, j.requested_model), coalesce(m.reported_model, ev.report_reported_model), m.attested_model) as model_mismatch, \
              coalesce(m.usage_sources, '[]'::jsonb) as usage_sources, coalesce(m.messages, 0) as messages, \
              coalesce(m.unpriced_messages, 0) as unpriced_messages, m.estimated_usd, \
              coalesce(m.input_tokens, 0) as input_tokens, coalesce(m.output_tokens, 0) as output_tokens, \
              coalesce(m.cache_write_tokens, 0) as cache_write_tokens, coalesce(m.cache_read_tokens, 0) as cache_read_tokens, \
              coalesce(m.total_tokens, 0) as total_tokens, coalesce(m.unpriced_tokens, 0) as unpriced_tokens, \
              case when coalesce(m.messages, 0) > 0 and coalesce(m.unpriced_messages, 0) = 0 then 'collected' \
                   when coalesce(m.messages, 0) > 0 then 'collected_unpriced' else 'missing' end as usage_status, \
              case when coalesce(m.messages, 0) > 0 then null \
                   when ev.report_reason is not null then ev.report_reason \
                   when not coalesce(ev.has_obs, false) then 'no_execution' \
                   when not coalesce(ev.source_reading, false) then 'unsupported' \
                   when j.outcome in ('failed', 'cancelled', 'fallback_local') then 'failed' \
                   else 'unknown' end as missing_reason, \
              (coalesce(j.timed_out_possible_charge, false) or coalesce(ev.event_timeout, false)) as timed_out_possible_charge, \
              case when coalesce(m.task_id, j.task_id) is not null then 'task:' || coalesce(k.reissue_of, k.reassign_of, k.continues, coalesce(m.task_id, j.task_id))::text \
                   when j.job_id is not null then 'job:' || j.job_id \
                   else 'exec:' || a.execution_id end as chain_key \
         from all_execs a \
         left join exec_msgs m on m.execution_id = a.execution_id \
         left join jobs j on j.execution_id = a.execution_id \
         left join ev on ev.execution_id = a.execution_id \
         left join mission_tasks k on k.id = coalesce(m.task_id, j.task_id) \
     ), chains as materialized ( \
       select e.chain_key, count(*) as exec_count, max(e.attempts) as max_attempts, \
              bool_or(e.timed_out_possible_charge) as has_timeout, \
              bool_or(e.messages > 0 or db.bill_lines > 0 or e.timed_out_possible_charge) as has_possible_charge, \
              jsonb_agg(e.execution_id order by e.sort_at_ms nulls last, e.execution_id) as chain_execs \
         from exec_base e left join direct_bill_by_exec db on db.execution_id = e.execution_id group by e.chain_key \
     ), exec_allocated as materialized ( \
       select e.*, \
              (ch.has_timeout and ch.has_possible_charge and (ch.exec_count > 1 or ch.max_attempts > 1)) as potential_duplicate_charge, \
              case when ch.has_timeout and ch.has_possible_charge and (ch.exec_count > 1 or ch.max_attempts > 1) then 'timeout_possible_charge_retry' else null end as duplicate_charge_reason, \
              case when ch.has_timeout and ch.has_possible_charge and (ch.exec_count > 1 or ch.max_attempts > 1) then ch.chain_execs else '[]'::jsonb end as duplicate_charge_chain, \
              case when $5::text = 'none' or bt.line_count = 0 or bt.has_missing_fx then null \
                   when db.direct_actual_usd is not null or bt.pool_actual_usd > 0 then \
                     coalesce(db.direct_actual_usd, 0) \
                     + case when bt.pool_actual_usd = 0 then 0 \
                            when $5::text = 'estimated_usd' and we.estimated_usd is not null and we.estimated_usd > 0 and e.estimated_usd is not null \
                              then bt.pool_actual_usd * (e.estimated_usd / we.estimated_usd) \
                            when $5::text = 'tokens' and we.total_tokens > 0 and e.total_tokens > 0 \
                              then bt.pool_actual_usd * (e.total_tokens / we.total_tokens) \
                            else 0 end \
                   else null end as allocated_actual_usd \
         from exec_base e join chains ch on ch.chain_key = e.chain_key \
         left join direct_bill_by_exec db on db.execution_id = e.execution_id \
         cross join bill_totals bt cross join window_est we \
     ), docs as ( \
       select b.source, b.document_id, min(b.currency) as currency, min(b.period_start_ms) as period_start_ms, \
              max(b.period_end_ms) as period_end_ms, max(b.ingested_at_ms) as ingested_at_ms, count(*) as lines, \
              sum(b.amount) as actual_amount, bool_or(b.effective_fx is null) as missing_fx, \
              case when not bool_or(b.effective_fx is null) then sum(b.actual_usd) else null end as actual_usd, \
              (select case when count(*) filter (where m.usd is not null) > 0 then sum(m.usd) else null end \
                 from msgs m where m.at_ms >= min(b.period_start_ms) and m.at_ms < max(b.period_end_ms)) as estimated_usd \
         from bills b group by b.source, b.document_id \
     ), summary_calc as ( \
       select bt.line_count, we.estimated_usd, bt.actual_usd, \
              case when bt.actual_usd is not null and we.estimated_usd is not null then bt.actual_usd - we.estimated_usd else null end as delta_usd, \
              case when bt.actual_usd is not null and we.estimated_usd is not null and we.estimated_usd <> 0 \
                   then round(((bt.actual_usd - we.estimated_usd) / we.estimated_usd) * 100, 4) else null end as delta_pct, \
              case when bt.line_count = 0 then 'unreconciled_no_bill' \
                   when bt.has_missing_fx then 'unreconciled_missing_fx' \
                   when we.estimated_usd is null then 'unreconciled_unpriced' \
                   else 'reconciled' end as status, \
              case when bt.line_count = 0 then jsonb_build_array('no_bill') \
                   when bt.has_missing_fx then bt.missing_fx_reasons \
                   when we.estimated_usd is null then jsonb_build_array('unpriced_usage') \
                   else '[]'::jsonb end as unreconciled_reasons \
         from bill_totals bt cross join window_est we \
     ) \
     select jsonb_build_object( \
       'watermark', (select jsonb_build_object('event_id', event_id, 'as_of_ms', as_of_ms) from wm), \
       'allocation_basis', $5::text, \
       'summary', (select jsonb_build_object( \
           'status', s.status, 'estimated_usd', s.estimated_usd, 'actual_usd', s.actual_usd, \
           'delta_usd', s.delta_usd, 'delta_pct', s.delta_pct, 'unreconciled_reasons', s.unreconciled_reasons, \
           'bill_documents', (select count(*) from docs), \
           'model_mismatches', (select count(*) from exec_allocated where model_mismatch), \
           'attested_executions', (select count(*) from exec_allocated where attested_model is not null), \
           'potential_duplicate_charges', (select count(*) from exec_allocated where potential_duplicate_charge), \
           'auto_reversed', false) from summary_calc s), \
       'documents', coalesce((select jsonb_agg(jsonb_build_object( \
           'source', d.source, 'document_id', d.document_id, 'currency', d.currency, \
           'period_start_ms', d.period_start_ms, 'period_end_ms', d.period_end_ms, \
           'ingested_at_ms', d.ingested_at_ms, 'lines', d.lines, 'actual_amount', d.actual_amount, \
           'actual_usd', d.actual_usd, 'estimated_usd', d.estimated_usd, \
           'delta_usd', case when d.actual_usd is not null and d.estimated_usd is not null then d.actual_usd - d.estimated_usd else null end, \
           'status', case when d.missing_fx then 'unreconciled_missing_fx' when d.estimated_usd is null then 'unreconciled_unpriced' else 'reconciled' end, \
           'unreconciled_reason', case when d.missing_fx then 'missing_fx:' || d.currency when d.estimated_usd is null then 'unpriced_usage' else null end) \
           order by d.period_start_ms desc, d.source, d.document_id) from docs d), '[]'::jsonb), \
       'total', (select count(*) from exec_allocated), \
       'listed', least((select count(*) from exec_allocated), $7::bigint), \
       'truncated', (select count(*) > $7::bigint from exec_allocated), \
       'executions', coalesce((select jsonb_agg(jsonb_build_object( \
           'execution', e.execution_id, 'task_id', e.task_id, 'mission_id', e.mission_id, \
           'agent', e.agent_id, 'attempts', e.attempts, 'outcome', e.outcome, \
           'requested_model', e.requested_model, 'reported_model', e.reported_model, \
           'reported_models', e.reported_models, 'attested_model', e.attested_model, \
           'attestation_kind', e.attestation_kind, 'attestation_ref', e.attestation_ref, \
           'model_mismatch', e.model_mismatch, 'grading_excluded', e.model_mismatch, \
           'usage_sources', e.usage_sources, 'usage_status', e.usage_status, \
           'missing_reason', e.missing_reason, 'estimated_usd', e.estimated_usd, \
           'tokens', jsonb_build_object('input', e.input_tokens, 'output', e.output_tokens, \
               'cache_write', e.cache_write_tokens, 'cache_read', e.cache_read_tokens), \
           'unpriced_tokens', e.unpriced_tokens, 'allocated_actual_usd', e.allocated_actual_usd, \
           'delta_usd', case when e.allocated_actual_usd is not null and e.estimated_usd is not null then e.allocated_actual_usd - e.estimated_usd else null end, \
           'reconciliation_status', (select status from summary_calc), \
           'potential_duplicate_charge', e.potential_duplicate_charge, \
           'duplicate_charge_reason', e.duplicate_charge_reason, \
           'duplicate_charge_chain', e.duplicate_charge_chain, 'auto_reversed', false) \
           order by e.sort_at_ms desc nulls last, e.execution_id) \
         from (select * from exec_allocated order by sort_at_ms desc nulls last, execution_id limit $7::bigint) e), '[]'::jsonb))"
);

fn to_json_arg<T: serde::Serialize + ?Sized>(what: &str, value: &T) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|error| StoreError::Rejected(format!("{what}: {error}")))
}

impl PostgresStore {
    pg_methods! {
        /// Schema of the cost record (`spawn_cost_messages`).
        pub fn cost_record_schema(&self) -> Result<String, StoreError> { query_scalar(COST_RECORD_SCHEMA) }
        /// Backfill unpriced rows using `prices` (`spawn_cost_backfill_unpriced`).
        pub fn cost_backfill_unpriced(&self, prices: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_cost_backfill_unpriced($1)", prices)
        }
        /// Cost breakdown for `[since_ms, until_ms)` optionally filtered to `mission_id`.
        pub fn cost_window_for_mission(&self, since_ms: i64, until_ms: i64, mission_id: Option<i64>) -> Result<Value, StoreError> {
            query_json(WINDOW, &since_ms, &until_ms, &mission_id)
        }
        /// Cost summary for `[since_ms, until_ms)` optionally filtered to `mission_id`.
        pub fn cost_summary_for_mission(&self, since_ms: i64, until_ms: i64, mission_id: Option<i64>) -> Result<Value, StoreError> {
            query_json(SUMMARY, &since_ms, &until_ms, &mission_id)
        }
        /// Batched current+previous scorecard cost summaries across fleet and all missions.
        pub fn cost_scorecard_batch(&self, prev_since_ms: i64, since_ms: i64, until_ms: i64, mission_id: Option<i64>) -> Result<Value, StoreError> {
            query_json(SCORECARD_BATCH, &prev_since_ms, &since_ms, &until_ms, &mission_id)
        }
        /// Per-execution usage coverage for `[since_ms, until_ms)` optionally filtered to `mission_id`.
        pub fn cost_coverage_for_mission(&self, since_ms: i64, until_ms: i64, mission_id: Option<i64>) -> Result<Value, StoreError> {
            query_json(COVERAGE, &since_ms, &until_ms, &COVERAGE_ROWS, &mission_id)
        }
        /// Daily budgets and spend in `[since_ms, until_ms)` optionally filtered to `mission_id`.
        pub fn cost_budgets_for_mission(&self, since_ms: i64, until_ms: i64, mission_id: Option<i64>) -> Result<Value, StoreError> {
            query_json(BUDGETS, &since_ms, &until_ms, &mission_id)
        }
        /// Hourly node-side local token usage buckets and fleet ingest status for
        /// `[floor_hour(since_ms), until_ms)` (includes the full UTC hour containing `since_ms`).
        pub fn cost_node_usage(&self, since_ms: i64, until_ms: i64, now_ms: i64) -> Result<Value, StoreError> {
            query_json(NODE_USAGE, &since_ms, &until_ms, &now_ms)
        }
        /// Owner-only authoritative hourly upsert for reverse-proxy usage buckets.
        pub fn cost_proxy_usage_ingest(&self, node: &str, rows: &Value, prices: &Value) -> Result<Value, StoreError> {
            query_json("select spawn_cost_proxy_usage_ingest($1, $2, $3)", &node, rows, prices)
        }
    }

    /// Fold unfolded `model.usage` events priced by `prices` (`spawn_cost_record`).
    pub fn cost_record(&self, prices: &Value) -> Result<i64, StoreError> {
        Ok(i64::from(self.query_scalar::<i32>(
            "select spawn_cost_record($1)",
            &[prices],
        )?))
    }

    /// Cost summary (`total`, `landed`, `usd_per_landing`) for `[since_ms, until_ms)`.
    pub fn cost_summary(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_summary_for_mission(since_ms, until_ms, None)
    }

    /// Cost trend in `step_ms` buckets over `[since_ms, until_ms)`, optionally filtered to `mission_id`.
    pub fn cost_trend_for_mission(
        &self,
        since_ms: i64,
        until_ms: i64,
        step_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        if step_ms < 1 || until_ms <= since_ms {
            return Ok(Value::Array(Vec::new()));
        }
        self.query_json(TREND, &[&since_ms, &until_ms, &step_ms, &mission_id])
    }

    /// Token volume and spend trend in `step_ms` buckets over `[since_ms, until_ms)`.
    pub fn token_trend(
        &self,
        since_ms: i64,
        until_ms: i64,
        step_ms: i64,
    ) -> Result<Value, StoreError> {
        if step_ms < 1 || until_ms <= since_ms {
            return Ok(Value::Array(Vec::new()));
        }
        self.query_json(TOKEN_TREND, &[&since_ms, &until_ms, &step_ms])
    }

    /// Missions with daily budgets and spend in `[since_ms, until_ms)`.
    pub fn cost_budgets(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_budgets_for_mission(since_ms, until_ms, None)
    }

    /// Count archived messages priced by `prices` (`spawn_cost_archive_record`).
    pub fn cost_archive_record(
        &self,
        prices: &Value,
        messages: &[ArchivedMessage],
    ) -> Result<ArchiveCounted, StoreError> {
        let messages = to_json_arg("the messages", messages)?;
        let answer = self.query_json(
            "select spawn_cost_archive_record($1, $2)",
            &[prices, &messages],
        )?;
        let count = |name: &str| answer[name].as_i64().unwrap_or_default();
        Ok(ArchiveCounted {
            counted: count("counted"),
            unplaced: count("unplaced"),
        })
    }

    /// Archive marks and execution presence for `agents` in two statements.
    pub fn cost_archive_state(&self, agents: &[String]) -> Result<ArchiveState, StoreError> {
        let mut state = ArchiveState::default();
        if agents.is_empty() {
            return Ok(state);
        }
        for row in self.query(
            "select agent_id, file, length, modified_ms from spawn_cost_archive_files
              where agent_id = any($1) order by agent_id, file",
            &[&agents],
        )? {
            state
                .marks
                .entry(row.get(0))
                .or_default()
                .push(ArchiveFile {
                    file: row.get(1),
                    length: row.get(2),
                    modified_ms: row.get(3),
                });
        }
        for row in self.query(
            "select a.agent_id from unnest($1::text[]) as a(agent_id)
              where exists (select 1 from spawn_events s
                             where s.agent_id = a.agent_id
                               and s.event_name = 'execution.started'
                               and s.execution_id is not null)",
            &[&agents],
        )? {
            state.executed.insert(row.get(0));
        }
        Ok(state)
    }

    /// Replace `agent`'s counted archive file marks.
    pub fn cost_archive_mark(&self, agent: &str, files: &[ArchiveFile]) -> Result<(), StoreError> {
        let files = to_json_arg("the files", files)?;
        self.in_cost_write_tx(|tx| {
            tx.execute(
                "with given as (
                     select x.* from jsonb_to_recordset($2::jsonb)
                         as x(file text, length bigint, modified_ms bigint)
                 ), gone as (
                     delete from spawn_cost_archive_files f
                      where f.agent_id = $1 and f.file not in (select file from given)
                 )
                 insert into spawn_cost_archive_files as f
                     (agent_id, file, length, modified_ms, counted_at_ms)
                 select $1, g.file, g.length, g.modified_ms, spawn_now_ms() from given g
                 on conflict (agent_id, file) do update
                     set length = excluded.length, modified_ms = excluded.modified_ms,
                         counted_at_ms = excluded.counted_at_ms",
                &[&agent, &files],
            )
            .map_err(|e| crate::backend(&e))?;
            Ok(((), false))
        })
    }

    /// Read-only `REPEATABLE READ` bill-reconciliation and attestation view over `[since_ms, until_ms)`.
    pub fn cost_reconciliation(
        &self,
        since_ms: i64,
        until_ms: i64,
        query: &ReconciliationQuery,
    ) -> Result<Value, StoreError> {
        let basis = query.allocation.as_str();
        let limit = query.limit.clamp(1, 500);
        self.in_ro_tx(|tx| {
            let row = tx
                .query_one(
                    RECONCILIATION,
                    &[
                        &since_ms,
                        &until_ms,
                        &query.watermark_event_id,
                        &query.watermark_ms,
                        &basis,
                        &query.task_id,
                        &limit,
                        &query.mission_id,
                    ],
                )
                .map_err(|error| crate::backend(&error))?;
            Ok(row.get(0))
        })
    }

    fn in_cost_write_tx<T>(
        &self,
        f: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<(T, bool), StoreError>,
    ) -> Result<T, StoreError> {
        self.in_tx(|tx| {
            tx.batch_execute(
                "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
            )
            .map_err(|e| crate::backend(&e))?;
            let (out, notify) = f(tx)?;
            if notify {
                tx.execute(
                    "select pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text
                       from pg_class c where c.oid = 'spawn_cost_messages'::regclass))",
                    &[],
                )
                .map_err(|e| crate::backend(&e))?;
            }
            Ok(out)
        })
    }

    /// Attach a verified provider attestation to a cost message.
    pub fn cost_attest_verified(&self, verified: &VerifiedAttestation) -> Result<bool, StoreError> {
        let kind = verified.kind().as_str();
        self.in_cost_write_tx(|tx| {
            let updated = tx
                .execute(
                    "update spawn_cost_messages
                        set attested_model = btrim($3), attestation_kind = $4,
                            attestation_ref = btrim($5)
                      where usage_source = btrim($1) and message_id = btrim($2)",
                    &[
                        &verified.usage_source(),
                        &verified.message_id(),
                        &verified.attested_model(),
                        &kind,
                        &verified.attestation_ref(),
                    ],
                )
                .map_err(|e| crate::backend(&e))?;
            Ok((updated > 0, updated > 0))
        })
    }

    /// Idempotently import sanitized provider bill lines and bill-sourced attestations.
    pub fn cost_bill_import(&self, lines: &[BillLine]) -> Result<BillImportResult, StoreError> {
        if lines.is_empty() {
            return Ok(BillImportResult::default());
        }
        let payload = to_json_arg("bill lines", lines)?;
        let total = i64::try_from(lines.len()).unwrap_or(i64::MAX);
        self.in_cost_write_tx(|tx| {
            let row = tx
                .query_one(
                    "with parsed as (
                         select btrim(x.source) as source, btrim(x.document_id) as document_id,
                                coalesce(nullif(btrim(x.line_key), ''), '_total') as line_key,
                                upper(btrim(x.currency)) as currency, x.amount::numeric as amount,
                                case when nullif(btrim(x.fx_rate_to_usd), '') is not null
                                     then (btrim(x.fx_rate_to_usd))::numeric end as fx_rate_to_usd,
                                x.period_start_ms, x.period_end_ms,
                                coalesce(x.ingested_at_ms, spawn_now_ms()) as ingested_at_ms,
                                nullif(btrim(x.model), '') as model,
                                nullif(btrim(x.usage_source), '') as usage_source,
                                nullif(btrim(x.message_id), '') as message_id,
                                nullif(btrim(x.execution_id), '') as execution_id,
                                nullif(btrim(x.account), '') as account
                           from jsonb_to_recordset($1::jsonb)
                                as x(source text, document_id text, line_key text, currency text,
                                     amount text, fx_rate_to_usd text, period_start_ms bigint,
                                     period_end_ms bigint, ingested_at_ms bigint, model text,
                                     usage_source text, message_id text, execution_id text, account text)
                     ), inserted as (
                         insert into spawn_cost_bills
                             (source, document_id, line_key, currency, amount, fx_rate_to_usd,
                              period_start_ms, period_end_ms, ingested_at_ms, model,
                              usage_source, message_id, execution_id, account)
                         select source, document_id, line_key, currency, amount, fx_rate_to_usd,
                                period_start_ms, period_end_ms, ingested_at_ms, model,
                                usage_source, message_id, execution_id, account
                           from parsed
                         on conflict (source, document_id, line_key) do nothing
                         returning source, document_id, line_key, model, usage_source, message_id
                     ), attested as (
                         update spawn_cost_messages c
                            set attested_model = i.model, attestation_kind = 'bill',
                                attestation_ref = i.source || ':' || i.document_id || ':' || i.line_key
                           from inserted i
                          where i.message_id is not null and i.model is not null
                            and c.message_id = i.message_id
                            and (i.usage_source is null or c.usage_source = i.usage_source)
                            and (c.attestation_kind is null or c.attestation_kind = 'bill')
                         returning 1
                     )
                     select (select count(*) from inserted)::bigint,
                            (select count(*) from attested)::bigint",
                    &[&payload],
                )
                .map_err(|e| crate::backend(&e))?;
            let (inserted, attested): (i64, i64) = (row.get(0), row.get(1));
            Ok((
                BillImportResult {
                    inserted,
                    skipped_duplicate: total.saturating_sub(inserted),
                    attested,
                },
                inserted > 0 || attested > 0,
            ))
        })
    }

    /// Roll back an imported provider bill document and its bill-sourced attestations.
    pub fn cost_bill_rollback(
        &self,
        source: &str,
        document_id: &str,
    ) -> Result<BillRollbackResult, StoreError> {
        let (src, doc) = (source.trim(), document_id.trim());
        if src.is_empty() || doc.is_empty() {
            return Err(StoreError::Rejected(
                "source and document_id must be non-blank".into(),
            ));
        }
        self.in_cost_write_tx(|tx| {
            let deleted = tx
                .execute(
                    "delete from spawn_cost_bills where source = $1 and document_id = $2",
                    &[&src, &doc],
                )
                .map_err(|e| crate::backend(&e))?;
            let prefix = format!("{src}:{doc}:");
            let cleared = tx
                .execute(
                    "update spawn_cost_messages
                        set attested_model = null, attestation_kind = null, attestation_ref = null
                      where attestation_kind = 'bill'
                        and left(coalesce(attestation_ref, ''), length($1)) = $1",
                    &[&prefix],
                )
                .map_err(|e| crate::backend(&e))?;
            Ok((
                BillRollbackResult {
                    deleted: i64::try_from(deleted).unwrap_or(i64::MAX),
                    cleared_attestations: i64::try_from(cleared).unwrap_or(i64::MAX),
                },
                deleted > 0 || cleared > 0,
            ))
        })
    }

    /// Record or update an FX rate to USD.
    pub fn cost_fx_set(
        &self,
        currency: &str,
        effective_ms: i64,
        rate_to_usd: &str,
        source: &str,
        ingested_at_ms: Option<i64>,
    ) -> Result<bool, StoreError> {
        let cur = currency.trim().to_ascii_uppercase();
        let src = source.trim();
        if cur.len() != 3 || !cur.bytes().all(|b| b.is_ascii_uppercase()) || src.is_empty() {
            return Err(StoreError::Rejected("invalid fx rate arguments".into()));
        }
        self.in_cost_write_tx(|tx| {
            tx.execute(
                "insert into spawn_cost_fx_rates
                     (currency, effective_ms, rate_to_usd, source, ingested_at_ms)
                 values ($1, $2, ($3::text)::numeric, $4, coalesce($5, spawn_now_ms()))
                 on conflict (currency, effective_ms) do update
                    set rate_to_usd = excluded.rate_to_usd, source = excluded.source,
                        ingested_at_ms = excluded.ingested_at_ms",
                &[&cur, &effective_ms, &rate_to_usd, &src, &ingested_at_ms],
            )
            .map_err(|e| crate::backend(&e))?;
            Ok((true, true))
        })
    }
}

/// Snapshot watermark pinning fixed-watermark cost reconciliation reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CostWatermark {
    /// Highest `spawn_events.id` included in the watermark.
    pub event_id: i64,
    /// Upper timestamp bound in Unix epoch milliseconds.
    pub as_of_ms: i64,
}

/// Filter and watermark options for [`PostgresStore::cost_reconciliation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconciliationQuery {
    /// Optional fixed `spawn_events.id` upper bound.
    pub watermark_event_id: Option<i64>,
    /// Optional fixed timestamp upper bound (ms).
    pub watermark_ms: Option<i64>,
    /// Reversible derived bill-allocation strategy.
    pub allocation: AllocationBasis,
    /// Optional task filter.
    pub task_id: Option<i64>,
    /// Optional mission filter.
    pub mission_id: Option<i64>,
    /// Maximum execution rows returned (clamped to `1..=500`).
    pub limit: i64,
}

impl Default for ReconciliationQuery {
    fn default() -> Self {
        Self {
            watermark_event_id: None,
            watermark_ms: None,
            allocation: AllocationBasis::EstimatedUsd {},
            task_id: None,
            mission_id: None,
            limit: 500,
        }
    }
}

/// Counts returned by [`PostgresStore::cost_bill_import`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct BillImportResult {
    /// Newly inserted bill lines.
    pub inserted: i64,
    /// Existing duplicate lines skipped.
    pub skipped_duplicate: i64,
    /// Cost messages attested via bill model match.
    pub attested: i64,
}

/// Counts returned by [`PostgresStore::cost_bill_rollback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct BillRollbackResult {
    /// Deleted bill lines.
    pub deleted: i64,
    /// Cost messages whose bill-sourced attestation was cleared.
    pub cleared_attestations: i64,
}

/// Folded assistant message from the transcript archive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArchivedMessage {
    /// Agent id owning the archived transcript.
    pub agent_id: String,
    /// Provider message identifier.
    pub message_id: String,
    /// Reported model name.
    pub model: String,
    /// Earliest message timestamp (ms).
    pub at_ms: i64,
    /// Input token count.
    pub input: i64,
    /// Output token count.
    pub output: i64,
    /// Prompt-cache creation token count.
    pub cache_write: i64,
    /// Prompt-cache read token count.
    pub cache_read: i64,
}

/// Counts returned by [`PostgresStore::cost_archive_record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArchiveCounted {
    /// Archived messages inserted or updated.
    pub counted: i64,
    /// Archived messages skipped with no matching execution.
    pub unplaced: i64,
}

/// Archive marks and execution presence returned by [`PostgresStore::cost_archive_state`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchiveState {
    /// Marked archive files per agent.
    pub marks: BTreeMap<String, Vec<ArchiveFile>>,
    /// Agents with at least one `execution.started` record.
    pub executed: BTreeSet<String>,
}

/// Counted transcript archive file metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArchiveFile {
    /// Relative archive path (`<agent>/<file>`).
    pub file: String,
    /// File length in bytes.
    pub length: i64,
    /// File modification timestamp (ms).
    pub modified_ms: i64,
}
