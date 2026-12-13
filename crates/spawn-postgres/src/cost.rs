//! What the fleet's model calls cost (objective 041): the loop's cost step
//! folds the Bridge's `model.usage` events into `spawn_cost_messages`,
//! priced when recorded (`spawn_cost_record`, owner only); `/api/cost` reads
//! the totals of a window, and the alerts step each budgeted mission's spend
//! of the UTC day. Every sum is the database's (`numeric`): exact, never
//! rounded to cents.

use std::collections::{BTreeMap, BTreeSet};

use postgres::IsolationLevel;
use serde_json::Value;
use spawn_core::cost_reconcile::{AllocationBasis, BillLine, VerifiedAttestation};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// The messages timed in `[$1, $2)`, summed by model, mission, task, agent
/// and execution (an execution with its models), and `counted_since_ms`:
/// the time of the earliest message the record holds (null: none). `usd` is the sum of the
/// priced messages' costs, 0 for an entry with only unpriced ones (`null`
/// for a model that is priced nowhere in the window); `unpriced_tokens` the
/// four counts of the messages with no price (on every row: a model's, an
/// execution's models' too, 0 when all of them are priced). Most costly
/// first.
///
/// `landed` (objective 060): the tasks that landed or were accepted in the
/// window, as the scorecard counts a landing (`spawn_task_spans`: an
/// assignment closed by `task.landed`, or by an accepting review on a
/// mission without a gate then), each task once however often it was sent
/// back or assigned again; `usd_per_landing` the window's priced dollars
/// over them (null: none landed). Each mission's row carries its own, from
/// its tasks and its dollars.
const WINDOW: &str = r"
with m as materialized (
  select c.*, c.input_tokens::numeric + c.output_tokens::numeric
              + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric as total
    from spawn_cost_messages c
   where c.at_ms >= $1 and c.at_ms < $2
     and ($3::bigint is null or c.mission_id = $3::bigint)
), landings as materialized (
  select s.mission_id, count(distinct s.task_id) as landed
    from spawn_task_spans s
   where s.outcome in ('landed', 'accepted')
     and s.closed_at_ms >= $1 and s.closed_at_ms < $2
     and ($3::bigint is null or s.mission_id = $3::bigint)
   group by s.mission_id
), by_execution_model as (
  select execution_id, model, sum(usd) as usd,
         jsonb_build_object('input', sum(input_tokens), 'output', sum(output_tokens),
                            'cache_write', sum(cache_write_tokens),
                            'cache_read', sum(cache_read_tokens)) as tokens,
         coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
    from m group by execution_id, model
), execution_models as (
  -- Each execution's models, grouped once and joined below (P30: a
  -- subquery per execution re-read by_execution_model for each of them).
  select execution_id,
         jsonb_agg(jsonb_build_object('model', model, 'usd', usd, 'tokens', tokens,
                                      'unpriced_tokens', unpriced_tokens)
                   order by usd desc nulls last, model) as models
    from by_execution_model group by execution_id
)
select jsonb_build_object(
  'total', (select jsonb_build_object(
              'usd', coalesce(sum(usd), 0),
              'tokens', jsonb_build_object(
                  'input', coalesce(sum(input_tokens), 0),
                  'output', coalesce(sum(output_tokens), 0),
                  'cache_write', coalesce(sum(cache_write_tokens), 0),
                  'cache_read', coalesce(sum(cache_read_tokens), 0)),
              'unpriced_tokens', coalesce(sum(total) filter (where usd is null), 0))
              from m),
  'models', coalesce((select jsonb_agg(jsonb_build_object(
                'model', model, 'usd', usd, 'tokens', tokens,
                'unpriced_tokens', unpriced_tokens)
                order by usd desc nulls last, model)
              from (select model, sum(usd) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m group by model) g), '[]'::jsonb),
  'landed', (select coalesce(sum(landed), 0) from landings),
  'usd_per_landing', (select coalesce(sum(m.usd), 0)
                             / nullif((select sum(landed) from landings), 0)
                        from m),
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
                'mission', g.mission_id, 'usd', g.usd, 'tokens', g.tokens,
                'unpriced_tokens', g.unpriced_tokens,
                'landed', coalesce(l.landed, 0),
                'usd_per_landing', g.usd / nullif(l.landed, 0))
                order by g.usd desc, g.unpriced_tokens desc, g.mission_id)
              from (select mission_id, coalesce(sum(usd), 0) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m where mission_id is not null group by mission_id) g
              left join landings l on l.mission_id = g.mission_id), '[]'::jsonb),
  'tasks', coalesce((select jsonb_agg(jsonb_build_object(
                'task', task_id, 'mission', mission_id, 'usd', usd, 'tokens', tokens,
                'unpriced_tokens', unpriced_tokens)
                order by usd desc, unpriced_tokens desc, task_id)
              from (select task_id, max(mission_id) as mission_id, coalesce(sum(usd), 0) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m where task_id is not null group by task_id) g), '[]'::jsonb),
  'agents', coalesce((select jsonb_agg(jsonb_build_object(
                'agent', agent_id, 'usd', usd, 'tokens', tokens,
                'unpriced_tokens', unpriced_tokens)
                order by usd desc, unpriced_tokens desc, agent_id)
              from (select agent_id, coalesce(sum(usd), 0) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m group by agent_id) g), '[]'::jsonb),
  'executions', coalesce((select jsonb_agg(jsonb_build_object(
                'execution', g.execution_id, 'agent', g.agent_id, 'task', g.task_id,
                'usd', g.usd, 'tokens', g.tokens, 'unpriced_tokens', g.unpriced_tokens,
                'models', coalesce(e.models, '[]'::jsonb))
                order by g.usd desc, g.unpriced_tokens desc, g.execution_id)
              from (select execution_id, max(agent_id) as agent_id,
                           (array_agg(task_id order by at_ms desc, message_id))[1] as task_id,
                           coalesce(sum(usd), 0) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m group by execution_id) g
              left join execution_models e on e.execution_id = g.execution_id), '[]'::jsonb),
  'counted_since_ms', (select min(at_ms) from spawn_cost_messages))";

/// [`WINDOW`]'s `total`, `landed` and `usd_per_landing` alone, by the same
/// sums, for a reader that needs no breakdown (the Core lines card's
/// performance line): [`WINDOW`]'s executions with their models run a
/// per-model subquery for each execution, about 0.55 s of its 0.68 s on the
/// live record of 2026-11-12 (258 executions in 7 days), none of it here.
const SUMMARY: &str = r"
with m as materialized (
  select c.usd, c.input_tokens, c.output_tokens, c.cache_write_tokens, c.cache_read_tokens,
         c.input_tokens::numeric + c.output_tokens::numeric
              + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric as total
    from spawn_cost_messages c
   where c.at_ms >= $1 and c.at_ms < $2
     and ($3::bigint is null or c.mission_id = $3::bigint)
), landings as materialized (
  select s.mission_id, count(distinct s.task_id) as landed
    from spawn_task_spans s
   where s.outcome in ('landed', 'accepted')
     and s.closed_at_ms >= $1 and s.closed_at_ms < $2
     and ($3::bigint is null or s.mission_id = $3::bigint)
   group by s.mission_id
)
select jsonb_build_object(
  'total', (select jsonb_build_object(
              'usd', coalesce(sum(usd), 0),
              'tokens', jsonb_build_object(
                  'input', coalesce(sum(input_tokens), 0),
                  'output', coalesce(sum(output_tokens), 0),
                  'cache_write', coalesce(sum(cache_write_tokens), 0),
                  'cache_read', coalesce(sum(cache_read_tokens), 0)),
              'unpriced_tokens', coalesce(sum(total) filter (where usd is null), 0))
              from m),
  'landed', (select coalesce(sum(landed), 0) from landings),
  'usd_per_landing', (select coalesce(sum(m.usd), 0)
                             / nullif((select sum(landed) from landings), 0)
                        from m))";

/// What each remote agent job of `[$1, $2)` -- the executions the fleet
/// dispatched, by the time each finished -- has usage for (GitHub #728). The
/// denominator is every `agent` job of `spawn_remote_jobs` that finished in
/// the window, whatever its outcome and whether or not its terminal ever
/// pushed an event: a job with no execution record is still a row.
///
/// Each row joins the job's execution (`exec_<job_id>`, AR-5C) to
/// `spawn_cost_messages`, the very rows `/api/cost` totals: a message is
/// still recorded once whatever repeats it and keeps the execution that
/// first held it, so this read only classifies, it never writes. `coverage`
/// is `collected` (usage recorded, every message priced), `collected_unpriced`
/// (usage recorded, some message on a model no price names), `not_provided`
/// (no usage) or `collection_failed` (no usage and the run failed, was
/// cancelled, or fell back to run locally).
///
/// A missing row says why: `no_execution` (the job's terminal pushed nothing,
/// so no execution exists), `unsupported` (its observation never reached a
/// native session, or it recorded usage events but no folded message, so the
/// source cannot supply counts), `failed` (the source could read it but the
/// run failed) or `unknown` (the node could read the native session and
/// completed, yet sent no usage -- the reason a node newer than #731 would
/// name). A late usage fold changes only its execution's row. Reading the
/// same window twice over unchanged rows answers identically: this query is
/// read-only and ordered deterministically.
///
/// `queued_at_ms` is when the job was enqueued (a remote execution records
/// no start event); `requested_model` is the grant's `inputs.model` and
/// `reported_models` the
/// models the usage named; `model_mismatch` is true when a reported model
/// differs from the requested one (null when no model was requested). The
/// price table's `estimate_usd` is the sum of the priced messages (null when
/// there are none; an all-unpriced row keeps its `unpriced_tokens` and never
/// reads as $0). No provider receipt is read, so the actual amount paid is
/// unknown, never zero: the page says so instead of showing a figure.
///
/// At most `$3` rows are listed, the latest first; the summary counts every
/// job in the window (`truncated` when the list stops short), so a large
/// window never bloats the answer.
const COVERAGE: &str = r"
with jobs as materialized (
  select 'exec_' || j.job_id as execution,
         j.job_id as job,
         coalesce(n.name, j.node_id) as node,
         n.beat ->> 'node_version' as node_version,
         nullif(j.spec #>> '{inputs,engine}', '') as engine,
         nullif(j.spec #>> '{inputs,model}', '') as requested_model,
         j.task_id, j.mission_id, j.attempts,
         j.enqueued_at_ms as queued_at_ms,
         j.finished_at_ms as ended_at_ms,
         case
           when j.state = 'cancelled' then 'cancelled'
           when j.state = 'fallback_local' then 'fallback_local'
           when j.state = 'dead_letter' then 'failed'
           when j.state = 'completed' and coalesce(j.exit_code, 0) = 0 then 'completed'
           when j.state = 'completed' then 'failed'
           else j.state
         end as outcome
    from spawn_remote_jobs j
    left join spawn_node_state n on n.node_id = j.node_id
   where j.kind = 'agent'
     and j.finished_at_ms >= $1 and j.finished_at_ms < $2
     and ($4::bigint is null or j.mission_id = $4::bigint)
), usage as materialized (
  -- Every message of an execution, whenever its at_ms falls: a late fold
  -- still belongs to the execution it was first placed under.
  select c.execution_id,
         count(*) as messages,
         count(*) filter (where c.usd is null) as unpriced_messages,
         coalesce(sum(c.usd), 0) as usd,
         coalesce(sum(c.input_tokens), 0) as input_tokens,
         coalesce(sum(c.output_tokens), 0) as output_tokens,
         coalesce(sum(c.cache_write_tokens), 0) as cache_write_tokens,
         coalesce(sum(c.cache_read_tokens), 0) as cache_read_tokens,
         coalesce(sum((c.input_tokens + c.output_tokens + c.cache_write_tokens
                       + c.cache_read_tokens)::numeric) filter (where c.usd is null), 0)
           as unpriced_tokens,
         coalesce(jsonb_agg(distinct c.model order by c.model), '[]'::jsonb) as reported_models
    from spawn_cost_messages c
   where c.execution_id in (select execution from jobs)
   group by c.execution_id
), observed as materialized (
  -- The node's own evidence: any event means the execution exists; a
  -- session-enriched observation (or an already recorded usage event)
  -- means its source could read the native session.
  select e.execution_id,
         bool_or(e.event_name = 'model.usage'
                 or (e.event_name = 'agent.observed'
                     and e.kind -> 'detail' ->> 'fidelity' = 'session_enriched'))
           as source_reading
    from spawn_events e
   where e.execution_id in (select execution from jobs)
     and e.event_name in ('agent.observed', 'model.usage')
   group by e.execution_id
), rows as (
  select g.*,
         coalesce(u.messages, 0) as messages,
         coalesce(u.unpriced_messages, 0) as unpriced_messages,
         u.usd,
         coalesce(u.input_tokens, 0) as input_tokens,
         coalesce(u.output_tokens, 0) as output_tokens,
         coalesce(u.cache_write_tokens, 0) as cache_write_tokens,
         coalesce(u.cache_read_tokens, 0) as cache_read_tokens,
         coalesce(u.unpriced_tokens, 0) as unpriced_tokens,
         coalesce(u.reported_models, '[]'::jsonb) as reported_models,
         o.execution_id is not null as has_events,
         coalesce(o.source_reading, false) as source_reading,
         case
           when coalesce(u.messages, 0) > 0 then null
           when o.execution_id is null then 'no_execution'
           when not coalesce(o.source_reading, false) then 'unsupported'
           when g.outcome in ('failed', 'cancelled', 'fallback_local') then 'failed'
           else 'unknown'
         end as reason
    from jobs g
    left join usage u on u.execution_id = g.execution
    left join observed o on o.execution_id = g.execution
), classified as (
  select r.*,
         case
           when r.messages > 0 and r.unpriced_messages = 0 then 'collected'
           when r.messages > 0 then 'collected_unpriced'
           when r.reason = 'failed' then 'collection_failed'
           else 'not_provided'
         end as coverage,
         case when r.requested_model is null then null
              else exists (select 1 from jsonb_array_elements_text(r.reported_models) as m
                            where spawn_cost_model_mismatch(r.requested_model, m, null)) end as model_mismatch
    from rows r
)
select jsonb_build_object(
  'total', (select count(*) from classified),
  'collected', (select count(*) from classified where coverage = 'collected'),
  'collected_unpriced',
    (select count(*) from classified where coverage = 'collected_unpriced'),
  'not_provided', (select count(*) from classified where coverage = 'not_provided'),
  'collection_failed',
    (select count(*) from classified where coverage = 'collection_failed'),
  'with_usage', (select count(*) from classified where messages > 0),
  'missing', (select count(*) from classified where messages = 0),
  'unpriced', (select count(*) from classified where unpriced_messages > 0),
  'model_mismatch', (select count(*) from classified where model_mismatch),
  'retried', (select count(*) from classified where attempts > 1),
  'reasons', jsonb_build_object(
      'unsupported', (select count(*) from classified where reason = 'unsupported'),
      'unknown', (select count(*) from classified where reason = 'unknown'),
      'no_execution', (select count(*) from classified where reason = 'no_execution'),
      'failed', (select count(*) from classified where reason = 'failed')),
  'outcomes', jsonb_build_object(
      'completed', (select count(*) from classified where outcome = 'completed'),
      'failed', (select count(*) from classified where outcome = 'failed'),
      'cancelled', (select count(*) from classified where outcome = 'cancelled'),
      'fallback_local',
        (select count(*) from classified where outcome = 'fallback_local')),
  'listed', (select count(*) from (select 1 from classified limit $3) l),
  'truncated', (select count(*) from classified) > $3,
  'executions', coalesce((select jsonb_agg(jsonb_build_object(
        'execution', c.execution, 'job', c.job, 'node', c.node,
        'node_version', c.node_version, 'engine', c.engine,
        'requested_model', c.requested_model, 'reported_models', c.reported_models,
        'model_mismatch', c.model_mismatch,
        'task', c.task_id, 'mission', c.mission_id,
        'queued_at_ms', c.queued_at_ms, 'ended_at_ms', c.ended_at_ms,
        'outcome', c.outcome, 'attempts', c.attempts,
        'has_execution', c.has_events,
        'coverage', c.coverage, 'reason', c.reason,
        'messages', c.messages,
        'tokens', jsonb_build_object(
            'input', c.input_tokens, 'output', c.output_tokens,
            'cache_write', c.cache_write_tokens, 'cache_read', c.cache_read_tokens),
        'unpriced_tokens', c.unpriced_tokens,
        'estimate_usd', case when c.messages > 0 then coalesce(c.usd, 0) end)
        order by c.ended_at_ms desc, c.execution desc)
      from (select * from classified order by ended_at_ms desc, execution desc limit $3) c),
    '[]'::jsonb))";

/// [`COVERAGE`]'s most rows: a window with more executions is summarised,
/// not listed past this many.
const COVERAGE_ROWS: i64 = 500;

/// The messages timed in `[$1, $2)` in steps of `$3` ms from `$1`, oldest
/// first (GitHub #64, the cost page's trend): each step's `since_ms`, its
/// priced dollars `usd` (0 for a step with none) and its `unpriced_tokens`
/// (the four counts of its messages with no price). A step with no message
/// is there, with zeros; the last step ends at `$2`, so it may be shorter.
const TREND: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'since_ms', $1::bigint + s.i * $3::bigint,
         'usd', coalesce(b.usd, 0),
         'unpriced_tokens', coalesce(b.unpriced_tokens, 0))
         order by s.i), '[]'::jsonb)
  from generate_series(0::bigint, ($2::bigint - $1::bigint - 1) / $3::bigint) as s(i)
  left join (select (c.at_ms - $1::bigint) / $3::bigint as i,
                    coalesce(sum(c.usd), 0) as usd,
                    coalesce(sum(c.input_tokens::numeric + c.output_tokens::numeric
                                 + c.cache_write_tokens::numeric
                                 + c.cache_read_tokens::numeric) filter (where c.usd is null), 0)
                      as unpriced_tokens
               from spawn_cost_messages c
              where c.at_ms >= $1::bigint and c.at_ms < $2::bigint
                and ($4::bigint is null or c.mission_id = $4::bigint)
              group by 1) b on b.i = s.i";

/// Total token volume + dollar cost timed in `[$1, $2)` in steps of `$3` ms,
/// oldest first, for `/api/hardware` aligned token curves.
const TOKEN_TREND: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'since_ms', $1::bigint + s.i * $3::bigint,
         'tokens', coalesce(b.tokens, 0),
         'input_tokens', coalesce(b.input_tokens, 0),
         'output_tokens', coalesce(b.output_tokens, 0),
         'cache_write_tokens', coalesce(b.cache_write_tokens, 0),
         'cache_read_tokens', coalesce(b.cache_read_tokens, 0),
         'usd', coalesce(b.usd, 0))
         order by s.i), '[]'::jsonb)
  from generate_series(0::bigint, ($2::bigint - $1::bigint - 1) / $3::bigint) as s(i)
  left join (select (c.at_ms - $1::bigint) / $3::bigint as i,
                    coalesce(sum(c.input_tokens), 0) as input_tokens,
                    coalesce(sum(c.output_tokens), 0) as output_tokens,
                    coalesce(sum(c.cache_write_tokens), 0) as cache_write_tokens,
                    coalesce(sum(c.cache_read_tokens), 0) as cache_read_tokens,
                    coalesce(sum(c.input_tokens::numeric + c.output_tokens::numeric
                                 + c.cache_write_tokens::numeric
                                 + c.cache_read_tokens::numeric), 0) as tokens,
                    coalesce(sum(c.usd), 0) as usd
               from spawn_cost_messages c
              where c.at_ms >= $1::bigint and c.at_ms < $2::bigint
              group by 1) b on b.i = s.i";

/// The other Claude Code sessions' messages timed in `[$1, $2)` (cost
/// coverage; `spawn_cost_session_messages`, apart from the engines'
/// record): `total` (`usd`, `tokens`, `unpriced_tokens`, as [`WINDOW`]'s),
/// `rows` one per project directory, most costly first, and
/// `counted_since_ms`, the earliest message the sessions' record holds
/// (null: none yet).
const SESSIONS: &str = r"
with m as materialized (
  select c.project, c.usd, c.input_tokens, c.output_tokens, c.cache_write_tokens,
         c.cache_read_tokens,
         c.input_tokens::numeric + c.output_tokens::numeric
           + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric as total
    from spawn_cost_session_messages c
   where c.at_ms >= $1 and c.at_ms < $2
)
select jsonb_build_object(
  'total', (select jsonb_build_object(
              'usd', coalesce(sum(usd), 0),
              'tokens', jsonb_build_object(
                  'input', coalesce(sum(input_tokens), 0),
                  'output', coalesce(sum(output_tokens), 0),
                  'cache_write', coalesce(sum(cache_write_tokens), 0),
                  'cache_read', coalesce(sum(cache_read_tokens), 0)),
              'unpriced_tokens', coalesce(sum(total) filter (where usd is null), 0))
              from m),
  'rows', coalesce((select jsonb_agg(jsonb_build_object(
                'project', project, 'usd', usd, 'tokens', tokens,
                'unpriced_tokens', unpriced_tokens)
                order by usd desc, unpriced_tokens desc, project)
              from (select project, coalesce(sum(usd), 0) as usd,
                           jsonb_build_object('input', sum(input_tokens),
                                              'output', sum(output_tokens),
                                              'cache_write', sum(cache_write_tokens),
                                              'cache_read', sum(cache_read_tokens)) as tokens,
                           coalesce(sum(total) filter (where usd is null), 0) as unpriced_tokens
                      from m group by project) g), '[]'::jsonb),
  'counted_since_ms', (select min(at_ms) from spawn_cost_session_messages))";

/// Every mission with a daily budget (`budget.daily_usd`) and its cost of
/// the messages timed in `[$1, $2)` (the UTC day so far).
const BUDGETS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'mission', m.id,
         'budget_usd', m.budget -> 'daily_usd',
         'spent_usd', coalesce((select sum(c.usd) from spawn_cost_messages c
                                 where c.mission_id = m.id
                                   and c.at_ms >= $1 and c.at_ms < $2), 0))
         order by m.id), '[]'::jsonb)
  from mission_missions m
 where jsonb_typeof(m.budget -> 'daily_usd') = 'number'
   and ($3::bigint is null or m.id = $3::bigint)";

/// The schema of the cost record this connection reads, as a fold that
/// changed it names it on `spawn_cost` (`spawn_cost_record`).
const COST_RECORD_SCHEMA: &str = "select c.relnamespace::regnamespace::text from pg_class c
 where c.oid = 'spawn_cost_messages'::regclass";

/// Derived model-attestation, bill-reconciliation, reversible allocation, and
/// attempt-chain duplicate-charge view over `spawn_cost_messages`,
/// `spawn_cost_bills`, `spawn_cost_fx_rates`, `spawn_remote_jobs`, and
/// `spawn_events` (GitHub #733). Strictly read-only: creates no parallel
/// billing ledger and never auto-reverses real bills.
const RECONCILIATION: &str = r"
with wm as (
  select coalesce($3::bigint, (select coalesce(max(id), 0) from spawn_events)) as event_id,
         coalesce($4::bigint, (extract(epoch from clock_timestamp()) * 1000)::bigint) as as_of_ms
), msgs as materialized (
  select c.*,
         c.input_tokens::numeric + c.output_tokens::numeric
           + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric as total_tokens
    from spawn_cost_messages c
   where c.at_ms >= $1::bigint and c.at_ms < $2::bigint
     and ($3::bigint is null or c.first_event_id <= $3::bigint)
     and ($4::bigint is null or c.recorded_at_ms <= $4::bigint)
     and ($6::bigint is null or c.task_id = $6::bigint)
     and ($8::bigint is null or c.mission_id = $8::bigint)
), jobs as materialized (
  select 'exec_' || j.job_id as execution_id,
         j.job_id, j.task_id, j.mission_id, j.attempts, j.state, j.exit_code,
         j.enqueued_at_ms, j.finished_at_ms,
         nullif(btrim(j.spec #>> '{inputs,model}'), '') as requested_model,
         case
           when j.state = 'cancelled' then 'cancelled'
           when j.state = 'fallback_local' then 'fallback_local'
           when j.state = 'dead_letter' then 'failed'
           when j.state = 'completed' and coalesce(j.exit_code, 0) = 0 then 'completed'
           when j.state = 'completed' then 'failed'
           else j.state
         end as outcome,
         (j.exit_code = 124
          or coalesce(j.result ->> 'reason', j.result ->> 'error', j.result ->> 'status', '')
             ~* '(timeout|timed_out|lease_expired|uncertain)'
          or coalesce((j.cost ->> 'charge_uncertain')::boolean, false)
          or coalesce((j.spec ->> 'timeout_possible_charge')::boolean, false))
           as timed_out_possible_charge
    from spawn_remote_jobs j
   where j.kind = 'agent'
     and (($6::bigint is not null and j.task_id = $6::bigint)
          or (coalesce(j.finished_at_ms, j.enqueued_at_ms) >= $1::bigint
              and coalesce(j.finished_at_ms, j.enqueued_at_ms) < $2::bigint))
     and ($4::bigint is null or j.enqueued_at_ms <= $4::bigint)
     and ($8::bigint is null or j.mission_id = $8::bigint)
), exec_msgs as materialized (
  select c.execution_id,
         max(c.agent_id) as agent_id,
         (array_agg(c.task_id order by c.at_ms desc, c.message_id)
          filter (where c.task_id is not null))[1] as task_id,
         (array_agg(c.mission_id order by c.at_ms desc, c.message_id)
          filter (where c.mission_id is not null))[1] as mission_id,
         count(*) as messages,
         count(*) filter (where c.usd is null) as unpriced_messages,
         case when count(*) filter (where c.usd is not null) > 0
              then sum(c.usd) else null end as estimated_usd,
         sum(c.input_tokens) as input_tokens,
         sum(c.output_tokens) as output_tokens,
         sum(c.cache_write_tokens) as cache_write_tokens,
         sum(c.cache_read_tokens) as cache_read_tokens,
         sum(c.total_tokens) as total_tokens,
         coalesce(sum(c.total_tokens) filter (where c.usd is null), 0) as unpriced_tokens,
         (array_agg(c.requested_model order by c.at_ms desc, c.message_id)
          filter (where c.requested_model is not null))[1] as requested_model,
         (array_agg(c.model order by c.at_ms desc, c.message_id))[1] as reported_model,
         coalesce(jsonb_agg(distinct c.model order by c.model), '[]'::jsonb) as reported_models,
         (array_agg(c.attested_model order by c.at_ms desc, c.message_id)
          filter (where c.attested_model is not null))[1] as attested_model,
         (array_agg(c.attestation_kind order by c.at_ms desc, c.message_id)
          filter (where c.attested_model is not null))[1] as attestation_kind,
         (array_agg(c.attestation_ref order by c.at_ms desc, c.message_id)
          filter (where c.attested_model is not null))[1] as attestation_ref,
         bool_or(spawn_cost_model_mismatch(c.requested_model, c.model, c.attested_model))
           as msg_mismatch,
         coalesce(jsonb_agg(distinct c.usage_source order by c.usage_source), '[]'::jsonb)
           as usage_sources,
         min(c.at_ms) as earliest_at_ms,
         max(c.at_ms) as latest_at_ms
    from msgs c
   group by c.execution_id
), all_execs as materialized (
  select execution_id from exec_msgs
  union
  select execution_id from jobs
), ev as materialized (
  select e.execution_id,
         max(e.agent_id) as agent_id,
         min(e.recorded_at_ms) as first_event_at_ms,
         bool_or(e.event_name in ('agent.observed', 'model.usage')) as has_obs,
         bool_or(e.event_name = 'model.usage'
                 or (e.event_name = 'agent.observed'
                     and e.kind -> 'detail' ->> 'fidelity' = 'session_enriched')) as source_reading,
         (array_agg(nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reported_model'), '')
                    order by e.id desc)
          filter (where e.event_name = 'agent.observed'
                    and e.kind -> 'detail' ->> 'event_kind' = 'usage_report'
                    and nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reported_model'), '') is not null))[1]
           as report_reported_model,
         (array_agg(nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reason'), '')
                    order by e.id desc)
          filter (where e.event_name = 'agent.observed'
                    and e.kind -> 'detail' ->> 'event_kind' = 'usage_report'
                    and nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'reason'), '') is not null))[1]
           as report_reason,
         bool_or((e.event_name = 'execution.ended'
                  and (e.kind -> 'detail' ->> 'cause' = 'lost'
                       or coalesce(e.kind -> 'detail' ->> 'evidence', '') ~* '(timeout|timed_out|uncertain)'))
                 or (e.event_name = 'agent.observed'
                     and (e.kind -> 'detail' ->> 'event_kind' in ('request_timeout', 'lease_expired')
                          or coalesce(e.kind -> 'detail' -> 'metadata' ->> 'timeout', '') = 'true'
                          or coalesce(e.kind -> 'detail' -> 'metadata' ->> 'fault', '') in ('request_timeout'))))
           as event_timeout
    from spawn_events e
   where e.execution_id in (select execution_id from all_execs)
     and ($3::bigint is null or e.id <= $3::bigint)
   group by e.execution_id
), bills_raw as materialized (
  select b.*,
         case
           when b.currency = 'USD' then 1::numeric
           when b.fx_rate_to_usd is not null then b.fx_rate_to_usd
           else (select f.rate_to_usd
                   from spawn_cost_fx_rates f
                  where f.currency = b.currency
                    and f.effective_ms <= b.period_end_ms
                    and ($4::bigint is null or f.ingested_at_ms <= $4::bigint)
                  order by f.effective_ms desc limit 1)
         end as effective_fx
    from spawn_cost_bills b
   where b.period_start_ms < $2::bigint and b.period_end_ms > $1::bigint
     and ($4::bigint is null or b.ingested_at_ms <= $4::bigint)
     and (($6::bigint is null and $8::bigint is null)
          or (b.execution_id is null and b.message_id is null)
          or b.execution_id in (select execution_id from all_execs)
          or exists (select 1 from msgs m
                      where m.message_id = b.message_id
                        and (b.usage_source is null or m.usage_source = b.usage_source)))
), bills as materialized (
  select br.*,
         case when br.effective_fx is not null
              then br.amount * br.effective_fx else null end as actual_usd,
         coalesce(
           br.execution_id,
           (select m.execution_id from msgs m
             where br.message_id is not null
               and m.message_id = br.message_id
               and (br.usage_source is null or m.usage_source = br.usage_source)
             order by m.at_ms, m.usage_source limit 1)
         ) as matched_execution_id
    from bills_raw br
), bill_totals as (
  select count(*) as line_count,
         bool_or(effective_fx is null) as has_missing_fx,
         case when count(*) > 0 and not bool_or(effective_fx is null)
              then sum(actual_usd) else null end as actual_usd,
         coalesce(sum(actual_usd) filter (where matched_execution_id is null), 0) as pool_actual_usd,
         coalesce(jsonb_agg(distinct 'missing_fx:' || currency order by 'missing_fx:' || currency)
                  filter (where effective_fx is null), '[]'::jsonb) as missing_fx_reasons
    from bills
), direct_bill_by_exec as (
  select matched_execution_id as execution_id,
         count(*) as bill_lines,
         bool_or(effective_fx is null) as missing_fx,
         case when not bool_or(effective_fx is null)
              then sum(actual_usd) else null end as direct_actual_usd
    from bills
   where matched_execution_id is not null
   group by matched_execution_id
), window_est as (
  select case when count(*) filter (where usd is not null) > 0
              then sum(usd) else null end as estimated_usd,
         coalesce(sum(total_tokens), 0) as total_tokens
    from msgs
), exec_base as materialized (
  select a.execution_id,
         coalesce(m.task_id, j.task_id) as task_id,
         coalesce(m.mission_id, j.mission_id) as mission_id,
         coalesce(m.agent_id, ev.agent_id) as agent_id,
         j.job_id,
         coalesce(j.attempts, 1) as attempts,
         coalesce(j.outcome, case when coalesce(m.messages, 0) > 0 then 'completed' else 'unknown' end)
           as outcome,
         coalesce(j.enqueued_at_ms, ev.first_event_at_ms, m.earliest_at_ms) as sort_at_ms,
         coalesce(m.requested_model, j.requested_model) as requested_model,
         coalesce(m.reported_model, ev.report_reported_model) as reported_model,
         coalesce(m.reported_models,
                  case when ev.report_reported_model is not null
                       then jsonb_build_array(ev.report_reported_model) else '[]'::jsonb end)
           as reported_models,
         m.attested_model,
         m.attestation_kind,
         m.attestation_ref,
         coalesce(m.msg_mismatch, false)
           or spawn_cost_model_mismatch(
                coalesce(m.requested_model, j.requested_model),
                coalesce(m.reported_model, ev.report_reported_model),
                m.attested_model) as model_mismatch,
         coalesce(m.usage_sources, '[]'::jsonb) as usage_sources,
         coalesce(m.messages, 0) as messages,
         coalesce(m.unpriced_messages, 0) as unpriced_messages,
         m.estimated_usd,
         coalesce(m.input_tokens, 0) as input_tokens,
         coalesce(m.output_tokens, 0) as output_tokens,
         coalesce(m.cache_write_tokens, 0) as cache_write_tokens,
         coalesce(m.cache_read_tokens, 0) as cache_read_tokens,
         coalesce(m.total_tokens, 0) as total_tokens,
         coalesce(m.unpriced_tokens, 0) as unpriced_tokens,
         case
           when coalesce(m.messages, 0) > 0 and coalesce(m.unpriced_messages, 0) = 0 then 'collected'
           when coalesce(m.messages, 0) > 0 then 'collected_unpriced'
           else 'missing'
         end as usage_status,
         case
           when coalesce(m.messages, 0) > 0 then null
           when ev.report_reason is not null then ev.report_reason
           when not coalesce(ev.has_obs, false) then 'no_execution'
           when not coalesce(ev.source_reading, false) then 'unsupported'
           when j.outcome in ('failed', 'cancelled', 'fallback_local') then 'failed'
           else 'unknown'
         end as missing_reason,
         (coalesce(j.timed_out_possible_charge, false) or coalesce(ev.event_timeout, false))
           as timed_out_possible_charge,
         case
           when coalesce(m.task_id, j.task_id) is not null then
             'task:' || coalesce(k.reissue_of, k.reassign_of, k.continues, coalesce(m.task_id, j.task_id))::text
           when j.job_id is not null then 'job:' || j.job_id
           else 'exec:' || a.execution_id
         end as chain_key
    from all_execs a
    left join exec_msgs m on m.execution_id = a.execution_id
    left join jobs j on j.execution_id = a.execution_id
    left join ev on ev.execution_id = a.execution_id
    left join mission_tasks k on k.id = coalesce(m.task_id, j.task_id)
), chains as materialized (
  select e.chain_key,
         count(*) as exec_count,
         max(e.attempts) as max_attempts,
         bool_or(e.timed_out_possible_charge) as has_timeout,
         bool_or(e.messages > 0 or db.bill_lines > 0 or e.timed_out_possible_charge) as has_possible_charge,
         jsonb_agg(e.execution_id order by e.sort_at_ms nulls last, e.execution_id) as chain_execs
    from exec_base e
    left join direct_bill_by_exec db on db.execution_id = e.execution_id
   group by e.chain_key
), exec_allocated as materialized (
  select e.*,
         (ch.has_timeout and ch.has_possible_charge
          and (ch.exec_count > 1 or ch.max_attempts > 1)) as potential_duplicate_charge,
         case when ch.has_timeout and ch.has_possible_charge
                   and (ch.exec_count > 1 or ch.max_attempts > 1)
              then 'timeout_possible_charge_retry' else null end as duplicate_charge_reason,
         case when ch.has_timeout and ch.has_possible_charge
                   and (ch.exec_count > 1 or ch.max_attempts > 1)
              then ch.chain_execs else '[]'::jsonb end as duplicate_charge_chain,
         case
           when $5::text = 'none' then null
           when bt.line_count = 0 or bt.has_missing_fx then null
           else (
             case
               when db.direct_actual_usd is not null or bt.pool_actual_usd > 0 then
                 coalesce(db.direct_actual_usd, 0)
                 + case
                     when bt.pool_actual_usd = 0 then 0
                     when $5::text = 'estimated_usd'
                          and we.estimated_usd is not null and we.estimated_usd > 0
                          and e.estimated_usd is not null
                       then bt.pool_actual_usd * (e.estimated_usd / we.estimated_usd)
                     when $5::text = 'tokens'
                          and we.total_tokens > 0 and e.total_tokens > 0
                       then bt.pool_actual_usd * (e.total_tokens / we.total_tokens)
                     else 0
                   end
               else null
             end)
         end as allocated_actual_usd
    from exec_base e
    join chains ch on ch.chain_key = e.chain_key
    left join direct_bill_by_exec db on db.execution_id = e.execution_id
    cross join bill_totals bt
    cross join window_est we
), docs as (
  select b.source,
         b.document_id,
         min(b.currency) as currency,
         min(b.period_start_ms) as period_start_ms,
         max(b.period_end_ms) as period_end_ms,
         max(b.ingested_at_ms) as ingested_at_ms,
         count(*) as lines,
         sum(b.amount) as actual_amount,
         bool_or(b.effective_fx is null) as missing_fx,
         case when not bool_or(b.effective_fx is null) then sum(b.actual_usd) else null end
           as actual_usd,
         (select case when count(*) filter (where m.usd is not null) > 0
                      then sum(m.usd) else null end
            from msgs m
           where m.at_ms >= min(b.period_start_ms) and m.at_ms < max(b.period_end_ms))
           as estimated_usd
    from bills b
   group by b.source, b.document_id
), summary_calc as (
  select bt.line_count,
         we.estimated_usd,
         bt.actual_usd,
         case when bt.actual_usd is not null and we.estimated_usd is not null
              then bt.actual_usd - we.estimated_usd else null end as delta_usd,
         case when bt.actual_usd is not null and we.estimated_usd is not null
                   and we.estimated_usd <> 0
              then round(((bt.actual_usd - we.estimated_usd) / we.estimated_usd) * 100, 4)
              else null end as delta_pct,
         case
           when bt.line_count = 0 then 'unreconciled_no_bill'
           when bt.has_missing_fx then 'unreconciled_missing_fx'
           when we.estimated_usd is null then 'unreconciled_unpriced'
           else 'reconciled'
         end as status,
         case
           when bt.line_count = 0 then jsonb_build_array('no_bill')
           when bt.has_missing_fx then bt.missing_fx_reasons
           when we.estimated_usd is null then jsonb_build_array('unpriced_usage')
           else '[]'::jsonb
         end as unreconciled_reasons
    from bill_totals bt
    cross join window_est we
)
select jsonb_build_object(
  'watermark', (select jsonb_build_object('event_id', event_id, 'as_of_ms', as_of_ms) from wm),
  'allocation_basis', $5::text,
  'summary', (select jsonb_build_object(
      'status', s.status,
      'estimated_usd', s.estimated_usd,
      'actual_usd', s.actual_usd,
      'delta_usd', s.delta_usd,
      'delta_pct', s.delta_pct,
      'unreconciled_reasons', s.unreconciled_reasons,
      'bill_documents', (select count(*) from docs),
      'model_mismatches', (select count(*) from exec_allocated where model_mismatch),
      'attested_executions', (select count(*) from exec_allocated where attested_model is not null),
      'potential_duplicate_charges', (select count(*) from exec_allocated where potential_duplicate_charge),
      'auto_reversed', false
    ) from summary_calc s),
  'documents', coalesce((select jsonb_agg(jsonb_build_object(
      'source', d.source,
      'document_id', d.document_id,
      'currency', d.currency,
      'period_start_ms', d.period_start_ms,
      'period_end_ms', d.period_end_ms,
      'ingested_at_ms', d.ingested_at_ms,
      'lines', d.lines,
      'actual_amount', d.actual_amount,
      'actual_usd', d.actual_usd,
      'estimated_usd', d.estimated_usd,
      'delta_usd', case when d.actual_usd is not null and d.estimated_usd is not null
                        then d.actual_usd - d.estimated_usd else null end,
      'status', case
                  when d.missing_fx then 'unreconciled_missing_fx'
                  when d.estimated_usd is null then 'unreconciled_unpriced'
                  else 'reconciled'
                end,
      'unreconciled_reason', case
                               when d.missing_fx then 'missing_fx:' || d.currency
                               when d.estimated_usd is null then 'unpriced_usage'
                               else null
                             end
    ) order by d.period_start_ms desc, d.source, d.document_id) from docs d), '[]'::jsonb),
  'total', (select count(*) from exec_allocated),
  'listed', least((select count(*) from exec_allocated), $7::bigint),
  'truncated', (select count(*) > $7::bigint from exec_allocated),
  'executions', coalesce((select jsonb_agg(jsonb_build_object(
      'execution', e.execution_id,
      'task_id', e.task_id,
      'mission_id', e.mission_id,
      'agent', e.agent_id,
      'attempts', e.attempts,
      'outcome', e.outcome,
      'requested_model', e.requested_model,
      'reported_model', e.reported_model,
      'reported_models', e.reported_models,
      'attested_model', e.attested_model,
      'attestation_kind', e.attestation_kind,
      'attestation_ref', e.attestation_ref,
      'model_mismatch', e.model_mismatch,
      'grading_excluded', e.model_mismatch,
      'usage_sources', e.usage_sources,
      'usage_status', e.usage_status,
      'missing_reason', e.missing_reason,
      'estimated_usd', e.estimated_usd,
      'tokens', jsonb_build_object(
          'input', e.input_tokens, 'output', e.output_tokens,
          'cache_write', e.cache_write_tokens, 'cache_read', e.cache_read_tokens),
      'unpriced_tokens', e.unpriced_tokens,
      'allocated_actual_usd', e.allocated_actual_usd,
      'delta_usd', case when e.allocated_actual_usd is not null and e.estimated_usd is not null
                        then e.allocated_actual_usd - e.estimated_usd else null end,
      'reconciliation_status', (select status from summary_calc),
      'potential_duplicate_charge', e.potential_duplicate_charge,
      'duplicate_charge_reason', e.duplicate_charge_reason,
      'duplicate_charge_chain', e.duplicate_charge_chain,
      'auto_reversed', false
    ) order by e.sort_at_ms desc nulls last, e.execution_id)
    from (select * from exec_allocated
           order by sort_at_ms desc nulls last, execution_id
           limit $7::bigint) e), '[]'::jsonb)
)";

impl PostgresStore {
    /// The schema of the cost record this connection reads: what a fold that
    /// changed that record carries on [`crate::COST_CHANNEL`].
    pub fn cost_record_schema(&self) -> Result<String, StoreError> {
        Ok(self.query_one(COST_RECORD_SCHEMA, &[])?.get(0))
    }

    /// Fold the `model.usage` events not yet folded, pricing each new
    /// message by `prices` (`spawn_cost_record`, owner only): how many
    /// messages it recorded or changed.
    pub fn cost_record(&self, prices: &Value) -> Result<i64, StoreError> {
        let count: i32 = self
            .query_one("select spawn_cost_record($1)", &[prices])?
            .get(0);
        Ok(i64::from(count))
    }

    /// Backfill rows the fleet's newer model names left unpriced
    /// (`spawn_cost_backfill_unpriced`, owner only): only rows with neither
    /// `usd` nor `rates` that now resolve in `prices`, across both cost
    /// records. How many rows it backfilled.
    pub fn cost_backfill_unpriced(&self, prices: &Value) -> Result<i64, StoreError> {
        self.query_one("select spawn_cost_backfill_unpriced($1)", &[prices])
            .map(|row| row.get::<_, i64>(0))
    }

    /// The cost of the messages timed in `[since_ms, until_ms)` (`WINDOW`):
    /// `{total, landed, usd_per_landing, models, missions, tasks, agents,
    /// executions, counted_since_ms}`.
    pub fn cost_window(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_window_for_mission(since_ms, until_ms, None)
    }

    /// [`Self::cost_window`] optionally filtered to one `mission_id`.
    pub fn cost_window_for_mission(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.query_json(WINDOW, &[&since_ms, &until_ms, &mission_id])
    }

    /// The cost of the messages timed in `[since_ms, until_ms)` without its
    /// breakdown (`SUMMARY`): `{total, landed, usd_per_landing}`, each as
    /// [`Self::cost_window`] gives it.
    pub fn cost_summary(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_summary_for_mission(since_ms, until_ms, None)
    }

    /// [`Self::cost_summary`] optionally filtered to one `mission_id`.
    pub fn cost_summary_for_mission(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.query_json(SUMMARY, &[&since_ms, &until_ms, &mission_id])
    }

    /// Per-execution usage coverage of the remote agent jobs that finished
    /// in `[since_ms, until_ms)` (`COVERAGE`, GitHub #728): the denominator
    /// and its collected/unpriced/not-provided/collection-failed split, the
    /// missing reasons and each job's row (at most [`COVERAGE_ROWS`]). Read
    /// only: it joins the existing cost record and writes nothing.
    pub fn cost_coverage(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_coverage_for_mission(since_ms, until_ms, None)
    }

    /// [`Self::cost_coverage`] optionally filtered to one `mission_id`.
    pub fn cost_coverage_for_mission(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.query_json(
            COVERAGE,
            &[&since_ms, &until_ms, &COVERAGE_ROWS, &mission_id],
        )
    }

    /// The cost of the messages timed in `[since_ms, until_ms)` in steps
    /// of `step_ms` (`TREND`): `[{since_ms, usd, unpriced_tokens}]`,
    /// oldest first, one per step. An empty window or a step under 1 ms
    /// is no step: `[]`.
    pub fn cost_trend(
        &self,
        since_ms: i64,
        until_ms: i64,
        step_ms: i64,
    ) -> Result<Value, StoreError> {
        self.cost_trend_for_mission(since_ms, until_ms, step_ms, None)
    }

    /// [`Self::cost_trend`] optionally filtered to one `mission_id`.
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

    /// Token volume and spend timed in `[since_ms, until_ms)` in steps of
    /// `step_ms` (`TOKEN_TREND`): `[{since_ms, tokens, input_tokens,
    /// output_tokens, cache_write_tokens, cache_read_tokens, usd}]`, oldest
    /// first. An empty window or a step under 1 ms is `[]`.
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

    /// Each mission with a daily budget and its spend in `[since_ms,
    /// until_ms)` (`BUDGETS`): `[{mission, budget_usd, spent_usd}]`.
    pub fn cost_budgets(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.cost_budgets_for_mission(since_ms, until_ms, None)
    }

    /// [`Self::cost_budgets`] optionally filtered to one `mission_id`.
    pub fn cost_budgets_for_mission(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.query_json(BUDGETS, &[&since_ms, &until_ms, &mission_id])
    }

    /// The other Claude Code sessions' cost in `[since_ms, until_ms)`
    /// (`SESSIONS`): `{total, rows, counted_since_ms}`.
    pub fn cost_sessions(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.query_json(SESSIONS, &[&since_ms, &until_ms])
    }

    /// Record the sessions' `messages` and how far `files` were read, in
    /// one transaction (`spawn_cost_session_record`, owner only), each new
    /// message priced by `prices`.
    pub fn cost_session_record(
        &self,
        prices: &Value,
        messages: &[SessionMessage],
        files: &[SessionFile],
    ) -> Result<SessionCounted, StoreError> {
        let to_value = |what: &str, value: Result<Value, serde_json::Error>| {
            value.map_err(|error| StoreError::Rejected(format!("the {what}: {error}")))
        };
        let messages = to_value("messages", serde_json::to_value(messages))?;
        let files = to_value("files", serde_json::to_value(files))?;
        let answer: Value = self
            .query_one(
                "select spawn_cost_session_record($1, $2, $3)",
                &[prices, &messages, &files],
            )?
            .get(0);
        let count = |name: &str| answer[name].as_i64().unwrap_or_default();
        Ok(SessionCounted {
            counted: count("counted"),
            changed: count("changed"),
            engine: count("engine"),
            invalid: count("invalid"),
        })
    }

    /// Every sessions' transcript file read so far, and how far: by file.
    pub fn cost_session_files(&self) -> Result<Vec<SessionFile>, StoreError> {
        let rows = self.query(
            "select file, inode, offset_bytes, length, modified_ms
               from spawn_cost_session_files order by file",
            &[],
        )?;
        Ok(rows
            .iter()
            .map(|row| SessionFile {
                file: row.get(0),
                inode: row.get(1),
                offset_bytes: row.get(2),
                length: row.get(3),
                modified_ms: row.get(4),
            })
            .collect())
    }

    /// Count archived messages the record lacks
    /// (`spawn_cost_archive_record`, owner only), each priced by `prices`.
    pub fn cost_archive_record(
        &self,
        prices: &Value,
        messages: &[ArchivedMessage],
    ) -> Result<ArchiveCounted, StoreError> {
        let messages = serde_json::to_value(messages)
            .map_err(|error| StoreError::Rejected(format!("the messages: {error}")))?;
        let answer: Value = self
            .query_one(
                "select spawn_cost_archive_record($1, $2)",
                &[prices, &messages],
            )?
            .get(0);
        let count = |name: &str| answer[name].as_i64().unwrap_or_default();
        Ok(ArchiveCounted {
            counted: count("counted"),
            unplaced: count("unplaced"),
        })
    }

    /// The archive files of `agent` the loop counted, and what each was
    /// then: `(file, length, modified_ms)`, by file.
    pub fn cost_archive_files(&self, agent: &str) -> Result<Vec<ArchiveFile>, StoreError> {
        let rows = self.query(
            "select file, length, modified_ms from spawn_cost_archive_files
              where agent_id = $1 order by file",
            &[&agent],
        )?;
        Ok(rows
            .iter()
            .map(|row| ArchiveFile {
                file: row.get(0),
                length: row.get(1),
                modified_ms: row.get(2),
            })
            .collect())
    }

    /// What the archive's count must know of `agents` before it reads a
    /// file, in two statements whatever their number: each one's marks (as
    /// [`Self::cost_archive_files`] gives them), and which of them have an
    /// `execution.started` record (an agent with none can have no message
    /// counted: `spawn_cost_archive_record` places none of its messages).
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
        // One index probe per agent (`spawn_events (agent_id, event_name,
        // id)`), never a scan of the log.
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

    /// Mark `files` of `agent` counted as they are now; the agent's other
    /// marks (files gone from its directory) are dropped.
    pub fn cost_archive_mark(&self, agent: &str, files: &[ArchiveFile]) -> Result<(), StoreError> {
        let files = serde_json::to_value(files)
            .map_err(|error| StoreError::Rejected(format!("the files: {error}")))?;
        self.execute(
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
        )?;
        Ok(())
    }

    /// Capture the current cost watermark `(event_id, as_of_ms)` for
    /// reproducible fixed-watermark reconciliation recomputation.
    pub fn cost_watermark(&self) -> Result<CostWatermark, StoreError> {
        let row = self.query_one(
            "select coalesce((select max(id) from spawn_events), 0)::bigint,
                    greatest(
                      coalesce((select max(recorded_at_ms) from spawn_cost_messages), 0),
                      coalesce((select max(ingested_at_ms) from spawn_cost_bills), 0),
                      coalesce((select max(ingested_at_ms) from spawn_cost_fx_rates), 0),
                      (extract(epoch from clock_timestamp()) * 1000)::bigint
                    )::bigint",
            &[],
        )?;
        Ok(CostWatermark {
            event_id: row.get(0),
            as_of_ms: row.get(1),
        })
    }

    /// Derived model-attestation, bill-reconciliation, reversible allocation,
    /// and attempt-chain duplicate-charge view over `[since_ms, until_ms)`,
    /// executed inside a `REPEATABLE READ READ ONLY` transaction so concurrent
    /// writes never tear a fixed-watermark recomputation (GitHub #733).
    pub fn cost_reconciliation(
        &self,
        since_ms: i64,
        until_ms: i64,
        query: &ReconciliationQuery,
    ) -> Result<Value, StoreError> {
        let basis = query.allocation.as_str();
        let limit = query.limit.clamp(1, 500);
        let mut client = self.lock();
        let mut tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(|error| StoreError::Backend(error.to_string()))?;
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
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        tx.commit()
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        Ok(row.get(0))
    }

    /// Attach a cryptographically verified provider attestation to a cost
    /// message (owner only via table ACL). Only a [`VerifiedAttestation`]
    /// produced by `spawn_core::cost_reconcile::verify_provider_receipt` is
    /// accepted.
    pub fn cost_attest_verified(&self, verified: &VerifiedAttestation) -> Result<bool, StoreError> {
        let kind = verified.kind().as_str();
        let db = |e| crate::backend(&e);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(db)?;
        tx.batch_execute(
            "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
        )
        .map_err(db)?;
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
            .map_err(db)?;
        if updated > 0 {
            notify_cost(&mut tx)?;
        }
        tx.commit().map_err(db)?;
        Ok(updated > 0)
    }

    /// Idempotently import sanitized provider bill lines (owner only via table
    /// ACL). Duplicate `(source, document_id, line_key)` lines are skipped
    /// without double-counting, and bill lines naming `message_id` + `model`
    /// attest the matching message with `attestation_kind = 'bill'`.
    pub fn cost_bill_import(&self, lines: &[BillLine]) -> Result<BillImportResult, StoreError> {
        if lines.is_empty() {
            return Ok(BillImportResult::default());
        }
        let payload = serde_json::to_value(lines)
            .map_err(|error| StoreError::Rejected(format!("bill lines: {error}")))?;
        let total = i64::try_from(lines.len()).unwrap_or(i64::MAX);
        let db = |e| crate::backend(&e);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(db)?;
        tx.batch_execute(
            "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
        )
        .map_err(db)?;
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
            .map_err(db)?;
        let (inserted, attested): (i64, i64) = (row.get(0), row.get(1));
        if inserted > 0 || attested > 0 {
            notify_cost(&mut tx)?;
        }
        tx.commit().map_err(db)?;
        Ok(BillImportResult {
            inserted,
            skipped_duplicate: total.saturating_sub(inserted),
            attested,
        })
    }

    /// Roll back an imported provider bill document and its bill-sourced model
    /// attestations (owner only via table ACL), leaving execution usage untouched.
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
        let db = |e| crate::backend(&e);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(db)?;
        tx.batch_execute(
            "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
        )
        .map_err(db)?;
        let deleted = tx
            .execute(
                "delete from spawn_cost_bills where source = $1 and document_id = $2",
                &[&src, &doc],
            )
            .map_err(db)?;
        let prefix = format!("{src}:{doc}:");
        let cleared = tx
            .execute(
                "update spawn_cost_messages
                    set attested_model = null, attestation_kind = null, attestation_ref = null
                  where attestation_kind = 'bill'
                    and left(coalesce(attestation_ref, ''), length($1)) = $1",
                &[&prefix],
            )
            .map_err(db)?;
        if deleted > 0 || cleared > 0 {
            notify_cost(&mut tx)?;
        }
        tx.commit().map_err(db)?;
        Ok(BillRollbackResult {
            deleted: i64::try_from(deleted).unwrap_or(i64::MAX),
            cleared_attestations: i64::try_from(cleared).unwrap_or(i64::MAX),
        })
    }

    /// Record or update an FX rate to USD (owner only via table ACL).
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
        let db = |e| crate::backend(&e);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(db)?;
        tx.batch_execute(
            "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
        )
        .map_err(db)?;
        tx.execute(
            "insert into spawn_cost_fx_rates
                 (currency, effective_ms, rate_to_usd, source, ingested_at_ms)
             values ($1, $2, ($3::text)::numeric, $4, coalesce($5, spawn_now_ms()))
             on conflict (currency, effective_ms) do update
                set rate_to_usd = excluded.rate_to_usd, source = excluded.source,
                    ingested_at_ms = excluded.ingested_at_ms",
            &[&cur, &effective_ms, &rate_to_usd, &src, &ingested_at_ms],
        )
        .map_err(db)?;
        notify_cost(&mut tx)?;
        tx.commit().map_err(db)?;
        Ok(true)
    }
}

fn notify_cost(tx: &mut postgres::Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "select pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text
           from pg_class c where c.oid = 'spawn_cost_messages'::regclass))",
        &[],
    )
    .map_err(|e| crate::backend(&e))?;
    Ok(())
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
    /// Optional fixed timestamp upper bound (ms) for messages, bills, FX, and jobs.
    pub watermark_ms: Option<i64>,
    /// Reversible derived bill-allocation strategy.
    pub allocation: AllocationBasis,
    /// Optional task filter so callers can inspect one task's attempt chain.
    pub task_id: Option<i64>,
    /// Optional mission filter so callers can inspect one mission's spend ledger.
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
    /// Existing duplicate lines skipped without double-counting.
    pub skipped_duplicate: i64,
    /// Cost messages attested via bill model match.
    pub attested: i64,
}

/// Counts returned by [`PostgresStore::cost_bill_rollback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct BillRollbackResult {
    /// Deleted bill lines belonging to the rolled-back document.
    pub deleted: i64,
    /// Cost messages whose bill-sourced attestation was reverted to null.
    pub cleared_attestations: i64,
}

/// One assistant message of the transcript archive, folded over its lines
/// and copies (its largest usage, its earliest line's time and model).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArchivedMessage {
    /// Agent id that owns the archived transcript.
    pub agent_id: String,
    /// Upstream provider message identifier.
    pub message_id: String,
    /// Model name reported by the provider.
    pub model: String,
    /// Earliest message timestamp in Unix epoch milliseconds.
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

/// What [`PostgresStore::cost_archive_record`] did: the messages it added,
/// and those it could not place (their agent has no execution).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArchiveCounted {
    /// Number of archived messages inserted or updated.
    pub counted: i64,
    /// Number of archived messages skipped because no execution matched the agent/time.
    pub unplaced: i64,
}

/// What [`PostgresStore::cost_archive_state`] read of the archive's agents.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchiveState {
    /// Each agent's marked files, by agent, each list by file (an agent
    /// with no mark is absent).
    pub marks: BTreeMap<String, Vec<ArchiveFile>>,
    /// The agents with at least one `execution.started` record.
    pub executed: BTreeSet<String>,
}

/// An archive file as the loop counted it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArchiveFile {
    /// Transcript archive relative path (`<agent>/<file>`).
    pub file: String,
    /// Last processed file length in bytes.
    pub length: i64,
    /// File modification timestamp in Unix epoch milliseconds.
    pub modified_ms: i64,
}

/// One assistant message of another Claude Code session on this host, folded
/// over its lines read so far (its largest usage, its earliest line's time
/// and model): `project` is its project directory's name, `session_id` its
/// transcript file's stem.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionMessage {
    /// Encoded Claude Code project directory name.
    pub project: String,
    /// Session transcript file stem.
    pub session_id: String,
    /// Upstream provider message identifier.
    pub message_id: String,
    /// Model name reported by the provider.
    pub model: String,
    /// Earliest message timestamp in Unix epoch milliseconds.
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

/// A sessions' transcript file and how far it was read: `file` is
/// `<project>/<session>.jsonl`, `offset_bytes` the end of its last whole
/// line read, with its inode, length and modification time then.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionFile {
    /// Relative path `<project>/<session>.jsonl`.
    pub file: String,
    /// Filesystem inode number at the last scan.
    pub inode: i64,
    /// Byte offset of the end of the last complete line read.
    pub offset_bytes: i64,
    /// File length in bytes at the last scan.
    pub length: i64,
    /// File modification timestamp in Unix epoch milliseconds.
    pub modified_ms: i64,
}

/// What [`PostgresStore::cost_session_record`] did: messages added, held
/// messages that grew or moved earlier, messages left to the engines'
/// record, and lines not counted (no message id, project, session, model or
/// time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionCounted {
    /// Newly recorded external session messages.
    pub counted: i64,
    /// Existing messages whose token counts or timestamps were updated.
    pub changed: i64,
    /// Messages already covered by Spawn's own engine event accounting.
    pub engine: i64,
    /// Lines skipped because required fields could not be parsed.
    pub invalid: i64,
}
