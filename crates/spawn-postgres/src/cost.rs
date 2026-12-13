//! What the fleet's model calls cost (objective 041): the loop's cost step
//! folds the Bridge's `model.usage` events into `spawn_cost_messages`,
//! priced when recorded (`spawn_cost_record`, owner only); `/api/cost` reads
//! the totals of a window, and the alerts step each budgeted mission's spend
//! of the UTC day. Every sum is the database's (`numeric`): exact, never
//! rounded to cents.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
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
), landings as materialized (
  select s.mission_id, count(distinct s.task_id) as landed
    from spawn_task_spans s
   where s.outcome in ('landed', 'accepted')
     and s.closed_at_ms >= $1 and s.closed_at_ms < $2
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
), landings as materialized (
  select s.mission_id, count(distinct s.task_id) as landed
    from spawn_task_spans s
   where s.outcome in ('landed', 'accepted')
     and s.closed_at_ms >= $1 and s.closed_at_ms < $2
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
                            where m <> r.requested_model) end as model_mismatch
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
 where jsonb_typeof(m.budget -> 'daily_usd') = 'number'";

/// The schema of the cost record this connection reads, as a fold that
/// changed it names it on `spawn_cost` (`spawn_cost_record`).
const COST_RECORD_SCHEMA: &str = "select c.relnamespace::regnamespace::text from pg_class c
 where c.oid = 'spawn_cost_messages'::regclass";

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
        self.query_json(WINDOW, &[&since_ms, &until_ms])
    }

    /// The cost of the messages timed in `[since_ms, until_ms)` without its
    /// breakdown (`SUMMARY`): `{total, landed, usd_per_landing}`, each as
    /// [`Self::cost_window`] gives it.
    pub fn cost_summary(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.query_json(SUMMARY, &[&since_ms, &until_ms])
    }

    /// Per-execution usage coverage of the remote agent jobs that finished
    /// in `[since_ms, until_ms)` (`COVERAGE`, GitHub #728): the denominator
    /// and its collected/unpriced/not-provided/collection-failed split, the
    /// missing reasons and each job's row (at most [`COVERAGE_ROWS`]). Read
    /// only: it joins the existing cost record and writes nothing.
    pub fn cost_coverage(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
        self.query_json(COVERAGE, &[&since_ms, &until_ms, &COVERAGE_ROWS])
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
        if step_ms < 1 || until_ms <= since_ms {
            return Ok(Value::Array(Vec::new()));
        }
        self.query_json(TREND, &[&since_ms, &until_ms, &step_ms])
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
        self.query_json(BUDGETS, &[&since_ms, &until_ms])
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
