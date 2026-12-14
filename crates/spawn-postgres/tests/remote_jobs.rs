//! spawn-node v1's ledger (PR S1; design "spawn-node v1 and host-adaptive
//! storage" §§4–5, §12.2): the reference behaviour of §5.3 through the typed
//! API, and the tests §12.2 owes beyond it: two nodes' beats over one queue,
//! a sweep racing a beat, the poison pill, three strikes and an undrain, a
//! result racing `take_local`, the gateway login's whole surface, a second
//! migration, and an old schema's refold over a log holding the new records.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Barrier;

use common::{admin, store};
use postgres::Client;
use serde_json::{Value, json};
use spawn_core::id::ExecutionId;
use spawn_core::port::{CommandQueue, StoreError};
use spawn_postgres::{
    Committed, DeliveryFence, FaultNext, FaultOutcome, FaultStrike, GcPolicy, NodeAction,
    NodeEnroll, NodeReturn, NodeStatus, PostgresStore, Publication, RemoteDeliveryFence,
    RemoteJobKind, RemoteJobProgress, RemoteJobSpec, RemoteJobState, Reservation, ReturnState,
    ReturnWriter,
};

/// The schema's own text, and its S1 block's markers.
const SCHEMA: &str = spawn_postgres::SCHEMA;
const BLOCK_BEGIN: &str = "-- spawn-node v1 ledger: begin (PR S1).";
const BLOCK_END: &str = "-- spawn-node v1 ledger: end (PR S1).";

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const SQL_Q001: &str = "select kind #>> '{detail,record,type}', count(*) from spawn_events
              where event_name = 'node.recorded' and kind #>> '{detail,record,proto}' = 'node-v1'
              group by 1";
const SQL_Q002: &str =
    "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 1 where job_id = $1";
const SQL_Q003: &str = "update spawn_node_state set degraded = true, host_fault_strikes = 3, \
                degraded_at_ms = spawn_now_ms() - $4, \
                degraded_build_sha = $2, degraded_spec_sha256 = $3 \
          where name = $1";
const SQL_Q004: &str =
    "update spawn_node_state set last_beat_ms = spawn_now_ms() - $2 where name = $1";
const SQL_Q005: &str = "update spawn_remote_jobs \
            set lease_expires_ms = spawn_now_ms() - 1000, \
                grace_until_ms = spawn_now_ms() - 1000 \
          where job_id = $1";
const SQL_Q006: &str = "update spawn_remote_jobs \
            set grace_until_ms = spawn_now_ms() - 1000 \
          where job_id = $1";
const SQL_Q007: &str = "select grant_lost_counts from spawn_remote_jobs where job_id = $1";
const SQL_Q008: &str = "select count(*) from spawn_remote_jobs where state = 'queued'";
const SQL_Q009: &str = "update spawn_remote_jobs set state = 'leased', lease_expires_ms = 1,
                        grace_until_ms = null where node_id is not null;
                 update spawn_node_state set last_beat_ms = 1;";
const SQL_Q010: &str =
    "update spawn_node_state set host_fault_strikes = 2, degraded = true where name = 'nv'";
const SQL_Q011: &str =
    "select has_function_privilege('public', 'spawn_remote_job_valid(text, bigint)',
                                       'execute')";
const SQL_Q012: &str = "select p.oid::regprocedure::text from pg_proc p
              where p.pronamespace = current_schema()::regnamespace
                and has_function_privilege($1, p.oid, 'execute')
              order by p.oid::regprocedure::text collate \"C\"";
const SQL_Q013: &str = "select c.relname || ':' || pr from pg_class c
               cross join unnest(array['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'TRUNCATE',
                                       'REFERENCES', 'TRIGGER']) pr
              where c.relnamespace = current_schema()::regnamespace
                and c.relkind in ('r', 'v', 'm', 'p', 'f')
                and (has_table_privilege($1, c.oid, pr)
                     or (pr in ('SELECT', 'UPDATE', 'REFERENCES')
                         and has_any_column_privilege($1, c.oid, pr)))
             union all
             select c.relname || ':' || pr from pg_class c
               cross join unnest(array['USAGE', 'SELECT', 'UPDATE']) pr
              where c.relnamespace = current_schema()::regnamespace and c.relkind = 'S'
                and has_sequence_privilege($1, c.oid, pr)
              order by 1";
const SQL_Q014: &str = "select 'fn ' || p.oid::regprocedure::text || ' ' || md5(p.prosrc) || ' '
                    || coalesce(array_to_string(p.proconfig, ','), '') || ' '
                    || coalesce(p.proacl, acldefault('f', p.proowner))::text
               from pg_proc p where p.pronamespace = current_schema()::regnamespace
             union all
             select 'rel ' || c.relname || ' ' || c.relkind::text || ' ' || coalesce(c.relacl,
                             acldefault(case c.relkind when 'S' then 's' else 'r' end::\"char\", c.relowner))::text
                    || ' ' || coalesce(array_to_string(c.reloptions, ','), '')
               from pg_class c where c.relnamespace = current_schema()::regnamespace
             union all
             select 'col ' || c.relname || '.' || a.attname || ' ' || format_type(a.atttypid, a.atttypmod)
                    || ' ' || a.attnotnull || ' ' || coalesce(pg_get_expr(d.adbin, d.adrelid), '')
               from pg_attribute a join pg_class c on c.oid = a.attrelid
               left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
              where c.relnamespace = current_schema()::regnamespace and a.attnum > 0
                and not a.attisdropped
             union all
             select 'con ' || conrelid::regclass::text || ' ' || conname || ' '
                    || pg_get_constraintdef(oid)
               from pg_constraint where connamespace = current_schema()::regnamespace
             union all
             select 'idx ' || pg_get_indexdef(indexrelid) from pg_index i
               join pg_class c on c.oid = i.indexrelid
              where c.relnamespace = current_schema()::regnamespace
             union all
             select 'role ' || r.rolname || ' ' || r.rolcanlogin || ' '
                    || coalesce(array_to_string(r.rolconfig, ','), '') || ' '
                    || coalesce(shobj_description(r.oid, 'pg_authid'), '')
               from pg_roles r where r.rolname = spawn_login_role('spawn_node_gateway')
             union all
             select 'schema ' || coalesce(n.nspacl::text, '') from pg_namespace n
              where n.oid = current_schema()::regnamespace
             union all
             select 'node ' || to_jsonb(n)::text from spawn_node_state n
             union all
             select 'job ' || to_jsonb(j)::text from spawn_remote_jobs j
             union all
             select 'events ' || count(*) from spawn_events
             order by 1";
const SQL_Q015: &str = "select 'mission ' || to_jsonb(m)::text from mission_missions m
                 union all select 'task ' || to_jsonb(t)::text from mission_tasks t
                 union all select 'resident ' || to_jsonb(r)::text from mission_residents r
                 order by 1";
const SQL_Q016: &str = "update spawn_node_state
                    set beat = beat || jsonb_build_object('build_sha', $1::jsonb,
                                                          'node_version', $2::jsonb)
                  where name = 'nbld1'";
const SQL_Q017: &str = "update spawn_node_state
                    set beat = beat || jsonb_build_object('mem_total_bytes', $1::jsonb,
                                                          'mem_avail_bytes', $1::jsonb)
                  where name = 'nmem1'";
const SQL_Q018: &str = "update spawn_node_state
                set beat = beat || jsonb_build_object(
                    'ephemeral_ram_budget_bytes', '\"bad\"'::jsonb,
                    'disks', $1::jsonb
                )
              where name = 'ndisk1'";
const SQL_Q019: &str = "update spawn_node_state
                    set beat = beat || jsonb_build_object('unready_reasons', $1::jsonb,
                                                          'root_disk_misuse', $2::jsonb,
                                                          'scratch_budget_mb', $3::jsonb)
                  where name = 'nrdy1'";
const SQL_Q020: &str =
    "update spawn_node_state set beat = beat || jsonb_build_object('state', $1::jsonb)
                  where name = 'nrdy1'";
const SQL_Q021: &str = "update spawn_node_state set last_beat_ms = spawn_now_ms() - 5000 where name = 'n_healthy'; \
             update spawn_node_state set last_beat_ms = spawn_now_ms() - 35000 where name = 'n_dead'; \
             update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1000 where job_id = 'job-mttr-0001';";
const SQL_Q022: &str = "select lost_recorded from spawn_node_state where name = 'n_healthy'";
const SQL_Q023: &str = "select state, grace_until_ms - spawn_now_ms() from spawn_remote_jobs where job_id = 'job-mttr-0001'";
const SQL_Q024: &str = "update spawn_remote_jobs set grace_until_ms = spawn_now_ms() - 1000 where job_id = 'job-mttr-0001'";
const SQL_Q025: &str =
    "select grace_until_ms from spawn_remote_jobs where job_id = 'job-grace-0001'";
const SQL_Q026: &str = "update spawn_remote_jobs \
                set lease_expires_ms = spawn_now_ms() - 200000, \
                    grace_until_ms = spawn_now_ms() - 10000 \
              where job_id = 'job-grace-0001' \
              returning grace_until_ms";
const SQL_Q027: &str = "select kind #> '{detail,record}' from spawn_events
              where kind #>> '{detail,record,type}' = 'node.unready'";
const SQL_Q028: &str = "select kind #> '{detail,record,cost}' from spawn_events
              where kind #>> '{detail,record,type}' = 'remote_job.leased'
                and kind #>> '{detail,record,job_id}' = 'agent-unattended-0001'";
const SQL_Q029: &str = "select kind #>> '{detail,record,reason}', kind #>> '{detail,record,next}'
               from spawn_events
              where kind #>> '{detail,record,type}' = 'remote_job.lease_fenced'
                and kind #>> '{detail,record,job_id}' = $1
              order by id";
const SQL_Q030: &str = "select exists (select 1 from pg_locks l
                                     where l.locktype = 'advisory' and not l.granted
                                       and l.classid = 1399957403::oid
                                       and (l.objid::bigint
                                            - case when l.objid::bigint >= 2147483648
                                                   then 4294967296 else 0 end)::integer
                                           = hashtext($1))";
const SQL_Q031: &str = "select count(*) from spawn_events
              where kind #>> '{detail,record,type}' = 'task.restarted'";
const SQL_Q032: &str =
    "select idempotency_key from spawn_commands where session_id = $1 order by id";
const SQL_Q033: &str = "select count(*) from spawn_events
              where kind #>> '{detail,record,type}' = 'task.cancelled'";
const SQL_Q034: &str = "update spawn_remote_jobs
                set state = 'completed', lease_epoch = $2::bigint,
                    result = jsonb_build_object('lease_epoch', $2::bigint)
              where job_id = $1";
const SQL_Q035: &str = "update spawn_remote_return_locks set deadline_ms = spawn_now_ms() - 1
              where task_id = $1";
const SQL_Q036: &str = "select writer_id, lease_epoch, deadline_ms - spawn_now_ms()
                   from spawn_remote_return_locks where task_id = $1";
const SQL_Q037: &str = "insert into spawn_remote_return_locks
                 (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id,
                  fence_token, deadline_ms)
             values ($1, 'agent-task-fenced02', 1, $2, 0, 'collector-a', 'fence-a',
                     spawn_now_ms() + 600000)";
const SQL_Q038: &str = "select 1 from spawn_remote_jobs where job_id = 'agent-task-fenced04'";
const SQL_Q039: &str = "insert into spawn_remote_return_locks
                 (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id,
                  fence_token, deadline_ms)
             values ($1, 'agent-task-fenced05', 1, $2, 0, 'collector-a', 'fence-a',
                     spawn_now_ms() + 600000)";
const SQL_Q040: &str = "update spawn_remote_return_locks set state = 'uncertain_remote'
                  where task_id = $1";
const SQL_Q041: &str = "alter table spawn_remote_return_locks
                 drop constraint spawn_remote_return_locks_state_check;
             alter table spawn_remote_return_locks drop column state;";
const SQL_Q042: &str = "select pg_get_expr(d.adbin, d.adrelid) from pg_attrdef d
               join pg_attribute a on a.attrelid = d.adrelid and a.attnum = d.adnum
              where d.adrelid = 'spawn_remote_return_locks'::regclass and a.attname = 'state'";
const SQL_Q043: &str = "delete from spawn_remote_return_locks;
             alter table spawn_remote_return_locks
                 drop constraint spawn_remote_return_locks_state_check;
             alter table spawn_remote_return_locks
                 add check (state in ('publishing', 'uncertain_remote'));";
const SQL_Q044: &str =
    "update spawn_remote_return_locks set state = 'uncertain_remote' where task_id = 3";
const SQL_Q045: &str = "select pg_get_constraintdef(c.oid) from pg_constraint c
              where c.conrelid = 'spawn_remote_return_locks'::regclass and c.contype = 'c'";
const SQL_Q046: &str = "update spawn_remote_jobs set enqueued_at_ms = $2 where job_id = $1";
const SQL_Q047: &str = "update spawn_remote_jobs set finished_at_ms = $2 where job_id = $1";
const SQL_Q048: &str = "update spawn_remote_jobs set enqueued_at_ms = enqueued_at_ms - 11000
              where job_id = 'gate-spill-0001'";
const SQL_Q049: &str = "update spawn_remote_jobs set enqueued_at_ms = enqueued_at_ms - 11000
              where job_id = 'gate-spill-0002'";
const SQL_Q050: &str = "select kind #> '{detail,record,spill}' from spawn_events
              where kind #>> '{detail,record,type}' = 'remote_job.host_fault'";
const SQL_Q051: &str = "select source, source_event_id from spawn_events
              where execution_id = $1 order by id";
const SQL_Q052: &str = "select message_id, execution_id, task_id from spawn_cost_messages";
const SQL_Q053: &str = "select pg_get_constraintdef(oid) from pg_constraint
                  where conrelid = 'spawn_remote_jobs'::regclass
                    and conname = 'spawn_remote_jobs_kind_check'";
const SQL_Q054: &str = "alter table spawn_remote_jobs drop constraint spawn_remote_jobs_kind_check;
             alter table spawn_remote_jobs add constraint spawn_remote_jobs_kind_check
                 check (kind in ('gate', 'gate_shadow', 'build', 'de_batch'));";
const SQL_Q055: &str =
    "select attended_on from spawn_remote_jobs where job_id = 'agent-kind-00001'";
const SQL_Q056: &str = "select (select state from mission_tasks where id = $1),
                        (select count(*) from spawn_events
                          where kind #>> '{detail,record,type}' = 'task.delivered'
                            and kind #>> '{detail,record,remote_job}' = 'agent-task-000001')";
const SQL_Q057: &str =
    "select spawn_remote_agent_job_problem(jsonb_set($1, '{cost}', $2::text::jsonb))";
const SQL_Q058: &str = "select result ->> 'lease_epoch' from spawn_remote_jobs where job_id = $1";
const SQL_Q059: &str = "select count(*), max(octet_length(message_id)) from spawn_cost_messages
                  where message_id like 'remote:%'";
const SQL_Q060: &str = "select spawn_node_admits($1, $2, j), p.o_cost is not null
                   from spawn_remote_jobs j
                  cross join lateral spawn_node_place($1, $2, $3, '{}'::text[], 0, j) p
                  where j.job_id = $4";
const SQL_Q061: &str =
    "select spawn_node_admits($1, $2, j) from spawn_remote_jobs j where j.job_id = $3";
const SQL_Q062: &str = "select kind #> '{detail,record}' from spawn_events
              where kind #>> '{detail,record,type}' = 'task.reported' order by id desc limit 1";
const SQL_Q063: &str = "select count(*) from spawn_remote_checkpoints where job_id = $1";
const SQL_Q064: &str = "select snapshot_digest, reason, summary, delta_bytes, parent_snapshot_digest \
             from spawn_remote_checkpoints where job_id = $1 and idempotency_key = $2";
const SQL_Q065: &str = "select snapshot_digest from spawn_remote_checkpoints \
             where job_id = $1 and idempotency_key = $2";
const SQL_Q066: &str = "select snapshot from spawn_refs where project = $1 and name = $2";
const SQL_Q067: &str = "select new_snapshot from spawn_ref_log \
             where project = $1 and name = $2 order by seq desc limit 1";
const SQL_Q068: &str = "insert into spawn_snapshots \
                 (id, git_oid, tree, parents, project, state, created_at_ms) \
             values ($1, $2, $3, '{}'::text[], '_remote_checkpoints', \
                     'collected', 1_700_000_000_000)";
const SQL_Q069: &str = "select count(*) from spawn_refs where project = $1 and name = $2";
const SQL_Q070: &str = "select count(*) from spawn_ref_log where project = $1 and name = $2";
const SQL_Q071: &str = "select to_jsonb(j) as j from spawn_remote_jobs j where job_id = $1";
const SQL_Q072: &str = "select spawn_remote_agent_job_problem(to_jsonb(j)) \
               from spawn_remote_jobs j where job_id = $1";
const SQL_Q073: &str = "insert into spawn_remote_checkpoints (job_id, lease_epoch, turn_seq, node_id, snapshot_digest, tree_digest, source_event_id, idempotency_key, recorded_at_ms) values ($1, 1, 1, 'node-chain', 'sha256:' || repeat('a', 64), 'sha256:' || repeat('b', 64), 'evt-' || $1, 'idem-' || $1, spawn_now_ms())";
const SQL_Q074: &str = "select spawn_node_event('control', 'remote_job.recovery_enqueued', jsonb_build_object('old_job_id', $1::text, 'new_job_id', $2::text) || $3::jsonb, 'remote_job:' || $1::text || '>' || $2::text || ':recovery')";
const SQL_Q075: &str = "insert into spawn_remote_jobs (job_id, kind, cell_id, priority, mission_id, task_id, spec, requires, cost, base_commit, excluded_nodes, max_attempts, enqueued_at_ms, queue_deadline_ms, state) select $2::text, 'agent', j.cell_id, j.priority, j.mission_id, j.task_id, case when $3::text is null then j.spec else j.spec || jsonb_build_object('recovered_from_job_id', $3::text) end, j.requires, j.cost, j.base_commit, '{}', j.max_attempts, j.enqueued_at_ms, j.queue_deadline_ms, 'queued' from spawn_remote_jobs j where j.job_id = $1::text";
const SQL_Q076: &str = "select count(*) from spawn_events
              where kind -> 'detail' -> 'record' ->> 'new_job_id' = $1";
const SQL_Q077: &str = "select count(*) from spawn_remote_jobs \
                  where spec ->> 'recovered_from_job_id' = $1";
const SQL_Q078: &str = "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'";
const SQL_Q079: &str = "update mission_missions set pause_event = spawn_now_ms() where id = $1";
const SQL_Q080: &str = "update mission_missions set halted = 'halted by the matrix' where id = $1";
const SQL_Q081: &str = "insert into mission_tasks
                         (mission_id, kind, agent_id, session_id, brief, state,
                          created_by, created_at_ms, updated_at_ms)
                     values ($1, 'ephemeral', $2, $3, 'a delivered sibling of the session',
                             'delivered', 'human', spawn_now_ms(), spawn_now_ms())";
const SQL_Q082: &str = "insert into spawn_remote_return_locks
                         (task_id, job_id, lease_epoch, head, reserved_at_ms,
                          writer_id, fence_token, deadline_ms, state)
                     values ($1, $2, 1, $3, spawn_now_ms(), 'collector-matrix',
                             'fence-matrix', spawn_now_ms() + 60000, 'publishing')";
const SQL_Q083: &str = "update spawn_remote_jobs set attended_on = 'node-matrix' where job_id = $1";
const SQL_Q084: &str = "update spawn_remote_jobs set state = 'queued' where job_id = $1";
const SQL_Q085: &str = "insert into coord_contracts
                 (task, revision, mission, source, digest, contract, event, at_ms)
             values ($1, 1, $2, 'source',
                     'sha256:' || repeat('0', 64), $3::jsonb, 0, spawn_now_ms())";
const SQL_Q086: &str = "update spawn_remote_jobs
                set spec = jsonb_set(
                       jsonb_set(
                           jsonb_set(spec, '{inputs,engine}', to_jsonb('codex'::text)),
                           '{inputs,model}', to_jsonb('codex-gpt-5'::text)),
                       '{timeout_s}', to_jsonb(3600::bigint))
              where job_id = $1";
const SQL_Q087: &str = "update mission_tasks set revisions = 3, updated_at_ms = 1_700_000_000_000
              where id = $1";
const SQL_Q088: &str = "update mission_tasks set updated_at_ms = 1_700_000_001_000 where id = $1";
const SQL_Q089: &str = "update spawn_remote_jobs set spec = spec - 'timeout_s' where job_id = $1";
const SQL_Q090: &str = "update mission_tasks set updated_at_ms = 1_700_000_002_000 where id = $1";
const SQL_Q091: &str = "update mission_tasks set engine = 'codex', model_label = 'codex-gpt-5',
                    model = 'cheap' where id = $1";
const SQL_Q092: &str = "insert into mission_tasks
                 (mission_id, kind, agent_id, session_id, brief, state, created_by,
                  created_at_ms, updated_at_ms)
             values ($1, 'ephemeral', 'agent_sibling_accepted', $2, 'an accepted sibling',
                     'accepted', 'human', spawn_now_ms(), spawn_now_ms())";
const SQL_Q093: &str = "select spawn_task_assign($1, $2, 'w', $3, 'default', false, false, 2, null,
                                          null, null, null, $4)";
const SQL_Q094: &str = "select spawn_task_delivery_submit(k.id, 'spawn-dispatch',
                            'deliver-' || k.id || '-0', k.agent_id, k.session_id,
                            '{\"type\": \"input\", \"text\": \"go\"}'::jsonb)
                   from mission_tasks k where k.id = $1";
const SQL_Q095: &str =
    "update mission_missions set pause_event = null, halted = 'halted by test' where id = $1";
const SQL_Q096: &str = "update mission_missions set halted = null, state = 'done' where id = $1";
const SQL_Q097: &str = "select state, attempts, drain_refunds, excluded_nodes \
               from spawn_remote_jobs where job_id = $1";
const SQL_Q098: &str = "select drain_refunds from spawn_remote_jobs where job_id = $1";
const SQL_Q099: &str = "update spawn_node_state set drained = true where name = 'rc2drain'";
const SQL_Q100: &str = "update spawn_node_state set degraded_spec_sha256 = $1, degraded_build_sha = null \
             where name = 'rc2spec'";
const SQL_Q101: &str = "select count(*) from spawn_events where event_name = 'node.recorded' \
         and kind #>> '{detail,record,type}' = 'node.auto_undegraded'";
const SQL_Q102: &str = "update spawn_node_state set degraded_at_ms = spawn_now_ms() - 2_000_000 \
             where name = 'rc2cool'";
const SQL_Q103: &str = "select auto_undegrade_count from spawn_node_state where name = 'rc2cool'";
const SQL_Q104: &str = "select gate_aborts, gate_abort_due_ms from mission_missions where id = $1";
const SQL_Q105: &str = "select (kind #>> '{detail,record,due_ms}')::bigint from spawn_events \
          where kind #>> '{detail,record,type}' = 'task.gated' \
            and kind #>> '{detail,record,verdict}' = 'aborted' \
          order by id desc limit 1";
const SQL_Q106: &str = "select gate_abort_due_ms from mission_missions where id = $1";
const SQL_Q107: &str =
    "update mission_missions set halted = 'three gate aborts in a row' where id = $1";
const SQL_Q108: &str = "select spawn_source_push_request($1, $2, $3, false, false, null)";
const SQL_Q109: &str = "select halted, auto_resume_count, last_auto_resume_ms \
               from mission_missions where id = $1";
const SQL_Q110: &str = "select halted, auto_resume_count from mission_missions where id = $1";
const SQL_Q111: &str = "select count(*) from spawn_events where kind #>> '{detail,record,type}' = 'task.restarted' \
         and kind #>> '{detail,record,redispatch}' = 'true'";
const SQL_Q112: &str = "select i.indisvalid from pg_index i
               join pg_class c on c.oid = i.indexrelid
               join pg_namespace n on n.oid = c.relnamespace
              where n.nspname = $1 and c.relname = 'spawn_events_dispatch_watermark'";
const SQL_Q113: &str = "select count(*) from spawn_events \
         where event_name = 'node.recorded' \
           and kind #>> '{detail,record,proto}' = 'node-v1' \
           and kind #>> '{detail,record,type}' = $1";
const SQL_Q114: &str =
    "select count(*) from spawn_node_state where name like 'a4n%' and lost_recorded";
const SQL_Q115: &str = "update spawn_node_state set last_beat_ms = spawn_now_ms() - 45000 \
                       where name = 'isoA'";
const SQL_Q116: &str =
    "select count(*) from spawn_node_state where name = 'isoA' and lost_recorded";
const SQL_Q117: &str =
    "select count(*) from spawn_node_state where name = 'isoB' and lost_recorded";
const SQL_Q118: &str = "select grace_until_ms from spawn_remote_jobs where job_id = $1";
const SQL_Q119: &str = "select lease_expires_ms from spawn_remote_jobs where job_id = $1";
const SQL_Q120: &str = "update spawn_node_state set drained = true where name = 'drn'; \
                       update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 1 \
                       where job_id = 'a4-drn-job-001'";
const SQL_Q121: &str = "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 1, attempts = 1 \
             where job_id = 'a4-tried-job-01'";
const SQL_Q122: &str = "select to_jsonb(required_labels) from spawn_remote_jobs where job_id = $1";
const SQL_Q123: &str = "update spawn_remote_jobs \
                set queue_deadline_ms = spawn_now_ms() - 1, \
                    excluded_nodes = array[$1::text] \
              where job_id = $2";
const SQL_Q124: &str = "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 1 \
              where job_id in ('a4-term-cancel-01', 'a4-term-active-01')";

/// A boot id: the counter in its first 16 hex digits.
fn boot(counter: u64) -> String {
    format!("{counter:016x}8796a5b4c3d2e1f0")
}

/// Enroll node `name` with a key made of `seed` and the spec `holds`;
/// returns its node id. Its boot is `boot(1)`, its spec [`SPEC_SHA`].
fn enroll(store: &PostgresStore, name: &str, seed: u8, holds: &Value) -> String {
    enroll_with(
        store,
        name,
        seed,
        &json!({"v": 1, "name": name, "holds": holds}),
    )
}

/// [`enroll`] with the whole `spec`.
fn enroll_with(store: &PostgresStore, name: &str, seed: u8, spec: &Value) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(100); 32];
    store
        .node_enroll_token(name, None, &token, 600_000)
        .expect("a token");
    let enrolled = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll");
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"]
        .as_str()
        .expect("a node id")
        .to_string()
}

/// A gate job of `cost`, needing `requires`.
fn job(id: &str, requires: &[(&str, &str)], cost: &[(&str, i64)]) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"inputs": {}}),
        requires: requires
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        cost: cost
            .iter()
            .map(|(key, value)| ((*key).to_string(), *value))
            .collect(),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

/// A gate job with no requires and the canonical single gate_sandbox cost.
fn gate_job(id: &str) -> RemoteJobSpec {
    job(id, &[], &[("gate_sandbox", 1)])
}

/// A beat body: the node holds `leases` and has results waiting for
/// `pending`, with `slots` gate sandboxes and `tmpfs` MB free.
fn beat(leases: &[(String, i64)], pending: &[(String, i64)], slots: i64, tmpfs: i64) -> Value {
    let list = |pairs: &[(String, i64)]| -> Value {
        pairs
            .iter()
            .map(|(job_id, epoch)| json!({"job_id": job_id, "lease_epoch": epoch}))
            .collect()
    };
    json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
           "capacities": {"gate_sandbox": {"free": slots, "total": slots}},
           "tmpfs_budget_mb": {"free": tmpfs, "total": tmpfs},
           "leases": list(leases), "lease_results_pending": list(pending),
           "warm_bases": [], "edge": "timer"})
}

/// One beat, committed; its answer.
fn beat_once(store: &PostgresStore, node: &str, boot_id: &str, seq: i64, body: &Value) -> Value {
    store
        .node_gw_beat(node, boot_id, seq, body, |_| true)
        .expect("a beat")
        .answer
}

/// The `(job_id, lease_epoch)` of an answer's grants.
fn grants(answer: &Value) -> Vec<(String, i64)> {
    answer["grants"]
        .as_array()
        .expect("grants")
        .iter()
        .map(|grant| {
            (
                grant["job_id"].as_str().expect("job id").to_string(),
                grant["lease_epoch"].as_i64().expect("epoch"),
            )
        })
        .collect()
}

/// A result's metadata, as `spawn_node_gw_result` reads it.
fn result(exit_code: i64, digest: char) -> Value {
    json!({"v": 1, "exit_code": exit_code, "seconds": 3,
           "result_sha256": digest.to_string().repeat(64),
           "log_sha256": "e".repeat(64), "log_bytes": "18"})
}

fn complete(store: &PostgresStore, node: &str, job_id: &str, epoch: i64) {
    let done = store
        .node_gw_result(node, job_id, epoch, &result(6, 'd'), |_| true)
        .expect("a result");
    assert!(done.answer, "{job_id} completes at epoch {epoch}");
}

/// Whether `error` is PostgreSQL's deadlock (40P01).
fn deadlock(error: &StoreError) -> bool {
    format!("{error:?}").contains("(40P01)")
}

/// `call`, and once more after a deadlock (whose transaction rolled back);
/// a second deadlock, or any other error, fails the test. Returns how many
/// deadlocks it met.
fn at_most_one_retry<T>(what: &str, mut call: impl FnMut() -> Result<T, StoreError>) -> usize {
    match call() {
        Ok(_) => 0,
        Err(error) if deadlock(&error) => {
            call().unwrap_or_else(|again| panic!("{what} deadlocked twice: {again:?}"));
            1
        }
        Err(error) => panic!("{what}: {error:?}"),
    }
}

fn state(store: &PostgresStore, job_id: &str) -> spawn_postgres::RemoteJob {
    store
        .remote_job(job_id)
        .expect("read a job")
        .expect("the job")
}

fn node_records(client: &mut Client) -> BTreeMap<String, i64> {
    client
        .query(SQL_Q001, &[])
        .expect("the v1 records")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

// ── Slim Wave 2 compact builders ──────────────────────────────────────────
// File-private extractions of the repeated canonical gateway shapes. Each is
// behaviour-preserving: it issues exactly the same gateway call with the same
// boot id / body the inline sites used, so scenarios state only what differs.

/// The canonical ready idle agent beat: `boot(1)`, `seq`, and
/// [`agent_beat`]'s standard ready body (8 free `agent_claude` slots, 1 TiB
/// L0 tmpfs, no L1 scratch, no held leases).
fn idle_beat(store: &PostgresStore, node: &str, seq: i64) -> Value {
    beat_once(
        store,
        node,
        &boot(1),
        seq,
        &agent_beat("idle", &[], 8, 1_000_000, 0, &[]),
    )
}

/// The canonical R2/R3 recovery-sandbox beat: the cluster spec SHA, 8 free
/// agent slots and no leases, at `boot(1)` and `seq`.
fn r2_idle_beat(store: &PostgresStore, node: &str, spec_sha: &str, seq: i64) -> Value {
    beat_once(store, node, &boot(1), seq, &r2_agent_beat(spec_sha, 8, &[]))
}

/// Send the canonical ready R2 agent beat ([`r2_idle_beat`]) on `node` at
/// `seq` and assert the beat's sole grant is exactly `(job, epoch)`. This
/// folds the repeated `grants(&beat_once(...))` + `assert_eq!` pair used by
/// the R2/R3/R4/R5/R6 recovery clusters.
fn assert_r2_grant(
    store: &PostgresStore,
    node: &str,
    spec_sha: &str,
    seq: i64,
    job: &str,
    epoch: i64,
) {
    let granted = grants(&r2_idle_beat(store, node, spec_sha, seq));
    assert_eq!(granted, vec![(job.to_string(), epoch)]);
}

/// The minimal gate beat used by the reference/strike/sweep clusters: one
/// gate sandbox, zero tmpfs, no leases and no pending results.
fn gate_min_beat(store: &PostgresStore, node: &str, seq: i64) -> Value {
    beat_once(store, node, &boot(1), seq, &beat(&[], &[], 1, 0))
}

/// A committed gateway checkpoint with the standard `ok` answer check. The
/// returned [`Committed`] envelope keeps `.answer`/`.committed` access
/// identical to the inline call; negative/refusal paths still call
/// `node_gw_checkpoint` directly and assert the error.
fn ckpt(
    store: &PostgresStore,
    node: &str,
    job: &str,
    epoch: i64,
    payload: &Value,
    what: &str,
) -> Committed<Value> {
    store
        .node_gw_checkpoint(node, &boot(1), job, epoch, payload, |v| v["ok"] == true)
        .expect(what)
}

/// The fixed checkpoint target `(store, node, job, epoch)`; [`Ck::send`]
/// forwards to [`ckpt`] with the same `what` label and single expect.
struct Ck<'a> {
    store: &'a PostgresStore,
    node: &'a str,
    job: &'a str,
    epoch: i64,
}

/// Build the fixed checkpoint target.
fn ck<'a>(store: &'a PostgresStore, node: &'a str, job: &'a str, epoch: i64) -> Ck<'a> {
    Ck {
        store,
        node,
        job,
        epoch,
    }
}

impl Ck<'_> {
    /// Send a checkpoint at this target with the same `what` label `ckpt` used.
    fn send(&self, payload: &Value, what: &str) -> Committed<Value> {
        ckpt(self.store, self.node, self.job, self.epoch, payload, what)
    }
}

/// A committed gateway CAS-auth call with the standard `ok` answer check;
/// the returned [`Committed`] envelope keeps `.answer`/`.committed` access
/// identical to the inline call.
fn cas_auth(
    store: &PostgresStore,
    node: &str,
    job: &str,
    epoch: i64,
    attended: bool,
    what: &str,
) -> Committed<Value> {
    store
        .node_gw_cas_auth(node, &boot(1), job, epoch, attended, |v| v["ok"] == true)
        .expect(what)
}

/// Scalar `count(*)` over an admin client with the given params, using the
/// same `&[&(dyn ToSql + Sync)]` shape as `Client::query_one` so mixed
/// `&str`/`&String` parameter slices coerce exactly as at inline call sites.
fn count_sql(
    client: &mut Client,
    what: &str,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> i64 {
    client.query_one(sql, params).expect(what).get(0)
}

// ── R2 deep-pass kit ─────────────────────────────────────────────────────
// Shared readers and gateway-call wrappers for the v1-projection, usage and
// agent-result clusters. Each wrapper issues the exact call the inline sites
// did (same `boot(1)`, same predicate, same expect) and returns the same
// value, so every scenario keeps its own assertions and comments.

/// The typed `node_v1` row for `name`, through the same two-stage expect
/// chain (`node_v1` lookup, then the row) every v1 projection site used.
fn v1_row(
    store: &PostgresStore,
    name: &str,
    node_what: &str,
    row_what: &str,
) -> spawn_postgres::NodeV1 {
    store.node_v1(name).expect(node_what).expect(row_what)
}

/// The `nodes_v1()` listing row named `name`; folds the repeated
/// `nodes_v1().expect(...)` + `iter().find(...).expect(name)` pair that
/// every v1 reader-parity assertion repeats.
fn v1_listed(store: &PostgresStore, name: &str) -> spawn_postgres::NodeV1 {
    store
        .nodes_v1()
        .expect("nodes_v1")
        .into_iter()
        .find(|row| row.name == name)
        .expect(name)
}

/// A `node_gw_agent_events` ingest at the canonical `boot(1)` with the
/// standard `ok` answer predicate; returns the committed answer JSON. Both
/// success and business-refusal answers come back through this wrapper (the
/// gateway envelope stays `Ok`; callers assert on the answer fields).
fn agent_events_ok(
    store: &PostgresStore,
    node: &str,
    terminal: &str,
    payload: &Value,
    what: &str,
) -> Value {
    store
        .node_gw_agent_events(node, &boot(1), terminal, payload, |answer| {
            answer["ok"] == true
        })
        .expect(what)
        .answer
}

/// A `node_gw_result` at epoch `epoch` with the standard `|done| *done`
/// answer predicate; returns the committed bool answer. The caller keeps
/// every `assert!` on the accepted/refused value and its message.
fn gw_result_answer(
    store: &PostgresStore,
    node: &str,
    job: &str,
    epoch: i64,
    body: &Value,
    what: &str,
) -> bool {
    store
        .node_gw_result(node, job, epoch, body, |done| *done)
        .expect(what)
        .answer
}

/// The `(job_id, lease_epoch)` pairs of all completed agent jobs in the
/// listing order; folds the repeated `remote_agent_jobs_completed()` +
/// `iter().map(...)` pair-map assertions.
fn agent_completed_pairs(store: &PostgresStore) -> Vec<(String, i64)> {
    store
        .remote_agent_jobs_completed()
        .expect("list")
        .into_iter()
        .map(|job| (job.job_id, job.lease_epoch))
        .collect()
}

/// The job ids held by active remote-job refs (the GC retention set the
/// unjudged-result and epoch-stamp scenarios assert on).
fn active_ref_ids(store: &PostgresStore, what: &str) -> BTreeSet<String> {
    store.active_remote_job_refs().expect(what).job_ids
}

/// The standard single-agent opening shared by the usage/result/GC scenarios:
/// enroll one agent node (`agent_spec(name)` with the seed key), enqueue the
/// agent job `job`, send the canonical ready idle beat at seq 1, and assert
/// the beat's sole grant is exactly `(job, 1)`. Returns the enrolled node id.
/// Scenarios with two jobs, per-job beats or a custom grant message keep
/// their own prelude and grant assertion.
fn agent_granted_once(store: &PostgresStore, node: &str, seed: u8, job: &str) -> String {
    let node_id = enroll_with(store, node, seed, &agent_spec(node));
    store
        .remote_job_enqueue(&agent_job(job, None))
        .expect("enqueue");
    let answer = idle_beat(store, &node_id, 1);
    assert_eq!(grants(&answer), vec![(job.to_string(), 1)]);
    node_id
}
// ── R2-B deep-pass kit ───────────────────────────────────────────────────
// Further file-private extractions of repeated canonical shapes: typed
// scalar reads, the agent-job delivery prelude, admission-table loops,
// two-job grant preludes and mutated bad telemetry beats. Each helper
// issues exactly the calls the inline sites did (same SQL, expect labels,
// boot id and body); scenarios keep every table, assertion and comment.

/// A scalar `query_one` read with the same expect label and param-slice
/// shape as the inline `.query_one(sql, params).expect(what).get(0)` sites.
fn sql_scalar<T>(
    client: &mut Client,
    what: &str,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> T
where
    T: for<'a> postgres::types::FromSql<'a>,
{
    client.query_one(sql, params).expect(what).get(0)
}

/// Set an agent job's task/mission ids and deliver it through the same
/// revision-fence path every inline agent-delivery prelude used: read the
/// task's remote facts, build the fence, and assert the delivery committed.
/// Returns the task's `(revisions, agent_id, session_id)` worker facts so a
/// site that reuses the fence afterwards keeps the exact same value.
fn deliver_agent_job(
    store: &PostgresStore,
    task: i64,
    mission: i64,
    job: &mut RemoteJobSpec,
) -> (i32, String, String) {
    job.task_id = Some(task);
    job.mission_id = Some(mission);
    let worker = worker_of(store, task);
    assert!(
        store
            .task_delivered_remote(task, &worker_fence(&worker), job)
            .expect("delivered")
    );
    worker
}

/// A non-capturing mutation of an agent job for one admission arm.
type AgentChange = fn(&mut RemoteJobSpec);

/// Run every `(case, change)` admission arm: each mutated job must be
/// refused at enqueue (`remote_job_enqueue` returns `Err`), with the case
/// name carried in the panic message. Folds the four identical loop tails
/// that each kept its own `let cases: [(&str, Change); N]` table.
fn assert_agent_admission_arms(store: &PostgresStore, prefix: &str, cases: &[(&str, AgentChange)]) {
    for (n, (case, change)) in cases.iter().enumerate() {
        let mut bad = agent_job(&format!("{prefix}-{n:04}"), None);
        change(&mut bad);
        assert!(store.remote_job_enqueue(&bad).is_err(), "{case}");
    }
}

/// Enroll `node` with `seed` under the canonical agent spec, enqueue the
/// two named agent jobs and send one ready idle beat at seq 1; assert the
/// beat grants exactly both jobs (queue order). Returns the enrolled node id.
fn agent_pair_granted_once(
    store: &PostgresStore,
    node: &str,
    seed: u8,
    first: &str,
    second: &str,
) -> String {
    let node_id = enroll_with(store, node, seed, &agent_spec(node));
    for id in [first, second] {
        store
            .remote_job_enqueue(&agent_job(id, None))
            .expect("enqueue");
    }
    let answer = idle_beat(store, &node_id, 1);
    assert_eq!(grants(&answer).len(), 2, "{answer}");
    node_id
}

/// Build the canonical ready idle agent beat with an empty lease set,
/// overwrite one JSON field with `value`, and send it at `seq`; returns the
/// beat answer so the caller keeps its exact error assertion and message.
fn telemetry_bad_answer(
    store: &PostgresStore,
    node: &str,
    seq: i64,
    field: &str,
    value: &Value,
) -> Value {
    let held: [(String, i64); 0] = [];
    let mut bad = agent_beat("idle", &[], 8, 1_000_000, 0, &held);
    bad[field] = value.clone();
    beat_once(store, node, &boot(1), seq, &bad)
}

// ── Wave 2C compaction kit ────────────────────────────────────────────────
// File-private helpers that collapse the canonical per-test fixture prelude
// and repeated SQL/recovery scaffolding. Result-returning wrappers deliberately
// keep the terminal `.expect(..)` at each call site (same label, same token
// count); the `.unwrap()`-style recovery helpers mirror the unwrap terminals
// already used in those clusters.

/// The canonical per-test fixture prelude in one binding: the owner store,
/// the schema guard and an admin client already pinned to that schema. The
/// tuple's drop order (`client`, then `schema`, then `store`) matches the
/// separate `let (store, schema) = store(..); let mut client = admin(&schema);`
/// sequence every site used.
fn rj_fixture(case: &str) -> (PostgresStore, common::Schema, Client) {
    let (store, schema) = store(case);
    let client = admin(&schema);
    (store, schema, client)
}

/// Add a mission through the canonical `(name, sources, "human")` prelude;
/// the site keeps its own `.expect(..)` label and message.
fn add_mission(store: &PostgresStore, name: &str, sources: &Value) -> Result<i64, StoreError> {
    store.mission_add(name, sources, "human")
}

/// Assign the canonical ephemeral `worker` gate task (`default` model) with
/// the given `brief`; the site keeps its own `.expect(..)` label.
fn gate_task(store: &PostgresStore, mission: i64, brief: &str) -> Result<i64, StoreError> {
    store.task_assign(mission, "ephemeral", "worker", brief, "default")
}

/// Assign an ephemeral task to an explicit `worker` with the default model.
fn ephemeral_task(
    store: &PostgresStore,
    mission: i64,
    worker: &str,
    brief: &str,
) -> Result<i64, StoreError> {
    store.task_assign(mission, "ephemeral", worker, brief, "default")
}

/// Assign the canonical resident `core` task (`default` model) with the given
/// `brief`; the site keeps its own `.expect(..)` label.
fn resident_task(store: &PostgresStore, mission: i64, brief: &str) -> Result<i64, StoreError> {
    store.task_assign(mission, "resident", "core", brief, "default")
}

/// A `remote_job_recover` call carrying the canonical
/// `{"require_lease_expired": true}` opt-in; raw result for the site's own
/// terminal and message.
fn recover_expired(
    store: &PostgresStore,
    old: &str,
    new: &str,
    target: Option<&str>,
) -> Result<Value, StoreError> {
    store.remote_job_recover(old, new, target, &json!({"require_lease_expired": true}))
}

/// Expire a queued job's admission deadline (`queue_deadline_ms` one second in
/// the past) so the blocker reader reports it. Returns the execute result for
/// the site's own `.expect(..)` label.
fn expire_queue_deadline(client: &mut Client, job: &str) -> Result<u64, postgres::Error> {
    client.execute(SQL_Q002, &[&job])
}

/// Mark `node` degraded with three strikes and an aged episode (`age_ms`),
/// snapshotting the build/spec SHAs exactly as the RC2 fixture block did.
/// Returns the execute result for the site's own `.expect(..)` label.
fn degrade_fixture_node(
    client: &mut Client,
    name: &str,
    build_sha: &str,
    spec_sha: &str,
    age_ms: i64,
) -> Result<u64, postgres::Error> {
    client.execute(SQL_Q003, &[&name, &build_sha, &spec_sha, &age_ms])
}

/// Set `degraded = true` for the node named `name`.
fn set_node_degraded(client: &mut Client, name: &str) -> Result<u64, postgres::Error> {
    client.execute(
        "update spawn_node_state set degraded = true where name = $1",
        &[&name],
    )
}

/// Age a node's last heartbeat by `age_ms` so a beat is judged stale.
fn age_node_beat(client: &mut Client, name: &str, age_ms: i64) -> Result<u64, postgres::Error> {
    client.execute(SQL_Q004, &[&name, &age_ms])
}

/// Mark a node's lease-expiry and grace columns in the past for `job`.
fn expire_job_lease_grace(client: &mut Client, job: &str) -> Result<u64, postgres::Error> {
    client.execute(SQL_Q005, &[&job])
}

/// Mark only the grace column in the past for `job` (after the first sweep).
fn expire_job_grace(client: &mut Client, job: &str) -> Result<u64, postgres::Error> {
    client.execute(SQL_Q006, &[&job])
}

/// §5.3's run, step by step: enrollment and a reused token, need_sync and
/// no events from idle beats, capacity, a lost grant given back, renewals
/// and `not_held`, results fenced by epoch and idempotent, a new boot, a
/// stale boot, `take_local`, a strike, the sweep (level-triggered), the
/// owner's drain and revoke.
#[test]
#[allow(clippy::too_many_lines)]
fn the_ledger_behaves_as_the_design_measured_it() {
    let (store, _schema, mut client) = rj_fixture("rj_reference");
    let node = enroll(&store, "n252", 1, &json!({"pg": "16"}));
    let reused = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &[1; 32],
                pubkey: &[101; 32],
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec: &json!({}),
            },
            |_| true,
        )
        .expect("a second enroll");
    assert_eq!(reused.answer["error"], "bad_token", "a token is good once");
    let jobs: Vec<String> = (1..=3)
        .map(|n| format!("gate-00000000000{n}-aaaaaaaa"))
        .collect();
    for id in &jobs {
        // Grants go out `order by priority desc, enqueued_at_ms` with no further tiebreak, and a
        // refunded grant's row moves to the end of the heap: two jobs enqueued in the same
        // millisecond come back in either order. Keep the enqueue times distinct.
        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .remote_job_enqueue(&job(
                id,
                &[("registry", "R1"), ("pg", "16")],
                &[("gate_sandbox", 1), ("tmpfs_mb", 20480)],
            ))
            .expect("enqueue");
    }
    let before = node_records(&mut client);
    let b1 = boot(1);
    let idle = beat_once(&store, &node, &b1, 1, &beat(&[], &[], 4, 262_144));
    assert_eq!(idle["need_sync"], json!({"pg": "16", "registry": "R1"}));
    assert_eq!(grants(&idle), []);
    assert_eq!(idle["next_beat_ms"], 5000, "a queued job: beat often");
    let replay = beat_once(&store, &node, &b1, 1, &json!({}));
    assert_eq!(replay["error"], "replay");
    assert_eq!(
        node_records(&mut client),
        before,
        "idle beats record nothing"
    );

    let spec = json!({"holds": {"pg": "16", "registry": "R1"}});
    let registered = store
        .node_gw_spec(&node, &b1, SPEC_SHA, &spec, |_| true)
        .expect("spec")
        .answer;
    assert_eq!(
        registered["changed"], false,
        "the same digest changes nothing"
    );
    let other = "a".repeat(64);
    let registered = store
        .node_gw_spec(&node, &b1, &other, &spec, |_| true)
        .expect("spec")
        .answer;
    assert_eq!(registered["changed"], true);
    let mut body = beat(&[], &[], 4, 30_000);
    body["spec_sha256"] = json!(other);
    let one = beat_once(&store, &node, &b1, 2, &body);
    assert_eq!(
        grants(&one),
        [(jobs[0].clone(), 1)],
        "only one fits the tmpfs"
    );

    // The next beat does not hold it: the grant was lost and given back, but
    // is deliberately not granted to this node again in the same beat. The
    // two other queued jobs take the answer's two grants instead.
    let mut body = beat(&[], &[], 4, 262_144);
    body["spec_sha256"] = json!(other);
    let lost = beat_once(&store, &node, &b1, 3, &body);
    assert_eq!(grants(&lost), [(jobs[1].clone(), 1), (jobs[2].clone(), 1)]);
    assert_eq!(lost["grants"][0]["needs_baseline"], true);
    assert_eq!(
        state(&store, &jobs[0]).state(),
        RemoteJobState::Queued,
        "the lost job waits for a later beat"
    );

    // A later beat confirms both new leases and may take the lost job back.
    let held = [
        (jobs[1].clone(), 1),
        (jobs[2].clone(), 1),
        ("gate-ghost0000000-aaaaaaaa".to_string(), 9),
    ];
    let mut body = beat(&held, &[], 2, 200_000);
    body["spec_sha256"] = json!(other);
    let renewed = beat_once(&store, &node, &b1, 4, &body);
    assert_eq!(renewed["renewed"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        renewed["fenced"],
        json!([{"job_id": "gate-ghost0000000-aaaaaaaa", "lease_epoch": 9, "reason": "not_held"}])
    );
    assert_eq!(grants(&renewed), [(jobs[0].clone(), 3)]);
    assert_eq!(
        state(&store, &jobs[0]).attempts,
        1,
        "the lost grant is refunded"
    );

    let at = |epoch: i64, metadata: &Value| {
        store
            .node_gw_result(&node, &jobs[0], epoch, metadata, |_| true)
            .expect("a result")
            .answer
    };
    assert!(!at(2, &result(0, 'd')), "a stale epoch is fenced");
    assert!(at(3, &result(0, 'd')), "the current epoch completes");
    assert!(
        at(3, &result(0, 'd')),
        "the same result again is idempotent"
    );
    assert!(!at(3, &result(6, 'f')), "another result is refused");

    // A new boot: the finished job is kept, the running one fenced at once.
    let b2 = boot(2);
    let mut body = beat(
        &[],
        &[(jobs[1].clone(), 1), (jobs[0].clone(), 3)],
        4,
        262_144,
    );
    body["spec_sha256"] = json!(other);
    body["state"] = json!("draining");
    let rebooted = beat_once(&store, &node, &b2, 1, &body);
    assert_eq!(
        rebooted["acked_results"],
        json!([{"job_id": jobs[0], "lease_epoch": 3}])
    );
    assert_eq!(grants(&rebooted), [], "a draining node takes nothing");
    assert_eq!(
        state(&store, &jobs[1]).state(),
        RemoteJobState::ResultPending
    );
    let fenced = state(&store, &jobs[2]);
    assert_eq!(
        (fenced.state(), fenced.lease_epoch),
        (RemoteJobState::Queued, 2)
    );
    let stale = beat_once(&store, &node, &b1, 9, &json!({}));
    assert_eq!(stale["error"], "stale_boot");

    assert!(!store.remote_job_take_local(&jobs[2], 0).expect("take"));
    assert!(store.remote_job_take_local(&jobs[2], 2).expect("take"));
    assert_eq!(
        state(&store, &jobs[2]).state(),
        RemoteJobState::FallbackLocal
    );

    let fault = store
        .remote_job_fault(&jobs[0], 3, "sandbox_never_started", true, FaultNext::Keep)
        .expect("a fault");
    assert_eq!(
        fault,
        FaultOutcome::Applied {
            next: FaultNext::Keep,
            poison: false,
            strike: FaultStrike::new(1),
        }
    );

    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set grace_until_ms = 1 where job_id = '{}';
             update spawn_node_state set last_beat_ms = 1;",
            jobs[1]
        ))
        .expect("age the pending result and the node");
    let swept = store.node_sweep().expect("a sweep");
    assert_eq!((swept.waiting, swept.fenced, swept.lost), (0, 1, 1));
    let again = store.node_sweep().expect("a sweep");
    assert_eq!(
        (again.waiting, again.fenced, again.lost),
        (0, 0, 0),
        "level-triggered"
    );
    let records = node_records(&mut client);
    for (record, count) in [
        ("node.enrolled", 1),
        ("node.lost", 1),
        ("node.spec_registered", 1),
        ("remote_job.completed", 1),
        ("remote_job.host_fault", 1),
        ("remote_job.lease_fenced", 3),
        ("remote_job.leased", 4),
    ] {
        assert_eq!(records.get(record), Some(&count), "{record}: {records:?}");
    }

    assert!(store.node_admin("n252", NodeAction::Drain).expect("drain"));
    assert!(!store.node_admin("n252", NodeAction::Drain).expect("drain"));
    assert!(
        store
            .node_admin("n252", NodeAction::Revoke)
            .expect("revoke")
    );
    let revoked = beat_once(&store, &node, &b2, 2, &json!({}));
    assert_eq!(revoked["error"], "revoked");
    assert!(
        store
            .node_enroll_token("n252", None, &[9; 32], 600_000)
            .is_err(),
        "a revoked name is never enrolled again"
    );
    // No v1 record is a P1 node's.
    assert_eq!(store.nodes().expect("the P1 nodes"), json!([]));
}

/// A grant answer lost on its way to node A is refunded and fenced, but this
/// beat cannot immediately lease the same job to A again. Node B can take the
/// requeued job at once.
#[test]
fn grant_lost_does_not_regrant_in_the_same_beat() {
    let (store, _schema, mut client) = rj_fixture("rj_grant_lost_same_beat");
    let node_a = enroll(&store, "grant-lost-a", 40, &json!({}));
    let node_b = enroll(&store, "grant-lost-b", 41, &json!({}));
    let job_id = "gate-grant-lost-0001";
    store
        .remote_job_enqueue(&job(job_id, &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    assert_eq!(
        grants(&gate_min_beat(&store, &node_a, 1)),
        [(job_id.to_string(), 1)]
    );

    let lost = gate_min_beat(&store, &node_a, 2);
    assert_eq!(grants(&lost), [], "no same-beat re-grant to A: {lost}");
    let requeued = state(&store, job_id);
    assert_eq!(requeued.state(), RemoteJobState::Queued);
    assert_eq!(requeued.attempts, 0, "the lost attempt is refunded");
    let counts: Value = sql_scalar(
        &mut client,
        "the first lost-grant count",
        SQL_Q007,
        &[&job_id],
    );
    assert_eq!(counts.get(node_a.as_str()).and_then(Value::as_i64), Some(1));

    assert_eq!(
        grants(&gate_min_beat(&store, &node_b, 1)),
        [(job_id.to_string(), 3)],
        "B leases the requeued job immediately"
    );
}

/// Three consecutive lost grant answers exclude only that node from that job:
/// they are not host faults and do not degrade the node. A later held lease
/// clears its node's counter, while the already-established exclusion stays.
#[test]
fn repeated_grant_lost_excludes_node_without_strike() {
    let (store, _schema, mut client) = rj_fixture("rj_grant_lost_excludes");
    let node = enroll(&store, "grant-lost-repeat", 42, &json!({}));
    let first = "gate-grant-repeat-0001";
    store
        .remote_job_enqueue(&job(first, &[], &[("gate_sandbox", 1)]))
        .expect("enqueue the repeatedly lost job");

    for seq in 1..=6_i64 {
        let answer = gate_min_beat(&store, &node, seq);
        if seq % 2 == 1 {
            assert_eq!(
                grants(&answer),
                [(first.to_string(), seq)],
                "the later beat may grant again: {answer}"
            );
        } else {
            assert_eq!(grants(&answer), [], "no same-beat re-grant: {answer}");
        }
    }
    let excluded = state(&store, first);
    assert_eq!(excluded.excluded_nodes, vec![node.clone()]);
    assert!(excluded.fault_nodes.is_empty(), "not a job fault");
    let node_row = v1_row(&store, "grant-lost-repeat", "the node", "the row");
    assert_eq!(node_row.host_fault_strikes, 0);
    assert!(!node_row.degraded);
    let counts: Value = sql_scalar(&mut client, "the three lost grants", SQL_Q007, &[&first]);
    assert_eq!(counts.get(node.as_str()).and_then(Value::as_i64), Some(3));
    assert_eq!(
        grants(&gate_min_beat(&store, &node, 7)),
        [],
        "the excluded node is never granted this job again"
    );

    // Build a nonterminal lost-grant count on another job, then distinguish
    // the grant itself from the later beat that confirms the lease is held.
    let second = "gate-grant-reset-0001";
    store
        .remote_job_enqueue(&job(second, &[], &[("gate_sandbox", 1)]))
        .expect("enqueue the counter-reset job");
    assert_eq!(
        grants(&gate_min_beat(&store, &node, 8)),
        [(second.to_string(), 1)]
    );
    assert_eq!(grants(&gate_min_beat(&store, &node, 9)), []);
    assert_eq!(
        grants(&gate_min_beat(&store, &node, 10)),
        [(second.to_string(), 3)]
    );
    let counts: Value = sql_scalar(
        &mut client,
        "a grant alone does not reset the count",
        SQL_Q007,
        &[&second],
    );
    assert_eq!(counts.get(node.as_str()).and_then(Value::as_i64), Some(1));
    let held = beat(&[(second.to_string(), 3)], &[], 1, 0);
    let confirmed = beat_once(&store, &node, &boot(1), 11, &held);
    assert_eq!(grants(&confirmed), []);
    let counts: Value = sql_scalar(
        &mut client,
        "the held lease resets its node's count",
        SQL_Q007,
        &[&second],
    );
    assert!(counts.get(node.as_str()).is_none(), "{counts}");
    let first_counts: Value = sql_scalar(
        &mut client,
        "the other job's terminal count stays",
        SQL_Q007,
        &[&first],
    );
    assert_eq!(
        first_counts.get(node.as_str()).and_then(Value::as_i64),
        Some(3)
    );
    assert_eq!(state(&store, first).excluded_nodes, vec![node.clone()]);
    let node_row = v1_row(&store, "grant-lost-repeat", "the node", "the row");
    assert_eq!((node_row.host_fault_strikes, node_row.degraded), (0, false));
}

/// Verify-then-commit: an answer the gateway does not believe (a bad
/// signature) leaves nothing behind, not even the beat's sequence number.
#[test]
fn a_call_the_gateway_does_not_commit_changes_nothing() {
    let (store, schema) = store("rj_rollback");
    let node = enroll(&store, "n1", 2, &json!({}));
    store
        .remote_job_enqueue(&job("gate-rollback-0001", &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    let refused = store
        .node_gw_beat(&node, &boot(1), 1, &beat(&[], &[], 1, 0), |answer| {
            assert_eq!(grants(answer).len(), 1, "the call itself granted");
            false
        })
        .expect("a beat");
    assert!(!refused.committed);
    assert_eq!(
        state(&store, "gate-rollback-0001").state(),
        RemoteJobState::Queued
    );
    let seq: i64 = sql_scalar(
        &mut admin(&schema),
        "the node",
        "select beat_seq from spawn_node_state where name = 'n1'",
        &[],
    );
    assert_eq!(seq, 0, "the replay window did not move");
    let granted = gate_min_beat(&store, &node, 1);
    assert_eq!(grants(&granted).len(), 1, "the same beat, believed, grants");
}

/// An enrolled node with nothing to do (no lease, no pending result, no
/// queued job in its cell) is still told to beat every 5 s: with ±20%
/// jitter a 30 s idle beat slept past `DEFAULT_QUEUE_WAIT` (30 s), and a
/// wave queued just after it fell back to local (N252 Wave D, task #595).
#[test]
fn an_idle_node_still_beats_every_five_seconds() {
    let (store, _schema, mut client) = rj_fixture("rj_idle_beat");
    let node = enroll(&store, "n252", 21, &json!({"pg": "16"}));
    let queued = count_sql(&mut client, "count the queue", SQL_Q008, &[]);
    assert_eq!(queued, 0, "nothing is queued");
    let b1 = boot(1);
    for seq in 1..=2 {
        let idle = beat_once(&store, &node, &b1, seq, &beat(&[], &[], 4, 262_144));
        assert_eq!(idle["ok"], true, "beat {seq}: {idle}");
        assert_eq!(grants(&idle), [], "beat {seq}: nothing to grant");
        assert_eq!(idle["renewed"], json!([]), "beat {seq}: no lease held");
        assert_eq!(idle["acked_results"], json!([]), "beat {seq}: no result");
        assert_eq!(idle["fenced"], json!([]), "beat {seq}: nothing fenced");
        assert_eq!(
            idle["next_beat_ms"], 5000,
            "beat {seq}: an idle node beats every 5 s, inside the 30 s queue wait"
        );
        assert_eq!(
            idle["lease_ttl_s"], 30,
            "beat {seq}: the compressed default lease TTL is active"
        );
    }
}

/// Two nodes beat at once, again and again, over one queue: SKIP LOCKED
/// hands each job to exactly one of them.
#[test]
fn two_concurrent_beats_of_two_nodes_grant_each_job_once() {
    const JOBS: usize = 40;
    let (store, _schema) = store("rj_two_nodes");
    let nodes = [
        enroll(&store, "na", 3, &json!({})),
        enroll(&store, "nb", 4, &json!({})),
    ];
    for n in 0..JOBS {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-pair-{n:04}")))
            .expect("enqueue");
    }
    let start = Barrier::new(2);
    let granted: Vec<Vec<(String, i64)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = nodes
            .iter()
            .map(|node| {
                let connection = store.new_connection().expect("a connection");
                let start = &start;
                scope.spawn(move || {
                    let mut held: Vec<(String, i64)> = Vec::new();
                    start.wait();
                    for seq in 1..=200 {
                        let answer =
                            beat_once(&connection, node, &boot(1), seq, &beat(&held, &[], 1000, 0));
                        assert_eq!(answer["ok"], true, "{answer}");
                        assert_eq!(answer["fenced"], json!([]), "nothing is lost");
                        let new = grants(&answer);
                        let done = new.is_empty()
                            && connection
                                .remote_job(&format!("gate-pair-{:04}", JOBS - 1))
                                .expect("a job")
                                .is_some_and(|job| job.state() != RemoteJobState::Queued)
                            && (0..JOBS).all(|n| {
                                connection
                                    .remote_job(&format!("gate-pair-{n:04}"))
                                    .expect("a job")
                                    .is_some_and(|job| job.state() != RemoteJobState::Queued)
                            });
                        held.extend(new);
                        if done {
                            break;
                        }
                    }
                    held
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("a beating node"))
            .collect()
    });
    let all: Vec<&(String, i64)> = granted.iter().flatten().collect();
    let distinct: BTreeSet<&str> = all.iter().map(|(job_id, _)| job_id.as_str()).collect();
    assert_eq!(all.len(), JOBS, "every grant is of a job no one else got");
    assert_eq!(distinct.len(), JOBS, "every job granted");
    for (node, held) in nodes.iter().zip(&granted) {
        for (job_id, epoch) in held {
            let job = state(&store, job_id);
            assert_eq!(job.node_id(), Some(node.as_str()), "{job_id}");
            assert_eq!((job.lease_epoch, job.attempts), (*epoch, 1), "{job_id}");
        }
    }
}

/// The owner's sweep and a node's beat, at once, over the same node and
/// leases, many times: both lock the node first, so neither ever needs more
/// than one retry (and, in this order, none).
#[test]
fn an_owner_sweep_racing_a_beat_never_deadlocks_past_one_retry() {
    let (store, _schema, mut client) = rj_fixture("rj_sweep_race");
    let node = enroll(&store, "ns", 5, &json!({}));
    for n in 0..4 {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-race-{n:04}")))
            .expect("enqueue");
    }
    let mut seq = 1;
    let mut held = Vec::new();
    while held.len() < 4 {
        held.extend(grants(&beat_once(
            &store,
            &node,
            &boot(1),
            seq,
            &beat(&held, &[], 4, 0),
        )));
        seq += 1;
    }
    let sweeper = store.new_connection().expect("a connection");
    let beater = store.new_connection().expect("a connection");
    let mut deadlocks = 0;
    for _ in 0..40 {
        // Every lease past its time and the node silent: the sweep has work
        // on exactly the rows the beat renews.
        client.batch_execute(SQL_Q009).expect("expire");
        let start = Barrier::new(2);
        let this_seq = seq;
        seq += 1;
        deadlocks += std::thread::scope(|scope| {
            let sweep = scope.spawn(|| {
                start.wait();
                at_most_one_retry("the sweep", || sweeper.node_sweep())
            });
            let beating = scope.spawn(|| {
                start.wait();
                at_most_one_retry("the beat", || {
                    beater
                        .node_gw_beat(&node, &boot(1), this_seq, &beat(&held, &[], 4, 0), |_| true)
                })
            });
            sweep.join().expect("the sweep") + beating.join().expect("the beat")
        });
    }
    assert_eq!(deadlocks, 0, "one lock order: no deadlock at all");
    for (job_id, epoch) in &held {
        let job = state(&store, job_id);
        assert_eq!(
            job.lease_epoch, *epoch,
            "{job_id}: never fenced (grace not over)"
        );
    }
}

/// A job that faults on a second node is the poison: the first node's
/// strike is given back, the second gets none, and the gate goes local.
#[test]
fn a_job_faulting_on_two_nodes_is_the_poison_and_refunds_the_strike() {
    let (store, _schema) = store("rj_poison");
    let first = enroll(&store, "np1", 6, &json!({}));
    let second = enroll(&store, "np2", 7, &json!({}));
    let id = "gate-poison-0001";
    store
        .remote_job_enqueue(&job(id, &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    let granted = grants(&gate_min_beat(&store, &first, 1));
    assert_eq!(granted, [(id.to_string(), 1)]);
    complete(&store, &first, id, 1);
    let fault = store
        .remote_job_fault(id, 1, "host_fault", true, FaultNext::Queued)
        .expect("a fault");
    assert_eq!(
        fault,
        FaultOutcome::Applied {
            next: FaultNext::Queued,
            poison: false,
            strike: FaultStrike::new(1),
        }
    );
    let excluded = grants(&gate_min_beat(&store, &first, 2));
    assert_eq!(excluded, [], "the node it faulted on is excluded");
    let granted = grants(&gate_min_beat(&store, &second, 1));
    assert_eq!(granted, [(id.to_string(), 3)]);
    complete(&store, &second, id, 3);
    let poison = store
        .remote_job_fault(id, 3, "host_fault", true, FaultNext::Queued)
        .expect("a fault");
    assert_eq!(
        poison,
        FaultOutcome::Applied {
            next: FaultNext::FallbackLocal,
            poison: true,
            strike: None,
        }
    );
    let strikes = |name: &str| v1_row(&store, name, "a node", "the node").host_fault_strikes;
    assert_eq!(
        (strikes("np1"), strikes("np2")),
        (0, 0),
        "neither node is blamed"
    );
    let job = state(&store, id);
    assert_eq!(job.state(), RemoteJobState::FallbackLocal);
    assert_eq!(job.fault_nodes, [first.clone(), second.clone()]);
}

/// Three strikes make a node degraded: no grants until the owner's
/// undrain, which clears them. A completion is judged once.
#[test]
fn three_strikes_degrade_a_node_and_an_undrain_clears_them() {
    let (store, _schema) = store("rj_strikes");
    let node = enroll(&store, "nd", 8, &json!({}));
    for n in 0..4 {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-strike-{n:04}")))
            .expect("enqueue");
    }
    let mut seq = 1;
    for n in 0..3 {
        let id = format!("gate-strike-{n:04}");
        let granted = grants(&gate_min_beat(&store, &node, seq));
        seq += 1;
        assert_eq!(granted, [(id.clone(), 1)]);
        complete(&store, &node, &id, 1);
        let fault = store
            .remote_job_fault(&id, 1, "wrapper_error", true, FaultNext::Keep)
            .expect("a fault");
        assert_eq!(
            fault.strike().map(|s| (s.strikes(), s.degraded())),
            Some((n + 1, n == 2))
        );
        let again = store
            .remote_job_fault(&id, 1, "wrapper_error", true, FaultNext::Keep)
            .expect("a second judging");
        assert_eq!(
            again,
            FaultOutcome::NotApplied,
            "a completion is judged once"
        );
    }
    let row = v1_row(&store, "nd", "a node", "the node");
    assert!(row.degraded);
    assert_eq!(row.host_fault_strikes, 3);
    let refused = gate_min_beat(&store, &node, seq);
    seq += 1;
    assert_eq!(grants(&refused), [], "a degraded node gets no grants");
    assert!(
        store
            .node_admin("nd", NodeAction::Undrain)
            .expect("undrain")
    );
    let row = v1_row(&store, "nd", "a node", "the node");
    assert_eq!((row.degraded, row.host_fault_strikes), (false, 0));
    assert!(
        !store
            .node_admin("nd", NodeAction::Undrain)
            .expect("undrain"),
        "nothing left to undrain"
    );
    let granted = grants(&gate_min_beat(&store, &node, seq));
    assert_eq!(granted, [("gate-strike-0003".to_string(), 1)]);
}

/// A valid run (`spawn_remote_job_valid`) puts the node's strikes back to
/// 0, once per completion, and never clears `degraded`; a job not
/// completed at that epoch, or whose node it excludes, is refused, and only
/// the owner may call it.
#[test]
#[allow(clippy::too_many_lines)]
fn a_valid_run_resets_the_strikes_once_and_leaves_degraded() {
    let (store, schema, mut client) = rj_fixture("rj_valid");
    let node = enroll(&store, "nv", 10, &json!({}));
    for n in 0..5 {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-valid-{n:04}")))
            .expect("enqueue");
    }
    for (seq, n) in (1..).zip(0..4) {
        let id = format!("gate-valid-{n:04}");
        let granted = grants(&gate_min_beat(&store, &node, seq));
        assert_eq!(granted, [(id.clone(), 1)]);
        complete(&store, &node, &id, 1);
    }
    for n in 0..2 {
        let fault = store
            .remote_job_fault(
                &format!("gate-valid-{n:04}"),
                1,
                "wrapper_error",
                true,
                FaultNext::Keep,
            )
            .expect("a fault");
        assert_eq!(fault.strike().map(FaultStrike::strikes), Some(n + 1));
    }
    assert_eq!(
        v1_row(&store, "nv", "a node", "the node").host_fault_strikes,
        2
    );

    // Refused: a faulted job (its node excluded), a wrong epoch, a job not
    // completed. Nothing changes.
    for (id, epoch, why) in [
        ("gate-valid-0000", 1_i64, "excluded"),
        ("gate-valid-0002", 2, "wrong epoch"),
        ("gate-valid-0004", 0, "queued"),
        ("gate-none-000000", 1, "unknown"),
    ] {
        assert!(
            !store.remote_job_valid(id, epoch).expect(why),
            "{why}: {id}"
        );
    }
    assert_eq!(
        v1_row(&store, "nv", "a node", "the node").host_fault_strikes,
        2
    );

    // A valid run: 2 -> 0, the row still completed at the next epoch.
    assert!(store.remote_job_valid("gate-valid-0002", 1).expect("valid"));
    let row = v1_row(&store, "nv", "a node", "the node");
    assert_eq!((row.host_fault_strikes, row.degraded), (0, false));
    let judged = state(&store, "gate-valid-0002");
    assert_eq!(judged.state(), RemoteJobState::Completed);
    assert_eq!(judged.lease_epoch, 2);
    assert!(judged.completion().is_some());
    // Once only: neither a second valid nor a stale fault at the old epoch.
    assert!(
        !store.remote_job_valid("gate-valid-0002", 1).expect("again"),
        "a completion is judged once"
    );
    let stale = store
        .remote_job_fault("gate-valid-0002", 1, "wrapper_error", true, FaultNext::Keep)
        .expect("a stale fault");
    assert_eq!(
        stale,
        FaultOutcome::NotApplied,
        "a fault after a valid judging is refused"
    );
    assert_eq!(
        v1_row(&store, "nv", "a node", "the node").host_fault_strikes,
        0
    );

    // A degraded node's valid run clears its strikes, never `degraded`.
    client.execute(SQL_Q010, &[]).expect("degrade");
    assert!(store.remote_job_valid("gate-valid-0003", 1).expect("valid"));
    let row = v1_row(&store, "nv", "a node", "the node");
    assert_eq!((row.host_fault_strikes, row.degraded), (0, true));
    let answer: Value = client
        .query_one("select spawn_remote_job_valid('gate-valid-0003', 1)", &[])
        .expect("again")
        .get(0);
    assert_eq!(answer, json!({"ok": false}));

    // Only the owner: never the gateway, a reader, a supervisor or PUBLIC.
    for login in ["spawn_node_gateway", "spawn_reader", "spawn_supervisor"] {
        let error = common::as_login(&schema, login)
            .query_one("select spawn_remote_job_valid('gate-valid-0001', 1)", &[])
            .expect_err(login);
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "{login}: {error}"
        );
    }
    let public: bool = sql_scalar(&mut client, "public's privilege", SQL_Q011, &[]);
    assert!(!public, "closed to PUBLIC");
}

/// The integrator's `take_local` at the epoch it read, racing a node's
/// grant and result upload: exactly one of them wins, every time.
#[test]
fn a_result_upload_racing_take_local_has_exactly_one_winner() {
    let (store, _schema) = store("rj_take_local");
    let node = enroll(&store, "nt", 9, &json!({}));
    let uploader = store.new_connection().expect("a connection");
    let integrator = store.new_connection().expect("a connection");
    let (mut remote, mut local) = (0, 0);
    for round in 0..40_i64 {
        let id = format!("gate-take-{round:04}");
        store
            .remote_job_enqueue(&job(&id, &[], &[("gate_sandbox", 1)]))
            .expect("enqueue");
        let read_epoch = state(&store, &id).lease_epoch;
        let start = Barrier::new(2);
        let (node_won, local_won) = std::thread::scope(|scope| {
            let upload = scope.spawn(|| {
                start.wait();
                let answer = gate_min_beat(&uploader, &node, round + 1);
                grants(&answer).into_iter().any(|(job_id, epoch)| {
                    job_id == id
                        && uploader
                            .node_gw_result(&node, &job_id, epoch, &result(0, 'd'), |_| true)
                            .expect("a result")
                            .answer
                })
            });
            let take_back = scope.spawn(|| {
                start.wait();
                integrator
                    .remote_job_take_local(&id, read_epoch)
                    .expect("take local")
            });
            (
                upload.join().expect("upload"),
                take_back.join().expect("take"),
            )
        });
        assert!(node_won != local_won, "round {round}: exactly one winner");
        let job = state(&store, &id);
        if node_won {
            remote += 1;
            assert_eq!(job.state(), RemoteJobState::Completed);
        } else {
            local += 1;
            assert_eq!(job.state(), RemoteJobState::FallbackLocal);
            assert!(
                !store
                    .node_gw_result(&node, &id, read_epoch + 1, &result(0, 'd'), |_| true)
                    .expect("a late result")
                    .answer,
                "a job taken back is never completed by a node"
            );
        }
    }
    assert_eq!(remote + local, 40);
}

/// The gateway's login reaches exactly §4.3's list: the four
/// `spawn_node_gw_*` functions and PUBLIC's surface, which a later PUBLIC
/// grant may not widen silently; no table but `agent_commands`' INSERT (the
/// grant-checked gateway, where it has no grant). It is nobody's caller,
/// and its timeouts are its role's defaults.
#[test]
fn the_gateway_login_reaches_exactly_its_functions_and_no_table() {
    let (_store, schema, mut client) = rj_fixture("rj_gateway_role");
    let role = common::login(&schema, "spawn_node_gateway");
    let functions: Vec<String> = client
        .query(SQL_Q012, &[&role])
        .expect("the reachable functions")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        functions,
        [
            "spawn_experience_int(jsonb)",
            "spawn_gateway_insert()",
            "spawn_gateway_submit(text,text,text,jsonb)",
            "spawn_grant_matches(text,text)",
            "spawn_login_role(text)",
            "spawn_mission_caller()",
            "spawn_node_gw_agent_events(text,text,text,jsonb)",
            "spawn_node_gw_beat(text,text,bigint,jsonb)",
            "spawn_node_gw_cas_auth(text,text,text,bigint,boolean)",
            "spawn_node_gw_checkpoint(text,text,text,bigint,jsonb)",
            "spawn_node_gw_enroll(bytea,bytea,text,text,jsonb)",
            "spawn_node_gw_result(text,text,bigint,jsonb)",
            "spawn_node_gw_result_preflight(text,text,bigint,text)",
            "spawn_node_gw_spec(text,text,text,jsonb)",
            "spawn_now_ms()",
            "spawn_principal()",
            "spawn_read_freshness()",
            "spawn_read_judgements(text)",
            "spawn_read_state()",
            "spawn_read_status()",
            "spawn_read_tasks()",
            "spawn_read_timeline(text)",
            "spawn_source_allowed(text)",
        ],
        "the gateway login's functions (design §4.3)"
    );
    let relations: Vec<String> = client
        .query(SQL_Q013, &[&role])
        .expect("the reachable relations")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(relations, ["agent_commands:INSERT"], "no table privilege");
    let creates: bool = sql_scalar(
        &mut client,
        "schema privilege",
        "select has_schema_privilege($1, current_schema(), 'CREATE')",
        &[&role],
    );
    assert!(!creates);

    // As the login itself.
    let mut gateway = common::as_login(&schema, "spawn_node_gateway");
    let caller: Option<String> = gateway
        .query_one("select spawn_mission_caller()", &[])
        .expect("its caller")
        .get(0);
    assert_eq!(caller, None, "the gateway is nobody's caller");
    for (setting, value) in [
        ("statement_timeout", "5s"),
        ("lock_timeout", "2s"),
        ("idle_in_transaction_session_timeout", "5s"),
    ] {
        let shown: String = gateway
            .query_one(&format!("show {setting}"), &[])
            .expect("a setting")
            .get(0);
        assert_eq!(shown, value, "{setting}");
    }
    for refused in [
        "select * from spawn_node_state",
        "select * from spawn_remote_jobs",
        "select spawn_node_sweep()",
        "select spawn_remote_job_take_local('gate-none-00000', 0)",
        "select spawn_remote_job_valid('gate-none-00000', 0)",
        "select spawn_node_events('[]')",
    ] {
        let error = gateway.query(refused, &[]).expect_err(refused);
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "{refused}"
        );
    }
    let unknown: Value = gateway
        .query_one(
            "select spawn_node_gw_beat($1, $2, 1, '{}')",
            &[&"0".repeat(64), &boot(1)],
        )
        .expect("a beat of an unknown node")
        .get(0);
    assert_eq!(unknown["error"], "unknown_node");
}

/// Everything a migration says about the ledger and the schema: functions
/// (body, settings, rights; a NULL ACL read as the default it means, which
/// some existing objects spell out on a second migration), relations and their rights, columns,
/// constraints, indexes, the gateway login, and the ledger's rows.
fn catalog(client: &mut Client) -> Vec<String> {
    client
        .query(SQL_Q014, &[])
        .expect("the catalog")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// A second migration over a database the ledger has been used in changes
/// nothing: every statement of the S1 block is idempotent.
#[test]
fn a_second_migration_changes_nothing() {
    let (store, _schema, mut client) = rj_fixture("rj_migrate_twice");
    let node = enroll(&store, "nm", 10, &json!({}));
    store
        .remote_job_enqueue(&job("gate-twice-0001", &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    gate_min_beat(&store, &node, 1);
    let before = catalog(&mut client);
    assert!(
        before
            .iter()
            .any(|line| line.starts_with("fn spawn_node_gw_beat(")),
        "the ledger is in the catalog"
    );
    store.migrate().expect("migrate again");
    let after = catalog(&mut client);
    let gone: Vec<&String> = before.iter().filter(|line| !after.contains(line)).collect();
    let new: Vec<&String> = after.iter().filter(|line| !before.contains(line)).collect();
    assert!(
        gone.is_empty() && new.is_empty(),
        "changed: {gone:?} -> {new:?}"
    );
}

/// The schema as it was before PR S1: this file without its S1 block. (The
/// `spawn_node_record` name check stays: plpgsql reads the table only when
/// a join runs, and this test records none.)
fn old_schema() -> String {
    let start = SCHEMA.find(BLOCK_BEGIN).expect("the block's beginning");
    let end = SCHEMA.find(BLOCK_END).expect("the block's end") + BLOCK_END.len();
    format!("{}{}", &SCHEMA[..start], &SCHEMA[end..])
}

/// A database still on the old schema (a rollback, or a reader that lags)
/// refolds a log that holds every new v1 record: `spawn_control_refold`
/// (and the grading fold) read none of them, and rebuild the missions and
/// tasks exactly as the new schema's fold does.
#[test]
#[allow(clippy::too_many_lines)]
fn an_old_schema_refolds_a_log_holding_the_v1_records() {
    let (store, schema, mut client) = rj_fixture("rj_old_refold");
    let mission = add_mission(&store, "Remote", &json!([])).expect("a mission");
    gate_task(&store, mission, "judge it remotely").expect("a task");
    // Every v1 record type.
    let node = enroll(&store, "nr", 11, &json!({}));
    store
        .node_gw_spec(
            &node,
            &boot(1),
            &"a".repeat(64),
            &json!({"holds": {}}),
            |_| true,
        )
        .expect("spec");
    for n in 0..2 {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-old-{n:04}")))
            .expect("enqueue");
    }
    let mut body = beat(&[], &[], 2, 0);
    body["spec_sha256"] = json!("a".repeat(64));
    beat_once(&store, &node, &boot(1), 1, &body);
    complete(&store, &node, "gate-old-0000", 1);
    store
        .remote_job_fault("gate-old-0000", 1, "host_fault", true, FaultNext::Keep)
        .expect("a fault");
    client
        .batch_execute("update spawn_node_state set last_beat_ms = 1")
        .expect("silence");
    store.node_sweep().expect("a sweep: lost");
    beat_once(&store, &node, &boot(2), 1, &body); // back, and a new boot's fence
    store.node_admin("nr", NodeAction::Drain).expect("drain");
    store
        .node_admin("nr", NodeAction::Undrain)
        .expect("undrain");
    store.node_admin("nr", NodeAction::Revoke).expect("revoke");
    let records = node_records(&mut client);
    for record in [
        "node.enrolled",
        "node.spec_registered",
        "node.lost",
        "node.back",
        "node.drained",
        "node.undrained",
        "node.revoked",
        "remote_job.leased",
        "remote_job.completed",
        "remote_job.host_fault",
        "remote_job.lease_fenced",
    ] {
        assert!(
            records.contains_key(record),
            "{record} in the log: {records:?}"
        );
    }

    // The old schema, in a schema of its own, given that log.
    let old = common::Schema::new("rj_old_schema");
    let mut old_client = Client::connect(&common::url(), postgres::NoTls).expect("connect");
    old_client
        .batch_execute(&format!(
            "{}; set search_path to {}",
            spawn_postgres::made_schema_sql(&old),
            &*old
        ))
        .expect("the old schema's schema");
    old_client
        .batch_execute(&old_schema())
        .expect("the old schema applies");
    let present: Option<String> = old_client
        .query_one("select to_regclass('spawn_remote_jobs')::text", &[])
        .expect("regclass")
        .get(0);
    assert_eq!(present, None, "the old schema has no ledger");
    old_client
        .batch_execute(&format!(
            "insert into spawn_events (id, agent_id, session_id, execution_id, source,
                                       source_event_id, kind, session_seq, recorded_at_ms)
             select id, agent_id, session_id, execution_id, source, source_event_id, kind,
                    session_seq, recorded_at_ms
               from {schema}.spawn_events order by id;
             select spawn_control_refold();
             select spawn_grading_refold();",
            schema = &*schema
        ))
        .expect("the old schema refolds the new log");
    client
        .batch_execute("select spawn_control_refold(); select spawn_grading_refold();")
        .expect("the new schema refolds it too");
    let folded = |client: &mut Client| -> Vec<String> {
        client
            .query(SQL_Q015, &[])
            .expect("the folded tables")
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    let new_fold = folded(&mut client);
    assert!(
        new_fold.iter().any(|line| line.starts_with("task ")),
        "{new_fold:?}"
    );
    assert_eq!(
        folded(&mut old_client),
        new_fold,
        "the same fold, old schema or new"
    );
    drop(old_client);
}

/// One name is one node: `spawn_node_record` refuses to join a name the v1
/// ledger holds, and `spawn_node_enroll_token` a name a P1 join holds.
#[test]
fn a_v1_name_is_never_a_p1_node() {
    let (store, _schema) = store("rj_names");
    enroll(&store, "both", 12, &json!({}));
    let joined = store.node_record(&json!({"type": "node.joined", "name": "both",
        "ssh": "host.example", "arch": "x86_64", "os": "linux", "kernel": "6",
        "cores": 4, "mem_total": 1, "disk_free": 1, "cpu_max": null, "mem_max": null,
        "gpu": null, "exit_country": null}));
    let error = joined.expect_err("a v1 name is not joined");
    assert!(
        format!("{error:?}").contains("spawn-node v1 node"),
        "{error:?}"
    );
    store
        .node_record(&json!({"type": "node.joined", "name": "p1only",
            "ssh": "host.example", "arch": "x86_64", "os": "linux", "kernel": "6",
            "cores": 4, "mem_total": 1, "disk_free": 1, "cpu_max": null, "mem_max": null,
            "gpu": null, "exit_country": null}))
        .expect("a P1 join");
    assert!(
        store
            .node_enroll_token("p1only", None, &[13; 32], 600_000)
            .is_err(),
        "a P1 name is not enrolled"
    );
}

#[test]
fn v1_beat_power_projects_into_node_v1_and_nodes_v1() {
    let (store, _schema) = store("rj_beat_power");
    let n1 = enroll(&store, "npow1", 41, &json!({}));
    let n2 = enroll(&store, "npow2", 42, &json!({}));
    let b1 = boot(1);

    assert_eq!(v1_row(&store, "npow1", "node_v1", "row").power, None);

    // Beat without power keeps `power: None`.
    let plain_beat = beat(&[], &[], 2, 1024);
    let ans1 = beat_once(&store, &n1, &b1, 1, &plain_beat);
    assert_eq!(ans1["ok"], true);
    assert_eq!(v1_row(&store, "npow1", "node_v1", "row").power, None);

    // Beat carrying power projects into both `node_v1` and `nodes_v1`.
    let power_payload = json!({
        "on_ac": false,
        "battery_pct": 15,
        "charging": false,
        "remaining_mins": 30
    });
    let mut beat_with_power = beat(&[], &[], 2, 1024);
    beat_with_power["power"] = power_payload.clone();
    let ans2 = beat_once(&store, &n1, &b1, 2, &beat_with_power);
    assert_eq!(ans2["ok"], true);

    let single = v1_row(&store, "npow1", "node_v1", "row");
    assert_eq!(single.power.as_ref(), Some(&power_payload));

    beat_once(&store, &n2, &b1, 1, &plain_beat);
    let listed = store.nodes_v1().expect("nodes_v1");
    assert_eq!(listed.len(), 2);
    let npow1_row = v1_listed(&store, "npow1");
    let npow2_row = v1_listed(&store, "npow2");
    assert_eq!(npow1_row.power.as_ref(), Some(&power_payload));
    assert_eq!(npow2_row.power, None);

    // Subsequent beat with `"power": null` clears projected power back to None.
    let mut beat_null_power = beat(&[], &[], 2, 1024);
    beat_null_power["power"] = Value::Null;
    beat_once(&store, &n1, &b1, 3, &beat_null_power);
    assert_eq!(v1_row(&store, "npow1", "node_v1", "row").power, None);
}

#[test]
fn v1_beat_build_sha_and_node_version_project_into_node_v1_and_nodes_v1() {
    let (store, _schema, mut client) = rj_fixture("rj_beat_build");
    let n1 = enroll(&store, "nbld1", 51, &json!({}));
    let n2 = enroll(&store, "nbld2", 52, &json!({}));
    let b1 = boot(1);
    let sha = "0123456789abcdef0123456789abcdef01234567";

    // Before any beat, and after a beat from a daemon that sends neither.
    let row = v1_row(&store, "nbld1", "node_v1", "row");
    assert_eq!((row.build_sha, row.node_version), (None, None));
    assert_eq!(
        beat_once(&store, &n1, &b1, 1, &beat(&[], &[], 2, 1024))["ok"],
        true
    );
    let row = v1_row(&store, "nbld1", "node_v1", "row");
    assert_eq!((row.build_sha, row.node_version), (None, None));

    // A beat carrying both projects into node_v1 and nodes_v1.
    let mut with_build = beat(&[], &[], 2, 1024);
    with_build["build_sha"] = json!(sha);
    with_build["node_version"] = json!("0.1.0");
    assert_eq!(beat_once(&store, &n1, &b1, 2, &with_build)["ok"], true);
    let row = v1_row(&store, "nbld1", "node_v1", "row");
    assert_eq!(row.build_sha.as_deref(), Some(sha));
    assert_eq!(row.node_version.as_deref(), Some("0.1.0"));
    beat_once(&store, &n2, &b1, 1, &beat(&[], &[], 2, 1024));
    let one = v1_listed(&store, "nbld1");
    let two = v1_listed(&store, "nbld2");
    assert_eq!(one.build_sha.as_deref(), Some(sha));
    assert_eq!(one.node_version.as_deref(), Some("0.1.0"));
    assert_eq!(
        (two.build_sha.as_deref(), two.node_version.as_deref()),
        (None, None)
    );

    // A stored beat holding malformed values (written around the gateway,
    // which refuses them) reads as none, never as the bad text.
    for (bad_sha, bad_version) in [
        (json!("ABCDEF0"), json!("0.1.0\n")),
        (json!("abc12"), json!("x".repeat(65))),
        (json!(1_234_567), json!(["0.1.0"])),
        (json!("g".repeat(40)), json!("")),
    ] {
        client
            .execute(SQL_Q016, &[&bad_sha, &bad_version])
            .expect("write a malformed beat");
        let row = v1_row(&store, "nbld1", "node_v1", "row");
        assert_eq!(
            (row.build_sha, row.node_version),
            (None, None),
            "{bad_sha} {bad_version}"
        );
        let one = v1_listed(&store, "nbld1");
        assert_eq!(
            (one.build_sha.as_deref(), one.node_version.as_deref()),
            (None, None)
        );
    }

    // A later beat without them clears them.
    assert_eq!(
        beat_once(&store, &n1, &b1, 3, &beat(&[], &[], 2, 1024))["ok"],
        true
    );
    let row = v1_row(&store, "nbld1", "node_v1", "row");
    assert_eq!((row.build_sha, row.node_version), (None, None));
}

#[test]
fn v1_beat_memory_bytes_project_into_node_v1_and_nodes_v1() {
    let (store, _schema, mut client) = rj_fixture("rj_beat_memory");
    let n1 = enroll(&store, "nmem1", 71, &json!({}));
    let b1 = boot(1);
    let memory = |row: &spawn_postgres::NodeV1| (row.mem_total_bytes, row.mem_avail_bytes);

    // A daemon that sends no memory block reads as none.
    assert_eq!(
        beat_once(&store, &n1, &b1, 1, &beat(&[], &[], 2, 1024))["ok"],
        true
    );
    let row = v1_row(&store, "nmem1", "node_v1", "row");
    assert_eq!(memory(&row), (None, None));

    // The flat memory block projects into node_v1 and nodes_v1.
    let total: u64 = 2_162_164_400_128;
    let avail: u64 = 2_138_391_445_504;
    let mut with_memory = beat(&[], &[], 2, 1024);
    with_memory["mem_total_bytes"] = json!(total);
    with_memory["mem_avail_bytes"] = json!(avail);
    with_memory["ephemeral_ram_budget_bytes"] = json!(0);
    with_memory["mem_available_mb"] = json!(avail / (1024 * 1024));
    assert_eq!(beat_once(&store, &n1, &b1, 2, &with_memory)["ok"], true);
    let row = v1_row(&store, "nmem1", "node_v1", "row");
    assert_eq!(memory(&row), (Some(total), Some(avail)));
    let one = v1_listed(&store, "nmem1");
    assert_eq!(memory(&one), (Some(total), Some(avail)));

    // Malformed values (written around the gateway) read as none.
    for bad in [json!(-1), json!(1.5), json!("2162164400128"), json!([1])] {
        client
            .execute(SQL_Q017, &[&bad])
            .expect("write a malformed beat");
        let row = v1_row(&store, "nmem1", "node_v1", "row");
        assert_eq!(memory(&row), (None, None), "{bad}");
    }
}

#[test]
fn v1_beat_disks_and_ram_budget_project_into_node_v1_and_nodes_v1() {
    let (store, _schema, mut client) = rj_fixture("rj_beat_disks");
    let n1 = enroll(&store, "ndisk1", 72, &json!({}));
    let b1 = boot(1);

    assert_eq!(
        beat_once(&store, &n1, &b1, 1, &beat(&[], &[], 2, 1024))["ok"],
        true
    );
    let row = v1_row(&store, "ndisk1", "node_v1", "row");
    assert_eq!(row.ephemeral_ram_budget_bytes, None);
    assert!(row.disks.is_empty());

    let mut with_disks = beat(&[], &[], 2, 1024);
    let total_mem: u64 = 2_163_903_508_480;
    let avail_mem: u64 = 2_136_529_235_968;
    let budget: u64 = 1_595_553_357_824;
    with_disks["mem_total_bytes"] = json!(total_mem);
    with_disks["mem_avail_bytes"] = json!(avail_mem);
    with_disks["ephemeral_ram_budget_bytes"] = json!(budget);
    with_disks["disks"] = json!([
        {
            "mount_point": "/",
            "fs_type": "ext4",
            "role": "root",
            "total_bytes": 106_300_440_576_u64,
            "avail_bytes": 48_318_382_080_u64,
            "used_pct": 55
        },
        {
            "mount_point": "/data00",
            "fs_type": "xfs",
            "role": "data",
            "total_bytes": 3_840_774_504_448_u64,
            "avail_bytes": 1_649_267_441_664_u64,
            "used_pct": 57
        },
        {
            "mount_point": "/data01",
            "fs_type": "xfs",
            "role": "data",
            "total_bytes": 3_840_774_504_448_u64,
            "avail_bytes": 3_298_534_883_328_u64,
            "used_pct": 14
        },
        {
            "mount_point": "/dev/shm",
            "fs_type": "tmpfs",
            "role": "memory",
            "total_bytes": 1_081_951_754_240_u64,
            "avail_bytes": 1_081_951_754_240_u64,
            "used_pct": 0
        }
    ]);
    assert_eq!(beat_once(&store, &n1, &b1, 2, &with_disks)["ok"], true);
    let row = v1_row(&store, "ndisk1", "node_v1", "row");
    assert_eq!(row.ephemeral_ram_budget_bytes, Some(budget));
    assert_eq!(row.disks.len(), 4);
    assert_eq!(row.disks[0].mount_point, "/");
    assert_eq!(row.disks[1].mount_point, "/data00");
    assert_eq!(row.disks[2].mount_point, "/data01");
    assert_eq!(row.disks[3].role, spawn_postgres::NodeDiskRole::Memory);
    let one = v1_listed(&store, "ndisk1");
    assert_eq!(one.disks, row.disks);

    // Malformed entries written around the gateway are dropped cleanly without crashing SQL casts.
    client
        .execute(
            SQL_Q018,
            &[&json!([
                "not-an-object",
                {"mount_point": "relative", "fs_type": "ext4", "role": "root", "total_bytes": 100, "avail_bytes": 50, "used_pct": 50},
                {"mount_point": "/badrole", "fs_type": "ext4", "role": "nvme", "total_bytes": 100, "avail_bytes": 50, "used_pct": 50},
                {"mount_point": "/overflow", "fs_type": "ext4", "role": "data", "total_bytes": 100, "avail_bytes": 101, "used_pct": 50},
                {"mount_point": "/pct", "fs_type": "ext4", "role": "data", "total_bytes": 100, "avail_bytes": 50, "used_pct": 101},
                {"mount_point": "/nan", "fs_type": "ext4", "role": "data", "total_bytes": "bad", "avail_bytes": 50, "used_pct": 10},
                {"mount_point": "/valid", "fs_type": "xfs", "role": "data", "read_only": true, "total_bytes": 1000, "avail_bytes": 400, "used_pct": 60}
            ])],
        )
        .expect("write malformed disks");
    let row = v1_row(&store, "ndisk1", "node_v1", "row");
    assert_eq!(row.ephemeral_ram_budget_bytes, None);
    assert_eq!(row.disks.len(), 1);
    assert_eq!(row.disks[0].mount_point, "/valid");
    assert!(row.disks[0].read_only);
}

#[test]
#[allow(clippy::too_many_lines)] // every beat shape, read through both readers
fn v1_beat_readiness_and_scratch_project_into_node_v1_and_nodes_v1() {
    let (store, _schema, mut client) = rj_fixture("rj_beat_readiness");
    let n1 = enroll(&store, "nrdy1", 81, &json!({}));
    let b1 = boot(1);
    let readiness = |row: &spawn_postgres::NodeV1| {
        (
            row.unready_reasons.clone(),
            row.root_disk_misuse,
            row.scratch_free_mb,
            row.scratch_total_mb,
        )
    };

    // Before any beat, and after a beat without them: ready, no advisory.
    let row = v1_row(&store, "nrdy1", "node_v1", "row");
    assert_eq!(readiness(&row), (Vec::new(), false, None, None));
    assert_eq!(
        beat_once(&store, &n1, &b1, 1, &beat(&[], &[], 2, 1024))["ok"],
        true
    );
    let row = v1_row(&store, "nrdy1", "node_v1", "row");
    assert_eq!(readiness(&row), (Vec::new(), false, None, None));

    // Stored beats (written around the gateway) with every shape: only
    // snake-case reasons, sorted and distinct; the advisory only as an
    // object; scratch only as non-negative integers.
    for (reasons, misuse, scratch, want) in [
        (
            json!(["mem_low", "disk_low_root", "mem_low"]),
            json!({"mount": "/", "bytes": 1}),
            json!({"free": 7, "total": 9}),
            (
                vec!["disk_low_root".to_string(), "mem_low".to_string()],
                true,
                Some(7),
                Some(9),
            ),
        ),
        (
            json!([
                "Mem Low",
                5,
                1.5,
                null,
                true,
                false,
                {"a": 1},
                ["mem_low"],
                "x".repeat(40),
                "executor_missing"
            ]),
            json!(true),
            json!({"free": -1, "total": 1.5}),
            (vec!["executor_missing".to_string()], false, None, None),
        ),
        (
            json!("mem_low"),
            json!(["/"]),
            json!("7"),
            (Vec::new(), false, None, None),
        ),
        (
            json!([]),
            Value::Null,
            json!({"free": 0, "total": 0}),
            (Vec::new(), false, Some(0), Some(0)),
        ),
    ] {
        client
            .execute(SQL_Q019, &[&reasons, &misuse, &scratch])
            .expect("write a beat");
        let row = v1_row(&store, "nrdy1", "node_v1", "row");
        assert_eq!(readiness(&row), want, "{reasons} {misuse} {scratch}");
        let one = v1_listed(&store, "nrdy1");
        assert_eq!(readiness(&one), want, "{reasons} {misuse} {scratch}");
    }

    // The beat's state, as the node said it; `unknown` when it said none.
    let row = v1_row(&store, "nrdy1", "node_v1", "row");
    assert_eq!(row.beat_state.as_deref(), Some("idle"));
    assert!(row.spec_matched, "the beat names the ledger's spec");
    // A beat naming another spec (the grant's `v_need_spec`): not matched,
    // in node_v1 and nodes_v1 alike.
    let mut other_spec = beat(&[], &[], 2, 1024);
    other_spec["spec_sha256"] = json!("c".repeat(64));
    beat_once(&store, &n1, &b1, 2, &other_spec);
    let row = v1_row(&store, "nrdy1", "node_v1", "row");
    assert!(!row.spec_matched);
    let one = v1_listed(&store, "nrdy1");
    assert!(!one.spec_matched);
    let mut draining = beat(&[], &[], 2, 1024);
    draining["state"] = json!("draining");
    assert_eq!(beat_once(&store, &n1, &b1, 3, &draining)["ok"], true);
    let row = v1_row(&store, "nrdy1", "node_v1", "row");
    assert_eq!(row.beat_state.as_deref(), Some("draining"));
    assert!(row.spec_matched, "the spec is the ledger's again");
    assert!(row.unready_reasons.is_empty(), "self-draining, no reason");
    for bad in [json!(7), json!("Draining Now"), Value::Null] {
        client
            .execute(SQL_Q020, &[&bad])
            .expect("write a beat state");
        let row = v1_row(&store, "nrdy1", "node_v1", "row");
        assert_eq!(row.beat_state.as_deref(), Some("unknown"), "{bad}");
    }

    // No beat object at all (null, or not an object): no beat state, ready,
    // no advisory.
    for (sql, what) in [
        (
            "update spawn_node_state set beat = null where name = 'nrdy1'",
            "null",
        ),
        (
            "update spawn_node_state set beat = '[1]'::jsonb where name = 'nrdy1'",
            "array",
        ),
    ] {
        client.execute(sql, &[]).expect("clear the beat");
        let row = v1_row(&store, "nrdy1", "node_v1", "row");
        assert_eq!(row.beat_state, None, "{what}");
        assert!(!row.spec_matched, "no beat names no spec: {what}");
        assert_eq!(readiness(&row), (Vec::new(), false, None, None), "{what}");
        let one = v1_listed(&store, "nrdy1");
        assert_eq!(one.beat_state, None, "{what}");
    }
}

/// A node with only an enrollment token (`pending`: no spec and no beat,
/// both null) has not matched any spec, through either reader.
#[test]
fn a_pending_node_never_beat_has_no_matched_spec() {
    let (store, _schema) = store("rj_pending_spec");
    store
        .node_enroll_token("npend1", None, &[91; 32], 600_000)
        .expect("a token");
    let row = v1_row(&store, "npend1", "node_v1", "row");
    assert_eq!(row.status, NodeStatus::Pending);
    assert_eq!(
        (row.spec_sha256.as_deref(), row.beat_state.as_deref()),
        (None, None)
    );
    assert!(!row.spec_matched, "node_v1");
    let one = v1_listed(&store, "npend1");
    assert!(!one.spec_matched, "nodes_v1");
    assert_eq!(one.beat_state, None);
}

#[test]
fn spawn_reader_reads_nodes_v1_with_build_sha_and_node_version_without_secrets() {
    let (store, schema) = store("rj_reader_nodes_v1");
    let n1 = enroll(&store, "n252", 61, &json!({}));
    let b1 = boot(1);
    let sha = "abcdef0123456789abcdef0123456789abcdef01";
    let mut with_telemetry = beat(&[], &[], 4, 2048);
    with_telemetry["build_sha"] = json!(sha);
    with_telemetry["node_version"] = json!("0.1.0");
    with_telemetry["power"] = json!({
        "on_ac": true,
        "battery_pct": 100,
        "charging": false,
        "remaining_mins": null
    });
    assert_eq!(beat_once(&store, &n1, &b1, 1, &with_telemetry)["ok"], true);

    let reader_url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
            .expect("spawn_reader url");
    let reader = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("connect as spawn_reader");
    let listed = reader.nodes_v1().expect("spawn_reader nodes_v1");
    let node = listed.iter().find(|n| n.name == "n252").expect("n252");
    assert_eq!(node.status, NodeStatus::Active);
    assert_eq!(node.host_fault_strikes, 0);
    assert!(node.last_beat_ms.is_some());
    assert_eq!(node.build_sha.as_deref(), Some(sha));
    assert_eq!(node.node_version.as_deref(), Some("0.1.0"));
    assert_eq!(
        node.power.as_ref().and_then(|p| p["on_ac"].as_bool()),
        Some(true)
    );
}

#[test]
fn adt_decoders_enforce_node_status_and_remote_job_progress_invariants() {
    let (store, _schema, mut client) = rj_fixture("rj_adt_invariants");
    let token: [u8; 32] = [9u8; 32];
    store
        .node_enroll_token("n_pending", Some("c0"), &token, 60_000)
        .expect("enroll token");
    let pending = store.node_v1("n_pending").unwrap().unwrap();
    assert_eq!(
        (pending.status, &pending.node_id),
        (NodeStatus::Pending, &None)
    );

    let n1 = enroll(&store, "n_active", 21, &json!({}));
    assert_eq!(
        store.node_v1("n_active").unwrap().unwrap().status,
        NodeStatus::Active
    );

    let shadow_id = "shadow-adt-0001";
    let mut spec = job(shadow_id, &[], &[("gate_sandbox", 1)]);
    spec.kind = RemoteJobKind::GateShadow;
    spec.max_attempts = Some(1);
    store.remote_job_enqueue(&spec).expect("enqueue shadow");
    assert!(matches!(
        state(&store, shadow_id).progress,
        RemoteJobProgress::Queued { .. }
    ));

    let grants_out = grants(&gate_min_beat(&store, &n1, 1));
    assert_eq!(grants_out, [(shadow_id.to_string(), 1)]);
    assert!(matches!(
        state(&store, shadow_id).progress,
        RemoteJobProgress::Leased { .. }
    ));

    // Expire -> ResultPending -> Cancelled on fence because gate_shadow max_attempts == 1.
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set lease_expires_ms = 1 where job_id = '{shadow_id}';"
        ))
        .unwrap();
    store.node_sweep().unwrap();
    assert!(matches!(
        state(&store, shadow_id).progress,
        RemoteJobProgress::ResultPending { .. }
    ));
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set grace_until_ms = 1 where job_id = '{shadow_id}';"
        ))
        .unwrap();
    store.node_sweep().unwrap();
    assert_eq!(state(&store, shadow_id).state(), RemoteJobState::Cancelled);

    store.node_admin("n_pending", NodeAction::Revoke).unwrap();
    assert_eq!(
        store.node_v1("n_pending").unwrap().unwrap().status,
        NodeStatus::Revoked
    );

    // Inject an illegal queued row carrying stale lease_expires_ms and verify decode fails closed.
    let bad_id = "gate-adt-bad-01";
    store
        .remote_job_enqueue(&job(bad_id, &[], &[("gate_sandbox", 1)]))
        .unwrap();
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set lease_expires_ms = 999 where job_id = '{bad_id}';"
        ))
        .unwrap();
    assert!(matches!(
        store.remote_job(bad_id),
        Err(StoreError::Backend(_))
    ));
}

#[test]
fn node_gw_agent_events_persists_under_node_prefix_and_enforces_isolation() {
    use spawn_core::event::{EventKind, GlobalPosition};
    use spawn_core::port::EventLog;

    let (owner, schema) = store("rj_node_agent_events");
    let node = enroll(&owner, "n_obs", 22, &json!({}));
    let gw_url = spawn_postgres::role_url_with_passfile(
        &common::schema_url(&schema),
        "spawn_node_gateway",
        None,
    )
    .expect("gateway url");
    let gw =
        PostgresStore::connect_with_options(&gw_url, &spawn_postgres::ConnectOptions::default())
            .expect("gateway connect");
    let spoof_payload = json!({
        "events": [{
            "source_event_id": "node-obs-1",
            "kind": {
                "name": "agent.observed",
                "detail": {
                    "terminal_address": "other/t99",
                    "managed_session_id": "session_forged",
                    "engine": "claude",
                    "fidelity": "session_enriched",
                    "origins": ["native_session"],
                    "event_kind": "tool_started",
                    "summary": "ran check",
                    "metadata": {}
                }
            }
        }]
    });
    let first = gw
        .node_gw_agent_events(&node, &boot(1), "t7", &spoof_payload, |a| a["ok"] == true)
        .expect("gw ingest");
    assert!(first.committed);
    assert_eq!(first.answer["terminal_address"], "n_obs/t7");
    assert_eq!(first.answer["inserted"], 1);
    assert_eq!(first.answer["deduplicated"], 0);

    let replay = gw
        .node_gw_agent_events(&node, &boot(1), "t7", &spoof_payload, |a| a["ok"] == true)
        .expect("gw replay");
    assert_eq!(replay.answer["inserted"], 0);
    assert_eq!(replay.answer["deduplicated"], 1);

    for bad_terminal in [
        "other/t7",
        "-t1",
        ".t1",
        "_t1",
        "\u{00a0}t1",
        "t1\u{2028}x",
        "t1\u{202e}x",
    ] {
        let bad_term = gw
            .node_gw_agent_events(&node, &boot(1), bad_terminal, &spoof_payload, |a| {
                a["ok"] == true
            })
            .expect("invalid terminal refused");
        assert!(!bad_term.committed, "{bad_terminal:?}");
        assert_eq!(bad_term.answer["error"], "bad_request", "{bad_terminal:?}");
    }

    let stale = gw
        .node_gw_agent_events(&node, &boot(9), "t7", &spoof_payload, |a| a["ok"] == true)
        .expect("stale boot refused");
    assert_eq!(stale.answer["error"], "stale_boot");

    let mut reader = common::as_login(&schema, "spawn_reader");
    let denied = reader
        .query_one(
            "select spawn_node_gw_agent_events($1, $2, 't7', $3)",
            &[&node, &boot(1), &spoof_payload],
        )
        .expect_err("reader cannot call gw agent_events");
    assert_eq!(
        denied.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
    );

    let all = owner
        .read_global(GlobalPosition::default(), 50)
        .expect("read events");
    let obs = all
        .into_iter()
        .find(|e| matches!(e.event.kind, EventKind::AgentObserved { .. }))
        .expect("persisted observation");
    match obs.event.kind {
        EventKind::AgentObserved {
            terminal_address,
            managed_session_id,
            ..
        } => {
            assert_eq!(terminal_address, "n_obs/t7");
            assert_eq!(managed_session_id, None);
        }
        other => panic!("unexpected event {other:?}"),
    }
}

fn mttr_job(job_id: &str) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"inputs": {}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::new(),
        base_commit: None,
        max_attempts: Some(1),
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

fn beat_and_ensure_spec(store: &PostgresStore, node: &str, seq: i64) -> Value {
    let ans = beat_once(store, node, &boot(1), seq, &beat(&[], &[], 0, 0));
    if ans["need_spec"] == true {
        store
            .node_gw_spec(node, &boot(1), SPEC_SHA, &json!({"holds": {}}), |_| true)
            .expect("node spec");
    }
    ans
}

fn assert_failover_policy_tuning_and_rbac(
    owner: &PostgresStore,
    schema: &common::Schema,
    healthy: &str,
) {
    let tuned = owner
        .set_node_failover_policy(15_000, 20_000, 10_000)
        .expect("tune policy");
    assert_eq!(
        (tuned.lost_ms, tuned.lease_ttl_ms, tuned.grace_ms),
        (15_000, 20_000, 10_000)
    );
    let h2 = beat_once(owner, healthy, &boot(1), 2, &beat(&[], &[], 0, 0));
    assert_eq!(h2["lease_ttl_s"], 20);

    for (l, t, g) in [
        (9_999, 20_000, 10_000),
        (15_000, 14_999, 10_000),
        (15_000, 20_000, 4_999),
        (300_001, 20_000, 10_000),
    ] {
        assert!(
            owner.set_node_failover_policy(l, t, g).is_err(),
            "{l}/{t}/{g}"
        );
    }
    let gw_url = spawn_postgres::role_url_with_passfile(
        &common::schema_url(schema),
        "spawn_node_gateway",
        None,
    )
    .expect("gw url");
    let gw =
        PostgresStore::connect_with_options(&gw_url, &spawn_postgres::ConnectOptions::default())
            .expect("gw connect");
    assert!(gw.set_node_failover_policy(15_000, 20_000, 10_000).is_err());
    let mut reader = common::as_login(schema, "spawn_reader");
    let denied = reader
        .query_one(
            "select spawn_node_set_failover_policy(15000, 20000, 10000)",
            &[],
        )
        .expect_err("reader denied");
    assert_eq!(
        denied.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
    );
}

#[test]
fn node_failover_policy_compresses_mttr_allows_owner_tuning_and_spares_healthy_nodes() {
    let (owner, schema, mut client) = rj_fixture("rj_failover_policy");
    assert_eq!(
        owner.node_failover_policy().expect("default policy"),
        spawn_postgres::NodeFailoverPolicy {
            lost_ms: 30_000,
            lease_ttl_ms: 30_000,
            grace_ms: 30_000,
            updated_at_ms: 0,
        }
    );

    let healthy = enroll(&owner, "n_healthy", 23, &json!({}));
    let dead = enroll(&owner, "n_dead", 24, &json!({}));
    assert_eq!(beat_and_ensure_spec(&owner, &healthy, 1)["lease_ttl_s"], 30);
    assert_eq!(beat_and_ensure_spec(&owner, &dead, 1)["lease_ttl_s"], 30);

    owner
        .remote_job_enqueue(&mttr_job("job-mttr-0001"))
        .expect("enqueue mttr job");
    let granted = beat_once(&owner, &dead, &boot(1), 2, &beat(&[], &[], 1, 1000));
    assert_eq!(granted["lease_ttl_s"], 30);
    assert_eq!(grants(&granted), vec![("job-mttr-0001".to_string(), 1)]);

    client
        .batch_execute(SQL_Q021)
        .expect("advance silent and lease expiry clocks");

    let first = owner.node_sweep().expect("first sweep");
    assert_eq!((first.lost, first.waiting, first.fenced), (1, 1, 0));

    let healthy_lost: bool = client.query_one(SQL_Q022, &[]).expect("healthy row").get(0);
    assert!(
        !healthy_lost,
        "healthy node inside 30s must not be marked lost"
    );

    let job_row = client.query_one(SQL_Q023, &[]).expect("job row");
    assert_eq!(job_row.get::<_, String>(0), "result_pending");
    assert!(
        job_row.get::<_, i64>(1) <= 35_000,
        "grace should be ~30s, not 180s"
    );

    client.batch_execute(SQL_Q024).expect("expire grace");
    let second = owner.node_sweep().expect("second sweep");
    assert_eq!((second.lost, second.fenced), (0, 1));

    assert_failover_policy_tuning_and_rbac(&owner, &schema, &healthy);
}

#[test]
fn result_pending_grace_renews_while_live_up_to_bounded_cap() {
    let (owner, _schema, mut client) = rj_fixture("rj_grace_renew");
    let node = enroll(&owner, "n_grace", 25, &json!({}));
    assert_eq!(beat_and_ensure_spec(&owner, &node, 1)["lease_ttl_s"], 30);

    owner
        .remote_job_enqueue(&mttr_job("job-grace-0001"))
        .expect("enqueue");
    let granted = beat_once(&owner, &node, &boot(1), 2, &beat(&[], &[], 1, 1000));
    let epoch = grants(&granted)[0].1;

    let pending_beat = beat(&[], &[("job-grace-0001".to_string(), epoch)], 0, 0);
    beat_once(&owner, &node, &boot(1), 3, &pending_beat);

    let g1: i64 = client.query_one(SQL_Q025, &[]).unwrap().get(0);

    // Move grace back inside lease_expires_ms + 180s cap: live beat extends it.
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs \
                set lease_expires_ms = spawn_now_ms(), \
                    grace_until_ms = {} \
              where job_id = 'job-grace-0001'",
            g1 - 20_000
        ))
        .unwrap();
    beat_once(&owner, &node, &boot(1), 4, &pending_beat);
    let g2: i64 = client.query_one(SQL_Q025, &[]).unwrap().get(0);
    assert!(g2 > g1 - 20_000, "live beat must renew grace within cap");

    // Push past the 180s cap: live beat must NOT renew past cap, so sweep fences it.
    let expired_grace: i64 = client.query_one(SQL_Q026, &[]).unwrap().get(0);
    beat_once(&owner, &node, &boot(1), 5, &pending_beat);
    let after_cap: i64 = client.query_one(SQL_Q025, &[]).unwrap().get(0);
    assert_eq!(after_cap, expired_grace, "grace must not extend past cap");
    assert_eq!(owner.node_sweep().expect("sweep").fenced, 1);
}

// AR-5C: agent jobs, hardware-aware placement, spill.

/// The spec of a node whose agent probes passed (spawn-hc, agent runtime
/// 2, the context pack, the jail) and that its operator labelled
/// namespace-sandboxed.
fn agent_spec(name: &str) -> Value {
    json!({"v": 1, "name": name, "cell_id": "c0", "labels": ["sandbox:namespace"],
           "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
           "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
           "tmpfs_budget_mb": 1_048_576, "holds": {},
           "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2", "agent-jail": "bwrap 0.9.0",
                        "context-pack": "1"}})
}

/// [`agent_spec`] of a node older than Phase 2A: everything an agent job
/// needs but the context pack.
fn agent_spec_without_pack(name: &str) -> Value {
    let mut spec = agent_spec(name);
    spec["versions"]
        .as_object_mut()
        .expect("its versions")
        .remove("context-pack");
    spec
}

/// Mac24's spec: spawn-hc and agent runtime 2, no jail, no gates.
fn mac24_spec() -> Value {
    json!({"v": 1, "name": "mac24", "cell_id": "c0", "labels": ["os:darwin"],
           "resources_total": {"cores": 10, "mem_mb": 24_576, "disk_mb": 460_000},
           "capacities_total": {"gate_sandbox": 0, "agent_claude": 1},
           "tmpfs_budget_mb": 0, "holds": {},
           "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2"}})
}

/// What a remote delivery of `task` read of it (its revision and worker),
/// owned: [`worker_fence`] borrows it as the delivery's fence.
fn worker_of(store: &PostgresStore, task: i64) -> (i32, String, String) {
    let facts = store
        .task_remote_facts(task)
        .expect("the facts")
        .expect("the task");
    let revisions = facts["revisions"].as_i64().expect("revisions");
    let text = |field: &str| facts[field].as_str().expect(field).to_string();
    (
        i32::try_from(revisions).expect("a revision count"),
        text("agent_id"),
        text("session_id"),
    )
}

fn worker_fence(worker: &(i32, String, String)) -> DeliveryFence<'_> {
    DeliveryFence {
        revisions: worker.0,
        agent_id: &worker.1,
        session_id: &worker.2,
    }
}

/// An agent job for task 42: unattended (`oneshot`, an engine slot and
/// 32 GiB of L0) or attended on `attended_on` (`interactive`, an engine
/// slot).
fn agent_job(id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
    let mut cost = BTreeMap::from([("agent_claude".to_string(), 1)]);
    // Unattended exactly when oneshot, charging its L0.
    let mode = if attended_on.is_none() {
        cost.insert("tmpfs_mb".to_string(), 32_768);
        "oneshot"
    } else {
        "interactive"
    };
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": id,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": mode}}),
        requires: BTreeMap::new(),
        cost,
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: attended_on.map(str::to_string),
        required_labels: Vec::new(),
    }
}

/// An agent node's beat: `state`, `unready` reasons, `engine` slots free,
/// `tmpfs` (L0) and `scratch` (L1) MiB free, holding `leases`.
fn agent_beat(
    state: &str,
    unready: &[&str],
    engine: i64,
    tmpfs: i64,
    scratch: i64,
    leases: &[(String, i64)],
) -> Value {
    let mut body = beat(leases, &[], 12, tmpfs);
    body["state"] = json!(state);
    body["capacities"]["agent_claude"] = json!({"free": engine, "total": 8});
    body["scratch_budget_mb"] = json!({"free": scratch, "total": scratch.max(1)});
    body["mem_total_bytes"] = json!(2_162_164_400_128_u64);
    body["mem_avail_bytes"] = json!(2_138_391_445_504_u64);
    body["ephemeral_ram_budget_bytes"] = json!(1_597_850_345_472_u64);
    body["load1_milli"] = json!(19_200);
    if !unready.is_empty() {
        body["unready_reasons"] = json!(unready);
    }
    body
}

/// The grants of an answer with the cost each carries.
fn granted_costs(answer: &Value) -> Vec<(String, Value)> {
    answer["grants"]
        .as_array()
        .expect("grants")
        .iter()
        .map(|grant| {
            (
                grant["job_id"].as_str().expect("job id").to_string(),
                grant["cost"].clone(),
            )
        })
        .collect()
}

/// Owner decision 5A in the ledger: an unattended agent job goes only to a
/// jailed, labelled node of agent runtime 2; an attended one only to the
/// node named. A node that is unready (or draining) takes nothing, and its
/// readiness is recorded once per change.
#[test]
fn agent_jobs_go_by_5a_and_only_to_a_ready_node() {
    let (store, _schema, mut client) = rj_fixture("rj_agent_place");
    let n252 = enroll_with(&store, "n252", 31, &agent_spec("n252"));
    let mac24 = enroll_with(&store, "mac24", 32, &mac24_spec());
    for (id, attended_on) in [
        ("agent-unattended-0001", None),
        ("agent-on-mac24-00001", Some("mac24")),
    ] {
        store
            .remote_job_enqueue(&agent_job(id, attended_on))
            .expect("enqueue an agent job");
    }
    let unattended = json!({"agent_claude": 1, "tmpfs_mb": 32_768});
    let attended = json!({"agent_claude": 1});

    // Mac24 takes only the session its operator watches.
    let mut mac_beat = agent_beat("idle", &[], 1, 0, 0, &[]);
    mac_beat["capacities"] = json!({"agent_claude": {"free": 1, "total": 1}});
    let mac = beat_once(&store, &mac24, &boot(1), 1, &mac_beat);
    assert_eq!(mac["ok"], true, "{mac}");
    assert_eq!(
        granted_costs(&mac),
        [("agent-on-mac24-00001".to_string(), attended.clone())]
    );

    // N252, unready: nothing, and `node.unready` once however often it says so.
    let unready = agent_beat(
        "draining",
        &["disk_low_workdir", "mem_low"],
        8,
        1_000_000,
        0,
        &[],
    );
    for seq in 1..=2 {
        let answer = beat_once(&store, &n252, &boot(1), seq, &unready);
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(granted_costs(&answer), [], "an unready node takes nothing");
    }
    assert_eq!(node_records(&mut client).get("node.unready"), Some(&1));
    let fact: Value = client
        .query_one(SQL_Q027, &[])
        .expect("the unready record")
        .get(0);
    assert_eq!(
        fact["unready_reasons"],
        json!(["disk_low_workdir", "mem_low"])
    );
    assert_eq!(fact["mem_avail_bytes"], json!(2_138_391_445_504_u64));

    // Ready again: `node.ready` once, and the unattended job on L0.
    let ready = idle_beat(&store, &n252, 3);
    assert_eq!(
        granted_costs(&ready),
        [("agent-unattended-0001".to_string(), unattended)]
    );
    assert_eq!(node_records(&mut client).get("node.ready"), Some(&1));
    let leased: Value = client
        .query_one(SQL_Q028, &[])
        .expect("the leased record")
        .get(0);
    assert_eq!(leased, json!({"agent_claude": 1, "tmpfs_mb": 32_768}));
}

/// Mac24's spec under another name: an attended agent node.
fn attended_spec(name: &str) -> Value {
    let mut spec = mac24_spec();
    spec["name"] = json!(name);
    spec
}

/// Agent job `id`, attended on `name` (enrolled as `node`), queued and
/// leased to it; on its last attempt when `last`.
fn lease_attended(store: &PostgresStore, node: &str, name: &str, id: &str, last: bool) {
    let mut job = agent_job(id, Some(name));
    if last {
        job.max_attempts = Some(1);
    }
    store.remote_job_enqueue(&job).expect("enqueue");
    let mut body = agent_beat("idle", &[], 1, 0, 0, &[]);
    body["capacities"] = json!({"agent_claude": {"free": 1, "total": 1}});
    let answer = beat_once(store, node, &boot(1), 1, &body);
    let granted: Vec<String> = grants(&answer).into_iter().map(|(id, _)| id).collect();
    assert_eq!(granted, [id], "{answer}");
    assert_eq!(state(store, id).state(), RemoteJobState::Leased, "{id}");
}

/// The `remote_job.lease_fenced` records of `job`, as `(reason, next)`.
fn fenced(client: &mut Client, job: &str) -> Vec<(String, String)> {
    client
        .query(SQL_Q029, &[&job])
        .expect("the fenced records")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// A revoked node never comes back, and an attended agent job runs on its
/// node alone: revoking it dead-letters every attended job of it not yet
/// run (queued, or leased on its first or its last attempt) in one step,
/// its epoch moved once and one `attended_node_revoked` transition on
/// record, never fenced back to the queue first; another node's attended
/// job and an unattended one keep waiting. An attended job for the revoked
/// name is then refused (22023) and never queued.
#[test]
fn revoking_a_node_strands_none_of_its_attended_jobs() {
    let (store, _schema, mut client) = rj_fixture("rj_attended_revoke");
    let mac24 = enroll_with(&store, "mac24", 41, &mac24_spec());
    let mac16 = enroll_with(&store, "mac16", 43, &attended_spec("mac16"));
    enroll_with(&store, "n252", 42, &agent_spec("n252"));
    // Leased on its first attempt of two, and on its last.
    let leased = "agent-on-mac24-lease1";
    let last = "agent-on-mac16-final1";
    lease_attended(&store, &mac24, "mac24", leased, false);
    lease_attended(&store, &mac16, "mac16", last, true);
    let waiting = "agent-on-mac24-queue1";
    let elsewhere = "agent-on-n252-queued1";
    let unattended = "agent-unattended-0002";
    for (id, attended_on) in [
        (waiting, Some("mac24")),
        (elsewhere, Some("n252")),
        (unattended, None),
    ] {
        store
            .remote_job_enqueue(&agent_job(id, attended_on))
            .expect("enqueue");
    }
    let epochs: BTreeMap<&str, i64> = [leased, last, waiting, elsewhere, unattended]
        .into_iter()
        .map(|id| (id, state(&store, id).lease_epoch))
        .collect();

    for name in ["mac24", "mac16"] {
        assert!(store.node_admin(name, NodeAction::Revoke).expect("revoke"));
    }
    for id in [leased, last, waiting] {
        let job = state(&store, id);
        assert_eq!(job.state(), RemoteJobState::DeadLetter, "{id}");
        assert_eq!(job.node_id(), None, "{id}");
        assert_eq!(job.lease_epoch, epochs[id] + 1, "{id}: one transition");
        assert_eq!(
            fenced(&mut client, id),
            [(
                "attended_node_revoked".to_string(),
                "dead_letter".to_string()
            )],
            "{id}: dead-lettered at once, never queued again first"
        );
    }
    for id in [elsewhere, unattended] {
        let job = state(&store, id);
        assert_eq!(job.state(), RemoteJobState::Queued, "{id}");
        assert_eq!(job.lease_epoch, epochs[id], "{id}: untouched");
        assert_eq!(fenced(&mut client, id), [], "{id}");
    }

    let refused = "agent-on-mac24-after1";
    let error = store
        .remote_job_enqueue(&agent_job(refused, Some("mac24")))
        .expect_err("an attended job for a revoked node");
    assert!(
        matches!(&error, StoreError::Backend(message)
            if message.contains("(22023)") && message.contains("node mac24 is revoked")),
        "{error:?}"
    );
    assert!(
        store.remote_job(refused).expect("read").is_none(),
        "never queued"
    );
    store
        .remote_job_enqueue(&agent_job("agent-on-n252-after01", Some("n252")))
        .expect("a live node's attended job is still taken");
}

/// An attended job may name a node not enrolled yet; its name is held
/// while it is queued, as an enrollment and a revoke hold it. So a revoke
/// after the job is queued dead-letters it, and an enrollment and a revoke
/// racing the enqueue wait for it to commit, then dead-letter it: never a
/// job left queued for a name that can never take it.
#[test]
fn an_attended_job_for_a_name_not_yet_enrolled_never_outlives_its_revoke() {
    let (store, schema, mut client) = rj_fixture("rj_attended_unknown");
    // In turn: queued for a name nobody enrolled, then the name enrolled
    // and revoked.
    let first = "agent-on-mac32-first1";
    store
        .remote_job_enqueue(&agent_job(first, Some("mac32")))
        .expect("an attended job for a name to come");
    assert_eq!(state(&store, first).state(), RemoteJobState::Queued);
    store
        .node_enroll_token("mac32", None, &[11; 32], 600_000)
        .expect("enrolled");
    assert!(
        store
            .node_admin("mac32", NodeAction::Revoke)
            .expect("revoke")
    );
    assert_eq!(state(&store, first).state(), RemoteJobState::DeadLetter);

    // Racing: the enqueue holds the name, uncommitted, while an enrollment
    // and a revoke of it run on another connection.
    let raced = "agent-on-mac33-raced1";
    let spec = serde_json::to_value(agent_job(raced, Some("mac33"))).expect("the job");
    let mut enqueue = client.transaction().expect("a transaction");
    enqueue
        .query_one("select spawn_remote_job_enqueue($1)", &[&spec])
        .expect("queued, uncommitted");
    let other = store.new_connection().expect("a connection");
    let mut watcher = admin(&schema);
    let key = format!("{}/mac33", &*schema);
    std::thread::scope(|scope| {
        let revoking = scope.spawn(|| {
            other
                .node_enroll_token("mac33", None, &[12; 32], 600_000)
                .expect("enrolled");
            other
                .node_admin("mac33", NodeAction::Revoke)
                .expect("revoke")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut seen_waiting = false;
        while !seen_waiting && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            seen_waiting = sql_scalar(&mut watcher, "the locks", SQL_Q030, &[&key]);
        }
        // Committed whatever was seen, so the other connection never waits
        // past this test.
        enqueue.commit().expect("the enqueue commits");
        assert!(seen_waiting, "the enrollment waited for the held name");
        assert!(revoking.join().expect("the revoke"), "revoked");
    });
    let job = state(&store, raced);
    assert_eq!(
        job.state(),
        RemoteJobState::DeadLetter,
        "the revoke saw the job"
    );
}

/// A task delivered to a remote agent has no session here to restart:
/// `spawn_task_restart_as` (and `spawn task restart` through it) refuses
/// it (55000), and records no `task.restarted`.
#[test]
fn a_remotely_delivered_task_is_never_restarted_locally() {
    let (store, _schema, mut client) = rj_fixture("rj_remote_restart");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix it remotely").expect("a task");
    let mut agent = agent_job("agent-task-restart1", None);
    deliver_agent_job(&store, task, mission, &mut agent);
    let error = store
        .task_restart(task, Some("stalled"))
        .expect_err("a remote task is not restarted here");
    assert!(
        matches!(&error, StoreError::Backend(message)
            if message.contains("(55000)") && message.contains("delivered to a remote node")),
        "{error:?}"
    );
    let direct = client
        .query_one(
            "select spawn_task_restart_as($1, 'stalled', 'human')",
            &[&task],
        )
        .expect_err("refused");
    assert_eq!(
        direct.code().map(postgres::error::SqlState::code),
        Some("55000"),
        "{direct}"
    );
    let restarted = count_sql(&mut client, "the records", SQL_Q031, &[]);
    assert_eq!(restarted, 0);
}

/// A session whose task went to a node runs none of it here:
/// `spawn_session_local_submit` (the dispatcher's and the recovery's
/// commands that deliver no task) sends it no stale Resume, Input or Start
/// planned before the delivery, nor a pause's Stop (a pause holds no work
/// of a node's), and submits nothing for it; any other Stop and a discard
/// still go. Before the delivery the same session takes commands.
#[test]
fn a_session_whose_task_went_to_a_node_gets_no_stale_command() {
    use spawn_core::command::{CommandAction, Submission};
    use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
    let (store, _schema, mut client) = rj_fixture("rj_session_local");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix it remotely").expect("a task");
    let worker = worker_of(&store, task);
    let principal = Principal::new("spawn-dispatch").expect("a principal");
    let submit = |key: &str, action: Value| {
        store
            .session_local_submit(
                &principal,
                &Submission {
                    agent_id: AgentId::new(worker.1.as_str()).expect("an agent"),
                    session_id: SessionId::new(worker.2.as_str()).expect("a session"),
                    idempotency_key: IdempotencyKey::new(key).expect("a key"),
                    action: serde_json::from_value::<CommandAction>(action).expect("an action"),
                },
            )
            .expect("submitted or refused")
    };
    let nudge = json!({"type": "input", "text": "continue"});
    let before = submit("before-1", nudge.clone()).expect("before");
    assert!(
        store
            .cancel_open_command(i64::try_from(before.0).expect("an id"), "dropped")
            .expect("cancelled"),
        "before"
    );
    let mut agent = agent_job("agent-task-session1", None);
    agent.task_id = Some(task);
    agent.mission_id = Some(mission);
    assert!(
        store
            .task_delivered_remote(task, &worker_fence(&worker), &agent)
            .expect("delivered")
    );
    for (key, action) in [
        ("stale-resume", json!({"type": "resume", "prompt": "go on"})),
        ("stale-input", nudge),
        ("stale-start", json!({"type": "start", "prompt": "begin"})),
    ] {
        assert_eq!(submit(key, action), None, "{key}");
    }
    assert_eq!(
        submit("pause-1-2-exec_3", json!({"type": "stop"})),
        None,
        "a pause's Stop"
    );
    assert!(
        submit("stop-1", json!({"type": "stop"})).is_some(),
        "a Stop"
    );
    assert!(
        submit("discard-1", json!({"type": "discard"})).is_some(),
        "a discard"
    );
    let keys: Vec<String> = client
        .query(SQL_Q032, &[&worker.2])
        .expect("the commands")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(keys, ["before-1", "stop-1", "discard-1"]);
}

/// The dispatcher's command `action`, under `key`, into the session of
/// `worker` (as [`worker_of`] reads it).
fn command_to(
    worker: &(i32, String, String),
    key: &str,
    action: Value,
) -> spawn_core::command::Submission {
    spawn_core::command::Submission {
        agent_id: spawn_core::id::AgentId::new(worker.1.as_str()).expect("an agent"),
        session_id: spawn_core::id::SessionId::new(worker.2.as_str()).expect("a session"),
        idempotency_key: spawn_core::id::IdempotencyKey::new(key).expect("a key"),
        action: serde_json::from_value(action).expect("an action"),
    }
}

/// The dispatcher's principal.
fn dispatcher() -> spawn_core::id::Principal {
    spawn_core::id::Principal::new("spawn-dispatch").expect("a principal")
}

/// A resident's local delivery of one task, planned before a sibling task
/// of the same session went to a node, is never sent
/// (`spawn_task_delivery_submit`, under the session's admission lock): the
/// session holds a task delivered to a node. Before that, it is sent; it
/// is dropped before the sibling's remote delivery, which an outstanding
/// command of the session refuses
/// (`a_sessions_outstanding_command_holds_off_a_node_delivery`).
#[test]
fn a_residents_sibling_delivery_waits_while_its_task_is_on_a_node() {
    let (store, _schema) = store("rj_resident_sibling");
    let mission =
        add_mission(&store, "Remote agents", &json!(["/tmp/source.git"])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let remote = resident_task(&store, mission, "fix it remotely").expect("a task");
    let sibling = resident_task(&store, mission, "then this").expect("a task");
    let worker = worker_of(&store, sibling);
    let principal = dispatcher();
    let deliver = |key: &str| {
        let action = json!({"type": "input", "text": "then this"});
        store
            .task_delivery_submit(sibling, &principal, &command_to(&worker, key, action))
            .expect("submitted or refused")
    };
    let before = deliver(&format!("deliver-{sibling}-0")).expect("sent before");
    assert!(
        store
            .cancel_open_command(i64::try_from(before.0).expect("an id"), "dropped")
            .expect("cancelled"),
        "before"
    );
    let mut agent = agent_job("agent-task-sibling1", None);
    deliver_agent_job(&store, remote, mission, &mut agent);
    assert_eq!(
        deliver(&format!("deliver-{sibling}-0-retry-1")),
        None,
        "while its sibling is on a node"
    );
}

/// A task is never delivered to a node while any command of its session
/// on this host is outstanding (`spawn_task_delivered_remote`): a
/// sibling's delivery queued, or held by a worker, in a resident's shared
/// session would run beside the node's work. False, with nothing queued or
/// recorded; once the command is closed, the delivery goes.
#[test]
fn a_sessions_outstanding_command_holds_off_a_node_delivery() {
    let (store, schema) = store("rj_session_outstanding");
    let mission =
        add_mission(&store, "Remote agents", &json!(["/tmp/source.git"])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let remote = resident_task(&store, mission, "fix it remotely").expect("a task");
    let sibling = resident_task(&store, mission, "then this").expect("a task");
    let worker = worker_of(&store, sibling);
    let action = json!({"type": "input", "text": "then this"});
    let queued = store
        .task_delivery_submit(
            sibling,
            &dispatcher(),
            &command_to(&worker, &format!("deliver-{sibling}-0"), action),
        )
        .expect("submitted")
        .expect("sent");
    let mut agent = agent_job("agent-task-outstand", None);
    agent.task_id = Some(remote);
    agent.mission_id = Some(mission);
    let remote_worker = worker_of(&store, remote);
    let fence = worker_fence(&remote_worker);
    assert!(
        !store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("judged"),
        "while the sibling's delivery is queued"
    );
    let claimed = store
        .claim("w1", std::time::Duration::from_mins(1))
        .expect("claim")
        .expect("the sibling's delivery");
    assert_eq!(claimed.command_id, queued);
    assert!(
        !store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("judged"),
        "while a worker holds the sibling's delivery"
    );
    let queued_jobs = count_sql(
        &mut admin(&schema),
        "count",
        "select count(*) from spawn_remote_jobs where task_id = $1",
        &[&remote],
    );
    assert_eq!(queued_jobs, 0, "nothing queued");
    assert!(
        store
            .cancel_open_command(i64::try_from(queued.0).expect("an id"), "dropped")
            .expect("cancelled")
    );
    assert!(
        store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("delivered"),
        "once the session has nothing outstanding"
    );
}

/// A task sent back from a node's work is never delivered to its session
/// here (`spawn_task_delivery_submit`): its revision goes to a node too,
/// by `spawn task remote`.
#[test]
fn a_task_sent_back_from_a_node_is_never_delivered_here() {
    let (store, _schema) = store("rj_revise_remote");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix it remotely").expect("a task");
    let mut agent = agent_job("agent-task-revise01", None);
    deliver_agent_job(&store, task, mission, &mut agent);
    assert!(
        store
            .task_reported_remote(task, &agent.job_id, "done", &"c".repeat(40))
            .expect("reported")
    );
    store
        .task_review(task, false, "tests fail", None)
        .expect("sent back");
    let worker = worker_of(&store, task);
    assert_eq!(worker.0, 1, "its revision");
    let action = json!({"type": "input", "text": "fix it"});
    let sent = store
        .task_delivery_submit(
            task,
            &dispatcher(),
            &command_to(&worker, &format!("deliver-{task}-1"), action),
        )
        .expect("submitted or refused");
    assert_eq!(sent, None);
}

/// A completed remote return being published (reserved,
/// `spawn_task_remote_return_reserve`) holds off a cancel and a reassign of
/// its task (55000, nothing recorded); once released, both go. A
/// reservation is its publication's alone: the same again is reserved,
/// another writer's ask busy, another job or an epoch the ledger moved
/// past stale, and a later epoch of the job takes it over. A task no longer
/// delivered as the job reserves nothing.
#[test]
fn a_publication_under_way_holds_off_a_cancel_and_a_reassign() {
    let (store, schema, mut client) = rj_fixture("rj_return_reserve");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-reserve1");
    let job = job.as_str();
    let (head, other) = ("d".repeat(40), "e".repeat(40));
    let ours = writer("collector-a");
    let reserve = |job: &str, epoch: i64, head: &str| {
        store
            .remote_return_reserve(task, job, epoch, head, &ours)
            .expect("reserved or refused")
    };
    assert_eq!(
        reserve(job, 1, &head),
        Reservation::Reserved(ReturnState::Publishing),
        "reserved"
    );
    assert_eq!(
        reserve(job, 1, &head),
        Reservation::Reserved(ReturnState::Publishing),
        "the same publication again"
    );
    assert_eq!(
        store
            .remote_return_reserve(task, job, 1, &other, &writer("collector-b"))
            .expect("refused"),
        Reservation::Busy,
        "another writer's head at its epoch"
    );
    assert_eq!(
        reserve("agent-task-another1", 1, &head),
        Reservation::Stale,
        "another job"
    );
    let refused = |what: &str| {
        let sql = if what == "cancel" {
            "select spawn_task_cancel($1)"
        } else {
            "select spawn_task_reassign($1, 'to a fresh worker')"
        };
        admin(&schema)
            .query_one(sql, &[&task])
            .expect_err(what)
            .code()
            .map(postgres::error::SqlState::code)
            .map(str::to_string)
    };
    for what in ["cancel", "reassign"] {
        assert_eq!(refused(what).as_deref(), Some("55000"), "{what}");
    }
    completed_at(&schema, job, 2);
    assert_eq!(
        reserve(job, 2, &other),
        Reservation::Reserved(ReturnState::Publishing),
        "a later epoch takes it over"
    );
    assert_eq!(
        reserve(job, 1, &head),
        Reservation::Stale,
        "an epoch the ledger moved past"
    );
    assert!(
        !store
            .remote_return_release(task, job, 1, &ours)
            .expect("an earlier epoch's release"),
        "an earlier epoch's release"
    );
    assert_eq!(refused("cancel").as_deref(), Some("55000"), "still held");
    assert!(
        store
            .remote_return_release(task, job, 2, &ours)
            .expect("released")
    );
    let cancelled = count_sql(&mut client, "the records", SQL_Q033, &[]);
    assert_eq!(cancelled, 0, "nothing recorded while held");
    store
        .task_reassign(task, Some("to a fresh worker"))
        .expect("reassigned once released");
    assert_eq!(
        reserve(job, 2, &head),
        Reservation::Stale,
        "no longer delivered as the job"
    );
    let reservations = count_sql(
        &mut client,
        "the reservations",
        "select count(*) from spawn_remote_return_locks",
        &[],
    );
    assert_eq!(reservations, 0);
}

/// A collector publishing returns as `name`, fenced by its name, held the
/// ledger's least (90 s: the push's bound and a margin).
fn writer(name: &str) -> ReturnWriter {
    ReturnWriter {
        writer: name.to_string(),
        fence: format!("fence-{name}"),
        hold: std::time::Duration::from_secs(90),
    }
}

/// Agent job `job` completed at `epoch` with its result unjudged, as a
/// node's stored result leaves it (written straight to the ledger).
fn completed_at(schema: &str, job: &str, epoch: i64) {
    admin(schema)
        .execute(SQL_Q034, &[&job, &epoch])
        .expect("completed");
}

/// Task `task`'s publication hold run past its deadline.
fn expire(schema: &str, task: i64) {
    admin(schema).execute(SQL_Q035, &[&task]).expect("expired");
}

/// An ephemeral worker's task of a new mission, delivered to a node as
/// agent job `job` and completed there at epoch 1: `(mission, task, job)`.
fn completed_remote(store: &PostgresStore, schema: &str, job: &str) -> (i64, i64, String) {
    let mission = add_mission(store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(store, mission, "fix it remotely").expect("a task");
    let mut agent = agent_job(job, None);
    deliver_agent_job(store, task, mission, &mut agent);
    completed_at(schema, job, 1);
    (mission, task, agent.job_id)
}

/// A live publication hold is its writer's alone
/// (`spawn_task_remote_return_reserve`, `_release`): no other writer
/// reserves the same return, takes it over at a later epoch, or releases
/// it before its deadline; a hold shorter than the push's bound and a
/// margin is refused (22023). Past its deadline another writer takes it
/// over (its hold renewed), and the first writer releases nothing.
#[test]
fn a_live_publication_is_never_taken_over_or_released_by_another_writer() {
    let (store, schema, mut client) = rj_fixture("rj_return_fence");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-fence001");
    let head = "d".repeat(40);
    let (first, second) = (writer("collector-a"), writer("collector-b"));
    let reserve = |epoch: i64, by: &ReturnWriter| {
        store
            .remote_return_reserve(task, &job, epoch, &head, by)
            .expect("reserved or refused")
    };
    assert_eq!(
        reserve(1, &first),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert_eq!(reserve(1, &second), Reservation::Busy, "the same return");
    completed_at(&schema, &job, 2);
    assert_eq!(reserve(2, &second), Reservation::Busy, "a later epoch");
    assert!(
        !store
            .remote_return_release(task, &job, 1, &second)
            .expect("refused"),
        "another writer's release"
    );
    let holder = |client: &mut Client| -> (String, i64, i64) {
        let row = client
            .query_one(SQL_Q036, &[&task])
            .expect("the reservation");
        (row.get(0), row.get(1), row.get(2))
    };
    let (by, epoch, _) = holder(&mut client);
    assert_eq!((by.as_str(), epoch), ("collector-a", 1), "untouched");
    let short = ReturnWriter {
        hold: std::time::Duration::from_mins(1),
        ..writer("collector-c")
    };
    let error = store
        .remote_return_reserve(task, &job, 2, &head, &short)
        .expect_err("a short hold");
    assert!(error.to_string().contains("(22023)"), "{error}");
    expire(&schema, task);
    assert_eq!(
        reserve(2, &second),
        Reservation::Reserved(ReturnState::Publishing),
        "taken over past its deadline"
    );
    let (by, epoch, left) = holder(&mut client);
    assert_eq!((by.as_str(), epoch), ("collector-b", 2));
    assert!(left > 80_000, "a hold of its own: {left} ms");
    assert!(
        !store
            .remote_return_release(task, &job, 2, &first)
            .expect("refused"),
        "the first writer's release, once taken over"
    );
    assert_eq!(reserve(2, &first), Reservation::Busy, "nor reserved back");
    assert!(
        store
            .remote_return_release(task, &job, 2, &second)
            .expect("released"),
        "its own writer releases it early"
    );
}

/// A publication under way holds off every writer that would close its
/// delivered task (55000, nothing moved): a drop, an ungated mission's
/// completion, the retirement of the resident it is delivered to, and the
/// integrator's abort and over-budget records. Once released, the
/// integrator's abort goes.
#[test]
fn a_publication_under_way_holds_off_every_closer_of_its_task() {
    let (store, schema, mut client) = rj_fixture("rj_return_closers");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let task = resident_task(&store, mission, "fix it remotely").expect("a task");
    let mut agent = agent_job("agent-task-closers1", None);
    deliver_agent_job(&store, task, mission, &mut agent);
    completed_at(&schema, &agent.job_id, 1);
    let ours = writer("collector-a");
    let head = "d".repeat(40);
    assert_eq!(
        store
            .remote_return_reserve(task, &agent.job_id, 1, &head, &ours)
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    let code = |error: &postgres::Error| error.code().map(|code| code.code().to_string());
    for (what, sql) in [
        (
            "a drop",
            "select spawn_mission_close($1, 'dropped', 'gone')",
        ),
        (
            "a completion",
            "select spawn_mission_close($1, 'done', 'done')",
        ),
    ] {
        let error = client.query_one(sql, &[&mission]).expect_err(what);
        assert_eq!(code(&error).as_deref(), Some("55000"), "{what}: {error}");
    }
    let error = client
        .query_one("select spawn_resident_retire('core')", &[])
        .expect_err("a retirement");
    assert_eq!(code(&error).as_deref(), Some("55000"), "{error}");
    for record in [
        json!({"type": "task.aborted", "id": task, "reason": "budget"}),
        json!({"type": "task.over_budget", "id": task, "reason": "tool calls",
               "tool_calls": 10, "budget": {"tool_calls": 5}}),
    ] {
        let error = store.integrator_record(&record).expect_err("held off");
        assert!(error.to_string().contains("(55000)"), "{record}: {error}");
    }
    let state: String = sql_scalar(
        &mut client,
        "the task",
        "select state from mission_tasks where id = $1",
        &[&task],
    );
    assert_eq!(state, "delivered", "nothing moved");
    assert!(
        store
            .remote_return_release(task, &agent.job_id, 1, &ours)
            .expect("released")
    );
    store
        .integrator_record(&json!({"type": "task.aborted", "id": task, "reason": "budget"}))
        .expect("aborted once released");
}

/// A publication's commit appends the agent's checkpoint only while its
/// writer holds the reservation and the return is current
/// (`spawn_task_remote_return_held`): a return whose epoch the ledger moved
/// past records nothing and releases the writer's reservation (stale); one
/// another writer took over past its hold records nothing either (busy),
/// and that writer's commit records the return and the report.
#[test]
fn a_commit_appends_nothing_unless_its_writer_holds_a_current_return() {
    let (store, schema, mut client) = rj_fixture("rj_return_commit");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-commit01");
    let worker = worker_of(&store, task);
    let head = "d".repeat(40);
    let (first, second) = (writer("collector-a"), writer("collector-b"));
    let commit = |epoch: i64, by: &ReturnWriter| {
        store
            .remote_return_commit(NodeReturn {
                task,
                agent: &worker.1,
                session: &worker.2,
                job_id: &job,
                lease_epoch: epoch,
                artifact: spawn_core::event::ArtifactRef {
                    project: "missions".to_string(),
                    branch: spawn_core::id::BranchName::new(worker.1.as_str()).expect("a branch"),
                    commit: spawn_core::id::CommitId::new(head.as_str()).expect("a commit"),
                },
                report: "done",
                handoff: None,
                writer: by,
            })
            .expect("committed or not")
    };
    let checkpoints = "select count(*) from spawn_events
                        where event_name = 'artifact.committed'";
    let reservations = "select count(*) from spawn_remote_return_locks";
    let reserve = |epoch: i64, by: &ReturnWriter| {
        store
            .remote_return_reserve(task, &job, epoch, &head, by)
            .expect("reserved or refused")
    };
    assert_eq!(
        reserve(1, &first),
        Reservation::Reserved(ReturnState::Publishing)
    );
    completed_at(&schema, &job, 2);
    assert!(
        matches!(commit(1, &first), Publication::Stale),
        "an epoch moved past"
    );
    assert_eq!(
        count_sql(&mut client, "a count", checkpoints, &[]),
        0,
        "nothing appended"
    );
    assert_eq!(
        count_sql(&mut client, "a count", reservations, &[]),
        0,
        "its reservation released"
    );

    assert_eq!(
        reserve(2, &first),
        Reservation::Reserved(ReturnState::Publishing)
    );
    expire(&schema, task);
    assert_eq!(
        reserve(2, &second),
        Reservation::Reserved(ReturnState::Publishing),
        "taken over"
    );
    assert!(matches!(commit(2, &first), Publication::Busy), "taken over");
    assert_eq!(
        count_sql(&mut client, "a count", checkpoints, &[]),
        0,
        "nothing appended"
    );
    assert_eq!(
        count_sql(&mut client, "a count", reservations, &[]),
        1,
        "the other writer's kept"
    );
    assert!(
        matches!(commit(2, &second), Publication::Recorded(Ok(true))),
        "its writer's commit"
    );
    assert_eq!(count_sql(&mut client, "a count", checkpoints, &[]), 1);
    assert_eq!(count_sql(&mut client, "a count", reservations, &[]), 0);
}

/// An agent job is never judged while a publication of its return is
/// reserved (`spawn_remote_job_fault`, `spawn_remote_job_valid`): both are
/// refused (an error naming the publication), and the ledger's epoch stays.
/// A judging is serialized behind a publication's commit (under the task's
/// mission lock, the job's row held): it waits while the commit's
/// transaction is open, and is judged once it ends, the reservation gone.
#[test]
fn a_judging_waits_while_its_return_is_being_published() {
    let (store, schema, mut client) = rj_fixture("rj_return_judging");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-judge001");
    let head = "d".repeat(40);
    let ours = writer("collector-a");
    assert_eq!(
        store
            .remote_return_reserve(task, &job, 1, &head, &ours)
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    let fault = store
        .remote_job_fault(&job, 1, "unreadable_result", false, FaultNext::Keep)
        .expect_err("a fault waits");
    assert!(fault.to_string().contains("under way"), "{fault}");
    let valid = store
        .remote_job_valid(&job, 1)
        .expect_err("a valid run waits");
    assert!(valid.to_string().contains("under way"), "{valid}");
    let epoch = |client: &mut Client| -> i64 {
        client
            .query_one(
                "select lease_epoch from spawn_remote_jobs where job_id = $1",
                &[&job],
            )
            .expect("the job")
            .get(0)
    };
    assert_eq!(epoch(&mut client), 1, "nothing judged");

    // A commit's transaction: the held check, then the release, open.
    let mut commit = admin(&schema);
    let mut tx = commit.transaction().expect("a transaction");
    let checked: bool = tx
        .query_one(
            "select spawn_task_remote_return_held($1, $2, 1, $3, $4)",
            &[&task, &job, &head, &ours.fence],
        )
        .expect("held")
        .get(0);
    assert!(checked, "the commit's check");
    let released: bool = tx
        .query_one(
            "select spawn_task_remote_return_settled($1, $2, 1, $3)",
            &[&task, &job, &ours.fence],
        )
        .expect("released")
        .get(0);
    assert!(released);
    let judge = {
        let (schema, job) = (schema.to_string(), job.clone());
        std::thread::spawn(move || {
            admin(&schema)
                .query_one("select spawn_remote_job_valid($1, 1)", &[&job])
                .map(|row| row.get::<_, Value>(0))
                .map_err(|error| error.to_string())
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!judge.is_finished(), "the judging waits for the commit");
    assert_eq!(epoch(&mut client), 1, "nothing judged meanwhile");
    tx.commit().expect("the commit ends");
    let answer = judge.join().expect("the judging").expect("judged");
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(epoch(&mut client), 2, "judged once the commit ended");
}

/// An `uncertain` reservation (a push of its head was started:
/// `spawn_task_remote_return_uncertain`) keeps its state through
/// a renewal and a takeover, holds off a reservation of another head,
/// and is never released as a plain release (`publishing` only): only its
/// writer's settled release (`spawn_task_remote_return_settled`) drops it.
/// Even a return no longer current leaves it in place.
#[test]
fn an_uncertain_reservation_is_released_only_as_settled() {
    let (store, schema) = store("rj_return_uncertain");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-uncert01");
    let (head, other) = ("d".repeat(40), "e".repeat(40));
    let (first, second) = (writer("collector-a"), writer("collector-b"));
    let reserve = |epoch: i64, head: &str, by: &ReturnWriter| {
        store
            .remote_return_reserve(task, &job, epoch, head, by)
            .expect("reserved or refused")
    };
    assert_eq!(
        reserve(1, &head, &first),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert!(
        !store
            .remote_return_uncertain(task, &job, 1, &second)
            .expect("refused"),
        "only its writer marks it"
    );
    assert!(
        store
            .remote_return_uncertain(task, &job, 1, &first)
            .expect("marked")
    );
    assert_eq!(
        reserve(1, &head, &first),
        Reservation::Reserved(ReturnState::Uncertain),
        "renewed, still uncertain"
    );
    assert_eq!(
        reserve(1, &other, &first),
        Reservation::Busy,
        "another head"
    );
    assert!(
        !store
            .remote_return_release(task, &job, 1, &first)
            .expect("refused"),
        "never a plain release"
    );
    let standing = store
        .remote_return_reservation(task)
        .expect("read")
        .expect("held");
    assert_eq!(
        (standing.state, standing.head.as_str(), standing.expired),
        (ReturnState::Uncertain, head.as_str(), false)
    );
    expire(&schema, task);
    assert_eq!(
        reserve(1, &head, &second),
        Reservation::Reserved(ReturnState::Uncertain),
        "taken over, still uncertain"
    );
    completed_at(&schema, &job, 2);
    assert_eq!(reserve(2, &other, &first), Reservation::Busy, "held live");
    expire(&schema, task);
    assert_eq!(
        reserve(1, &head, &first),
        Reservation::Stale,
        "an epoch the ledger moved past"
    );
    assert!(
        store
            .remote_return_reservation(task)
            .expect("read")
            .is_some(),
        "an uncertain reservation stays"
    );
    assert!(
        !store
            .remote_return_settled(task, &job, 1, &first)
            .expect("refused"),
        "not its writer"
    );
    assert!(
        store
            .remote_return_settled(task, &job, 1, &second)
            .expect("settled"),
        "its writer's settled release"
    );
    assert!(
        store
            .remote_return_reservation(task)
            .expect("read")
            .is_none()
    );
}

/// A resident's task is never delivered to a node while another task of
/// its session is delivered (`spawn_task_delivered_remote`): its worker
/// may be at work in the shared workspace though its delivery's command
/// finished. False, nothing queued; once that task is cancelled, the
/// delivery goes.
#[test]
fn a_session_with_a_delivered_sibling_takes_no_node_delivery() {
    let (store, schema) = store("rj_session_sibling");
    let mission =
        add_mission(&store, "Remote agents", &json!(["/tmp/source.git"])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let sibling = resident_task(&store, mission, "this first").expect("a task");
    let remote = resident_task(&store, mission, "fix it remotely").expect("a task");
    let worker = worker_of(&store, sibling);
    let action = json!({"type": "input", "text": "this first"});
    let sent = store
        .task_delivery_submit(
            sibling,
            &dispatcher(),
            &command_to(&worker, &format!("deliver-{sibling}-0"), action),
        )
        .expect("submitted")
        .expect("sent");
    let sent = i64::try_from(sent.0).expect("an id");
    store.task_delivered(sibling, sent).expect("recorded");
    let delivered: String = sql_scalar(
        &mut admin(&schema),
        "the sibling",
        "select state from mission_tasks where id = $1",
        &[&sibling],
    );
    assert_eq!(delivered, "delivered");
    let claimed = store
        .claim("w1", std::time::Duration::from_mins(1))
        .expect("claim")
        .expect("the sibling's delivery");
    store
        .finish(&claimed, &spawn_core::command::Outcome::Succeeded)
        .expect("typed");
    let state: String = sql_scalar(
        &mut admin(&schema),
        "the command",
        "select state from spawn_commands where id = $1",
        &[&sent],
    );
    assert_eq!(state, "finished");
    let mut agent = agent_job("agent-task-sibling2", None);
    agent.task_id = Some(remote);
    agent.mission_id = Some(mission);
    let remote_worker = worker_of(&store, remote);
    let fence = worker_fence(&remote_worker);
    assert!(
        !store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("judged"),
        "while its sibling is delivered"
    );
    let queued = count_sql(
        &mut admin(&schema),
        "count",
        "select count(*) from spawn_remote_jobs where task_id = $1",
        &[&remote],
    );
    assert_eq!(queued, 0, "nothing queued");
    store.task_cancel(sibling).expect("the sibling cancelled");
    assert!(
        store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("delivered"),
        "once no sibling is delivered"
    );
}

/// The window between a local delivery's command finishing and
/// `spawn_task_delivered` recording it is closed both ways: while a
/// resident's task still `assigned` has a finished (typed) delivery here,
/// its sibling is not delivered to a node (`spawn_task_delivered_remote`
/// reads every waiting task of the session, nothing queued); and once a
/// sibling is delivered to a node, a local delivery that ran meanwhile is
/// not recorded (`spawn_task_delivered`, false: the task stays `assigned`).
#[test]
fn a_typed_delivery_not_yet_recorded_holds_off_its_siblings() {
    let (store, schema) = store("rj_session_window");
    let mission =
        add_mission(&store, "Remote agents", &json!(["/tmp/source.git"])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let local = resident_task(&store, mission, "this first").expect("a task");
    let remote = resident_task(&store, mission, "fix it remotely").expect("a task");
    let state_of = |task: i64| -> String {
        admin(&schema)
            .query_one("select state from mission_tasks where id = $1", &[&task])
            .expect("the task")
            .get(0)
    };
    let worker = worker_of(&store, local);
    let action = json!({"type": "input", "text": "this first"});
    let sent = store
        .task_delivery_submit(
            local,
            &dispatcher(),
            &command_to(&worker, &format!("deliver-{local}-0"), action),
        )
        .expect("submitted")
        .expect("sent");
    let claimed = store
        .claim("w1", std::time::Duration::from_mins(1))
        .expect("claim")
        .expect("the delivery");
    store
        .finish(&claimed, &spawn_core::command::Outcome::Succeeded)
        .expect("typed");
    assert_eq!(state_of(local), "assigned", "not recorded yet");
    let mut agent = agent_job("agent-task-window1", None);
    agent.task_id = Some(remote);
    agent.mission_id = Some(mission);
    let remote_worker = worker_of(&store, remote);
    let fence = worker_fence(&remote_worker);
    assert!(
        !store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("judged"),
        "while the sibling's typed delivery is unrecorded"
    );
    let queued = count_sql(
        &mut admin(&schema),
        "count",
        "select count(*) from spawn_remote_jobs where task_id = $1",
        &[&remote],
    );
    assert_eq!(queued, 0, "nothing queued");
    store.task_cancel(local).expect("the local task cancelled");
    assert!(
        store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("delivered"),
        "once no sibling waits on a delivery here"
    );

    let later = resident_task(&store, mission, "then this").expect("a task");
    store
        .task_delivered(later, i64::try_from(sent.0).expect("an id"))
        .expect("judged");
    assert_eq!(
        state_of(later),
        "assigned",
        "not recorded while its sibling is on a node"
    );
}

/// Agent job `job`'s return (completed at epoch 1, for `task`) reserved
/// and committed by a collector: the agent's `node_returned` checkpoint
/// recorded and the task reported.
fn publish_return(store: &PostgresStore, task: i64, job: &str) {
    let worker = worker_of(store, task);
    let ours = writer("collector-a");
    let head = "d".repeat(40);
    assert_eq!(
        store
            .remote_return_reserve(task, job, 1, &head, &ours)
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    let published = store
        .remote_return_commit(NodeReturn {
            task,
            agent: &worker.1,
            session: &worker.2,
            job_id: job,
            lease_epoch: 1,
            artifact: spawn_core::event::ArtifactRef {
                project: "missions".to_string(),
                branch: spawn_core::id::BranchName::new(worker.1.as_str()).expect("a branch"),
                commit: spawn_core::id::CommitId::new(head.as_str()).expect("a commit"),
            },
            report: "done",
            handoff: None,
            writer: &ours,
        })
        .expect("committed");
    assert!(
        matches!(published, Publication::Recorded(Ok(true))),
        "recorded and reported"
    );
}

/// Whether an agent ever had work on a node, and the generation of the
/// work it had returned (`spawn_agent_remote_return_gen`), are read from
/// what no sweep prunes: once the settled job's ledger row is gone (as
/// `spawn_gc_sweep` deletes it), the agent still ran remote work and its
/// returned work's generation stands.
#[test]
fn an_agents_work_on_a_node_is_known_after_its_job_is_swept() {
    let (store, schema) = store("rj_remote_history");
    let (_, task, job) = completed_remote(&store, &schema, "agent-task-history1");
    let agent = worker_of(&store, task).1;
    assert_eq!(store.agent_remote_return_gen(&agent).expect("read"), 0);
    assert!(
        store.agent_ran_remote_work(&agent).expect("read"),
        "delivered to a node"
    );
    publish_return(&store, task, &job);
    let generation = store.agent_remote_return_gen(&agent).expect("read");
    assert!(generation > 0, "its return recorded");
    let swept = admin(&schema)
        .execute("delete from spawn_remote_jobs where job_id = $1", &[&job])
        .expect("swept");
    assert_eq!(swept, 1, "the settled job's row");
    assert!(
        store.agent_ran_remote_work(&agent).expect("read"),
        "still known once the ledger forgot the job"
    );
    assert_eq!(
        store.agent_remote_return_gen(&agent).expect("read"),
        generation,
        "the generation stands"
    );
    assert!(
        !store
            .agent_ran_remote_work("agent_never_remote")
            .expect("read"),
        "an agent that never had work on a node"
    );
}

/// A resident's local delivery is fenced on its work returned from a node
/// (`spawn_task_delivery_submit`'s `p_expected_remote_gen`): planned before
/// a sibling's return was recorded (the sibling reported, so no sibling is
/// delivered any more), it is not submitted, and it is once planned
/// against the newer generation. Nor is any submitted while a publication
/// of the agent's returned work is reserved, even for a task cancelled
/// since, until the reservation goes.
#[test]
fn a_local_delivery_is_fenced_on_the_agents_returned_work() {
    let (store, schema, mut client) = rj_fixture("rj_fenced_return");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let remote = resident_task(&store, mission, "fix it remotely").expect("a task");
    let local = resident_task(&store, mission, "then this").expect("a task");
    let mut agent = agent_job("agent-task-fenced01", None);
    agent.task_id = Some(remote);
    agent.mission_id = Some(mission);
    let remote_worker = worker_of(&store, remote);
    let fence = worker_fence(&remote_worker);
    assert!(
        store
            .task_delivered_remote(remote, &fence, &agent)
            .expect("delivered")
    );
    completed_at(&schema, &agent.job_id, 1);
    let resident = remote_worker.1.clone();
    let observed = store.agent_remote_return_gen(&resident).expect("read");
    assert_eq!(observed, 0);
    publish_return(&store, remote, &agent.job_id);
    let local_worker = worker_of(&store, local);
    let deliver = |expected: Option<i64>| {
        let action = json!({"type": "input", "text": "then this"});
        store
            .task_delivery_submit_fenced(
                local,
                &dispatcher(),
                &command_to(&local_worker, &format!("deliver-{local}-0"), action),
                expected,
            )
            .expect("submitted or refused")
    };
    assert_eq!(
        deliver(Some(observed)),
        None,
        "planned before the sibling's return was recorded"
    );
    let fresh = store.agent_remote_return_gen(&resident).expect("read");
    assert!(fresh > observed, "{fresh} > {observed}");
    assert!(
        deliver(Some(fresh)).is_some(),
        "planned against the newer return"
    );

    // A reservation of the agent's returned work, on a task cancelled since.
    let cancelled = resident_task(&store, mission, "abandoned").expect("a task");
    let later = resident_task(&store, mission, "and this").expect("a task");
    store.task_cancel(cancelled).expect("cancelled");
    store
        .task_cancel(local)
        .expect("the first local task cancelled");
    client
        .execute(SQL_Q037, &[&cancelled, &"e".repeat(40)])
        .expect("a reservation");
    let later_worker = worker_of(&store, later);
    let deliver_later = || {
        let action = json!({"type": "input", "text": "and this"});
        store
            .task_delivery_submit_fenced(
                later,
                &dispatcher(),
                &command_to(&later_worker, &format!("deliver-{later}-0"), action),
                Some(fresh),
            )
            .expect("submitted or refused")
    };
    assert_eq!(
        deliver_later(),
        None,
        "while a publication of the agent's work is reserved"
    );
    client
        .execute(
            "delete from spawn_remote_return_locks where task_id = $1",
            &[&cancelled],
        )
        .expect("released");
    assert!(deliver_later().is_some(), "once it is released");
}

/// A resident's delivery to a node is fenced on its work returned from a
/// node too (`spawn_task_delivered_remote`'s `p_expected_remote_gen`):
/// planned before a sibling's return was recorded (the sibling reported,
/// so no sibling is delivered any more), it is not recorded and queues
/// nothing; nor, fenced or not, while a publication of the agent's
/// returned work is reserved, even for a task cancelled since; it is once
/// planned against the newer generation with nothing reserved.
#[test]
fn a_remote_delivery_is_fenced_on_the_agents_returned_work() {
    let (store, schema, mut client) = rj_fixture("rj_fenced_remote");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let first = resident_task(&store, mission, "fix it remotely").expect("a task");
    let second = resident_task(&store, mission, "then this remotely").expect("a task");
    let mut job = agent_job("agent-task-fenced03", None);
    job.task_id = Some(first);
    job.mission_id = Some(mission);
    let first_worker = worker_of(&store, first);
    assert!(
        store
            .task_delivered_remote(first, &worker_fence(&first_worker), &job)
            .expect("delivered")
    );
    completed_at(&schema, &job.job_id, 1);
    let resident = first_worker.1.clone();
    let observed = store.agent_remote_return_gen(&resident).expect("read");
    publish_return(&store, first, &job.job_id);
    let second_worker = worker_of(&store, second);
    let mut next = agent_job("agent-task-fenced04", None);
    next.task_id = Some(second);
    next.mission_id = Some(mission);
    let deliver = |expected: Option<i64>| {
        store
            .task_delivered_remote_fenced(second, &worker_fence(&second_worker), &next, expected)
            .expect("recorded or refused")
    };
    let queued = || {
        admin(&schema)
            .query(SQL_Q038, &[])
            .expect("the ledger")
            .len()
    };
    assert!(
        !deliver(Some(observed)),
        "planned before the sibling's return was recorded"
    );
    assert_eq!(queued(), 0, "nothing queued");
    let fresh = store.agent_remote_return_gen(&resident).expect("read");
    assert!(fresh > observed, "{fresh} > {observed}");

    // A reservation of the agent's returned work, on a task cancelled since.
    let cancelled = resident_task(&store, mission, "abandoned").expect("a task");
    store.task_cancel(cancelled).expect("cancelled");
    client
        .execute(SQL_Q039, &[&cancelled, &"e".repeat(40)])
        .expect("a reservation");
    assert!(
        !deliver(Some(fresh)),
        "while a publication of the agent's work is reserved"
    );
    assert!(!deliver(None), "unfenced on the generation too");
    assert_eq!(queued(), 0, "nothing queued");
    client
        .execute(
            "delete from spawn_remote_return_locks where task_id = $1",
            &[&cancelled],
        )
        .expect("released");
    assert!(deliver(Some(fresh)), "planned against the newer return");
    assert_eq!(queued(), 1, "queued once");
}

/// `spawn_remote_return_locks` made by an earlier version is brought up
/// to date in place by applying the schema again, every reservation it
/// holds taken for `uncertain` (an earlier collector left a started local
/// push `publishing`): one without `state` (R9) gets it, defaulting to
/// `publishing` for new rows; one whose check names `uncertain_remote`
/// (R10) loses that check, its `publishing` and `uncertain_remote` rows
/// both `uncertain`. Either way the named check stands after, and a state
/// it does not know is refused (23514). Applying the schema once more
/// leaves a `publishing` reservation made since as it is.
#[test]
fn an_earlier_reservation_table_is_upgraded_in_place() {
    let (store, _schema, mut client) = rj_fixture("rj_return_upgrade");
    let insert = "insert into spawn_remote_return_locks
                      (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id,
                       fence_token, deadline_ms)
                  values ($1, 'agent-task-upgrade1', 1, $2, 0, 'collector-a', 'fence-a', 0)";
    let head = "d".repeat(40);
    let refused = |client: &mut Client, task: i64| {
        client
            .execute(SQL_Q040, &[&task])
            .expect_err("an unknown state")
            .code()
            .map(|code| code.code().to_string())
    };
    let state_of = |task: i64| {
        store
            .remote_return_reservation(task)
            .expect("read")
            .expect("the row")
            .state
    };

    // R9: no `state`.
    client.batch_execute(SQL_Q041).expect("an R9 table");
    client.execute(insert, &[&1_i64, &head]).expect("an R9 row");
    store.migrate().expect("migrate");
    assert_eq!(state_of(1), ReturnState::Uncertain, "an R9 reservation");
    assert_eq!(refused(&mut client, 1).as_deref(), Some("23514"));
    let default: String = client.query_one(SQL_Q042, &[]).expect("the default").get(0);
    assert!(default.contains("'publishing'"), "{default}");

    // R10: the column's own check names `uncertain_remote`, one
    // reservation `publishing` (a local push R10 started unmarked), one
    // `uncertain_remote`.
    client.batch_execute(SQL_Q043).expect("an R10 table");
    for task in [2_i64, 3] {
        client.execute(insert, &[&task, &head]).expect("an R10 row");
    }
    client.execute(SQL_Q044, &[]).expect("an R10 state");
    store.migrate().expect("migrate");
    assert_eq!(state_of(2), ReturnState::Uncertain, "an R10 publishing row");
    assert_eq!(state_of(3), ReturnState::Uncertain, "renamed");
    assert_eq!(refused(&mut client, 2).as_deref(), Some("23514"));
    let checks: Vec<String> = client
        .query(SQL_Q045, &[])
        .expect("the checks")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert!(checks[0].contains("'uncertain'"), "{checks:?}");

    // Up to date: a reservation made since keeps its state.
    client.execute(insert, &[&4_i64, &head]).expect("a new row");
    assert_eq!(state_of(4), ReturnState::Publishing, "the column's default");
    store.migrate().expect("migrate again");
    assert_eq!(state_of(4), ReturnState::Publishing, "left as it is");
    assert_eq!(state_of(3), ReturnState::Uncertain);
}

/// A resident's task is never delivered to its session here while another
/// task of the session is delivered here (`spawn_task_delivery_submit`):
/// its worker is at work in the shared workspace, and a delivery planned
/// before it is stale. Once that task is cancelled, the delivery goes.
#[test]
fn a_local_delivery_waits_while_a_sibling_is_delivered_here() {
    let (store, _schema) = store("rj_local_sibling");
    let mission =
        add_mission(&store, "Remote agents", &json!(["/tmp/source.git"])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let first = resident_task(&store, mission, "this first").expect("a task");
    let second = resident_task(&store, mission, "then this").expect("a task");
    let principal = dispatcher();
    let deliver = |task: i64, text: &str| {
        let worker = worker_of(&store, task);
        let action = json!({"type": "input", "text": text});
        store
            .task_delivery_submit(
                task,
                &principal,
                &command_to(&worker, &format!("deliver-{task}-0"), action),
            )
            .expect("submitted or refused")
    };
    let sent = deliver(first, "this first").expect("the first sent");
    store
        .task_delivered(first, i64::try_from(sent.0).expect("an id"))
        .expect("delivered");
    assert_eq!(
        deliver(second, "then this"),
        None,
        "while the first is delivered"
    );
    store.task_cancel(first).expect("the first cancelled");
    assert!(
        deliver(second, "then this").is_some(),
        "once no other task is delivered"
    );
}

/// A dead-lettered agent job its delivered task still waits on outlives
/// the sweep until its alert is recorded: a revoke stamps its finish (so a
/// job queued long ago is not taken as old), and even past the retention
/// it stays while no `remote_agent_dead:<job>` alert is; once the alert is
/// recorded the sweep takes it.
#[test]
fn a_dead_letter_its_task_waits_on_outlives_gc_until_its_alert() {
    let (store, _schema, mut client) = rj_fixture("rj_dead_gc");
    enroll_with(&store, "mac24", 44, &mac24_spec());
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix it remotely").expect("a task");
    let id = "agent-task-dead-gc1";
    let mut agent = agent_job(id, Some("mac24"));
    deliver_agent_job(&store, task, mission, &mut agent);
    let long_ago: i64 = sql_scalar(
        &mut client,
        "now",
        "select spawn_now_ms() - 40::bigint * 86400000",
        &[],
    );
    client
        .execute(SQL_Q046, &[&id, &long_ago])
        .expect("queued long ago");
    assert!(
        store
            .node_admin("mac24", NodeAction::Revoke)
            .expect("revoke")
    );
    assert_eq!(state(&store, id).state(), RemoteJobState::DeadLetter);
    let sweep = || {
        store
            .gc_sweep(&GcPolicy {
                apply: true,
                jobs_retention_ms: 3_600_000,
                ..GcPolicy::default()
            })
            .expect("a sweep");
    };
    sweep();
    assert!(
        store.remote_job(id).expect("read").is_some(),
        "finished just now"
    );
    client
        .execute(SQL_Q047, &[&id, &long_ago])
        .expect("finished long ago");
    sweep();
    assert!(
        store.remote_job(id).expect("read").is_some(),
        "its task waits on it and no alert is recorded"
    );
    store
        .alert_record(&json!({
            "type": "alert.fired", "key": format!("remote_agent_dead:{id}"),
            "kind": "remote_agent_dead_letter", "subject": format!("task #{task}"),
            "evidence": {"job_id": id, "task": task, "reason": "revoked"},
            "text": "its remote agent job is dead-lettered", "notice": false,
        }))
        .expect("the alert");
    sweep();
    assert!(
        store.remote_job(id).expect("read").is_none(),
        "alerted: swept"
    );
}

/// A beat whose hardware telemetry is out of bounds is refused whole, as
/// `Beat::validate` refuses it; one in bounds is taken.
#[test]
fn a_beat_with_bad_hardware_telemetry_is_refused_whole() {
    let (store, _schema) = store("rj_beat_hardware");
    let n252 = enroll_with(&store, "n252", 37, &agent_spec("n252"));
    let held: [(String, i64); 0] = [];
    for (field, value) in [
        ("unready_reasons", json!(["mem_low"])),
        ("unready_reasons", json!(["mem_low", "disk_low_root"])),
        ("unready_reasons", json!(["Mem-Low"])),
        ("mem_avail_bytes", json!(3_000_000_000_000_u64)),
        ("ephemeral_ram_budget_bytes", json!(-1)),
        ("load1_milli", json!(1.5)),
        ("scratch_budget_mb", json!({"free": 2, "total": 1})),
        (
            "scratch_budget_mb",
            json!({"free": 0, "total": 8_796_093_022_208_u64}),
        ),
        (
            "disks",
            json!([{"mount_point": "/data01/", "fs_type": "xfs", "role": "data",
                           "total_bytes": 10, "avail_bytes": 1, "used_pct": 90}]),
        ),
        (
            "disks",
            json!([{"mount_point": "/", "fs_type": "ext4", "role": "data",
                           "total_bytes": 10, "avail_bytes": 1, "used_pct": 90}]),
        ),
        (
            "disks",
            json!([{"mount_point": "/data01", "fs_type": "xfs", "role": "data",
                           "read_only": true, "total_bytes": 10, "avail_bytes": 1,
                           "used_pct": 90}]),
        ),
        (
            "root_disk_misuse",
            json!({"paths": ["tmpdir", "cas"], "recommend": "/data01"}),
        ),
    ] {
        let answer = telemetry_bad_answer(&store, &n252, 4, field, &value);
        assert_eq!(answer["error"], "bad_request", "{field}: {value}");
    }
    let mut partial = agent_beat("idle", &[], 8, 1_000_000, 0, &held);
    partial.as_object_mut().unwrap().remove("mem_total_bytes");
    assert_eq!(
        beat_once(&store, &n252, &boot(1), 4, &partial)["error"],
        "bad_request"
    );
    let mut good = agent_beat("idle", &[], 8, 1_000_000, 0, &held);
    good["disks"] = json!([
        {"mount_point": "/", "fs_type": "ext4", "role": "root",
         "total_bytes": 10, "avail_bytes": 5, "used_pct": 50},
        {"mount_point": "/data01", "fs_type": "xfs", "role": "data",
         "total_bytes": 10, "avail_bytes": 9, "used_pct": 10},
        {"mount_point": "/dev/shm", "fs_type": "tmpfs", "role": "memory",
         "total_bytes": 10, "avail_bytes": 10, "used_pct": 0}]);
    good["root_disk_misuse"] = json!({"paths": ["cas", "tmpdir"], "recommend": "/data01"});
    // The widest scratch budget there is: 2^43 - 1 MiB.
    good["scratch_budget_mb"] =
        json!({"free": 8_796_093_022_207_u64, "total": 8_796_093_022_207_u64});
    assert_eq!(beat_once(&store, &n252, &boot(1), 4, &good)["ok"], true);
}

/// A beat or an agent push whose members are of the wrong JSON type is
/// refused as `bad_request`, never a database error: every array length
/// and cast is guarded by its type.
#[test]
fn members_of_the_wrong_json_type_are_refused_not_an_error() {
    let (store, _schema) = store("rj_wrong_json_types");
    let n252 = enroll_with(&store, "n252", 41, &agent_spec("n252"));
    let held: [(String, i64); 0] = [];
    for (field, value) in [
        ("disks", json!("x")),
        ("disks", json!({"mount_point": "/"})),
        ("unready_reasons", json!(5)),
        ("unready_reasons", json!("mem_low")),
        ("root_disk_misuse", json!("x")),
        (
            "root_disk_misuse",
            json!({"paths": "cas", "recommend": "/data01"}),
        ),
        ("load1_milli", json!("19200")),
        ("mem_total_bytes", json!(true)),
        ("scratch_budget_mb", json!({"free": "1", "total": 2})),
    ] {
        let answer = telemetry_bad_answer(&store, &n252, 1, field, &value);
        assert_eq!(answer["error"], "bad_request", "{field}: {value}");
    }
    let ok = beat_once(
        &store,
        &n252,
        &boot(1),
        1,
        &agent_beat("idle", &[], 8, 1_000_000, 0, &held),
    );
    assert_eq!(ok["ok"], true, "{ok}");
    for usage in [json!("x"), json!(5), json!({"usage": []}), json!(["x"])] {
        let payload = json!({"events": [], "usage": usage});
        let answer = store
            .node_gw_agent_events(&n252, &boot(1), "agent-types-0001", &payload, |answer| {
                answer["ok"] == true
            })
            .expect("an answer, not an error")
            .answer;
        assert_eq!(answer["error"], "bad_request", "usage {usage}: {answer}");
    }
}

/// W1: a job whose L0 does not fit the node's free RAM tier is granted on
/// its L1 (`scratch_mb`, same size), the row keeping its own cost; with
/// neither free, nothing. A young job waits for a fresh node that ranks
/// strictly better (L0 before L1), then goes to any.
#[test]
fn a_job_spills_to_l1_and_waits_briefly_for_a_better_node() {
    let (store, _schema, mut client) = rj_fixture("rj_spill_place");
    let fast = enroll(&store, "nfast", 33, &json!({}));
    let slow = enroll(&store, "nslow", 34, &json!({}));
    let with_scratch = |tmpfs: i64, scratch: i64| {
        let mut body = beat(&[], &[], 2, tmpfs);
        body["scratch_budget_mb"] = json!({"free": scratch, "total": scratch.max(1)});
        body
    };
    // Fresh, and room on L0 for it.
    beat_once(&store, &fast, &boot(1), 1, &with_scratch(262_144, 0));
    store
        .remote_job_enqueue(&job(
            "gate-spill-0001",
            &[],
            &[("gate_sandbox", 1), ("tmpfs_mb", 20_480)],
        ))
        .expect("enqueue");
    // The slow node could take it on L1 only: it waits for the fast one.
    let waited = beat_once(&store, &slow, &boot(1), 1, &with_scratch(0, 100_000));
    assert_eq!(
        granted_costs(&waited),
        [],
        "left to a node that ranks better"
    );
    // Past the wait, any node that may run it takes it, on L1.
    client.batch_execute(SQL_Q048).expect("age the job");
    let spilled = beat_once(&store, &slow, &boot(1), 2, &with_scratch(0, 100_000));
    assert_eq!(
        granted_costs(&spilled),
        [(
            "gate-spill-0001".to_string(),
            json!({"gate_sandbox": 1, "scratch_mb": 20_480})
        )]
    );
    assert_eq!(
        state(&store, "gate-spill-0001").cost,
        json!({"gate_sandbox": 1, "tmpfs_mb": 20_480}),
        "a spill at placement is not stored"
    );
    // Neither tier has room: nothing, however old the job.
    store
        .remote_job_enqueue(&job(
            "gate-spill-0002",
            &[],
            &[("gate_sandbox", 1), ("tmpfs_mb", 20_480)],
        ))
        .expect("enqueue");
    client.batch_execute(SQL_Q049).expect("age the job");
    let mut full = with_scratch(0, 10_000);
    full["leases"] = json!([{"job_id": "gate-spill-0001", "lease_epoch": 1}]);
    assert_eq!(
        granted_costs(&beat_once(&store, &slow, &boot(1), 3, &full)),
        []
    );
}

/// W1 never spills a zero L0 key onto a positive L1 charge: a job of
/// `tmpfs_mb: 0` and `scratch_mb` waits for a node with that much L1,
/// rather than going to one without any at a charge of nothing.
#[test]
fn a_zero_l0_key_never_erases_the_l1_charge() {
    let (store, _schema) = store("rj_spill_zero_l0");
    let node = enroll(&store, "nzero", 39, &json!({}));
    store
        .remote_job_enqueue(&job(
            "gate-zero-l0-0001",
            &[],
            &[("gate_sandbox", 1), ("tmpfs_mb", 0), ("scratch_mb", 20_480)],
        ))
        .expect("enqueue");
    // Plenty of L0, no L1: nothing.
    let no_scratch = beat(&[], &[], 2, 262_144);
    assert_eq!(
        granted_costs(&beat_once(&store, &node, &boot(1), 1, &no_scratch)),
        []
    );
    // Its L1 free: granted at its own charge.
    let mut scratch = beat(&[], &[], 2, 262_144);
    scratch["scratch_budget_mb"] = json!({"free": 100_000, "total": 100_000});
    assert_eq!(
        granted_costs(&beat_once(&store, &node, &boot(1), 2, &scratch)),
        [(
            "gate-zero-l0-0001".to_string(),
            json!({"gate_sandbox": 1, "scratch_mb": 20_480, "tmpfs_mb": 0})
        )]
    );
}

/// W3: a job the node's watchdog stopped for its RAM tier is queued again
/// spilled (stored), with one more attempt and the node not excluded, so
/// the same node runs it on L1; any other evidence excludes the node.
#[test]
fn a_tmpfs_budget_fault_requeues_the_job_spilled_on_the_same_node() {
    let (store, _schema, mut client) = rj_fixture("rj_spill_fault");
    let node = enroll(&store, "nspill", 35, &json!({}));
    let id = "gate-w3-00000001";
    store
        .remote_job_enqueue(&job(id, &[], &[("gate_sandbox", 1), ("tmpfs_mb", 20_480)]))
        .expect("enqueue");
    let first = beat_once(&store, &node, &boot(1), 1, &beat(&[], &[], 1, 262_144));
    assert_eq!(grants(&first), [(id.to_string(), 1)]);
    complete(&store, &node, id, 1);
    let fault = store
        .remote_job_fault(id, 1, "tmpfs_budget_exceeded", false, FaultNext::Queued)
        .expect("a fault");
    assert!(
        matches!(
            fault,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                poison: false,
                ..
            }
        ),
        "{fault:?}"
    );
    let job = state(&store, id);
    assert_eq!(
        (
            job.state(),
            job.cost.clone(),
            job.max_attempts,
            job.excluded_nodes.clone()
        ),
        (
            RemoteJobState::Queued,
            json!({"gate_sandbox": 1, "scratch_mb": 20_480}),
            3,
            Vec::<String>::new()
        )
    );
    let spill: Value = client
        .query_one(SQL_Q050, &[])
        .expect("the fault record")
        .get(0);
    assert_eq!(spill, json!(true));
    // The same node, on L1.
    let mut body = beat(&[], &[], 1, 0);
    body["scratch_budget_mb"] = json!({"free": 50_000, "total": 50_000});
    let again = beat_once(&store, &node, &boot(1), 2, &body);
    assert_eq!(
        granted_costs(&again),
        [(
            id.to_string(),
            json!({"gate_sandbox": 1, "scratch_mb": 20_480})
        )]
    );
    // Spilled already: the next such fault is an ordinary one.
    complete(&store, &node, id, 3);
    store
        .remote_job_fault(id, 3, "tmpfs_budget_exceeded", false, FaultNext::Queued)
        .expect("a fault");
    let job = state(&store, id);
    assert_eq!(
        (job.max_attempts, job.excluded_nodes.clone()),
        (3, vec![node.clone()])
    );
}

/// One model call's usage entry, as `ledger_payload` keys it: as the
/// entry that carried it.
fn usage_entry(key: &str) -> Value {
    json!({"source_event_id": key,
           "kind": {"name": "model.usage",
                    "detail": {"message_id": key, "model": "claude-opus-5-5",
                               "at_ms": 1_764_400_000_000_u64, "input_tokens": 10,
                               "output_tokens": 2, "cache_write_tokens": 0,
                               "cache_read_tokens": 0}}})
}

/// A node's late usage for an agent job it held lands under the job's
/// execution after the job left it: requeued on L1 by a W3 fault (the
/// node not excluded and no longer its holder), or fenced away from it.
/// Never answered `ok` and dropped.
#[test]
fn an_agents_late_usage_lands_after_a_spill_or_a_fence() {
    let (store, _schema) = store("rj_agent_late_usage");
    let id = "agent-late-usage-01";
    let n252 = agent_granted_once(&store, "n252", 38, id);
    let late = |key: &str| -> Value {
        let payload = json!({"events": [], "usage": [usage_entry(key)]});
        agent_events_ok(&store, &n252, id, &payload, "agent events")
    };
    let landed = |answer: &Value| {
        assert_eq!(
            (
                &answer["execution_id"],
                &answer["usage_inserted"],
                &answer["usage_dropped"]
            ),
            (&json!(format!("exec_{id}")), &json!(1), &json!(0)),
            "{answer}"
        );
    };

    // W3: the watchdog's spill queues it again, the node not excluded.
    complete(&store, &n252, id, 1);
    store
        .remote_job_fault(id, 1, "tmpfs_budget_exceeded", false, FaultNext::Queued)
        .expect("a fault");
    let spilled = state(&store, id);
    assert_eq!(
        (spilled.state(), spilled.excluded_nodes.clone()),
        (RemoteJobState::Queued, Vec::<String>::new())
    );
    landed(&late("n252:late-1"));

    // Leased again on L1, then fenced by a beat that does not hold it.
    let again = beat_once(
        &store,
        &n252,
        &boot(1),
        2,
        &agent_beat("idle", &[], 8, 0, 50_000, &[]),
    );
    assert_eq!(grants(&again), [(id.to_string(), 3)]);
    let lost = beat_once(
        &store,
        &n252,
        &boot(1),
        3,
        &agent_beat("idle", &[], 8, 0, 0, &[]),
    );
    assert_eq!(lost["ok"], true, "{lost}");
    assert_ne!(state(&store, id).state(), RemoteJobState::Leased);
    landed(&late("n252:late-2"));

    // A node that never held it ties nothing.
    let n199 = enroll_with(&store, "n199", 39, &agent_spec("n199"));
    beat_once(
        &store,
        &n199,
        &boot(1),
        1,
        &agent_beat("idle", &[], 0, 0, 0, &[]),
    );
    let stranger = agent_events_ok(
        &store,
        &n199,
        id,
        &json!({"events": [], "usage": [usage_entry("n199:late-3")]}),
        "agent events",
    );
    assert_eq!(stranger["execution_id"], Value::Null, "{stranger}");
}

/// An observation keyed like a usage record (`k:usage`) and the entry `k`
/// that carries a model call's usage both land: the usage record is
/// source `usage`, the observations `observer`, so neither key shadows
/// the other, and the call reaches the cost fold under the job's task.
#[test]
fn an_observation_keyed_like_usage_never_shadows_the_usage_record() {
    let (store, _schema, mut client) = rj_fixture("rj_usage_namespace");
    let id = "agent-usage-keys-01";
    let n252 = agent_granted_once(&store, "n252", 41, id);
    let observed = |key: &str, event_kind: &str| {
        json!({"source_event_id": key,
               "kind": {"name": "agent.observed",
                        "detail": {"terminal_address": id, "event_kind": event_kind}}})
    };
    let payload = json!({
        "events": [observed("k:usage", "tool_started"), observed("k", "model_usage")],
        "usage": [usage_entry("k")]
    });
    let answer = agent_events_ok(&store, &n252, id, &payload, "agent events");
    assert_eq!(
        (
            &answer["inserted"],
            &answer["usage_inserted"],
            &answer["usage_dropped"]
        ),
        (&json!(2), &json!(1), &json!(0)),
        "{answer}"
    );
    let recorded: Vec<(String, String)> = client
        .query(SQL_Q051, &[&format!("exec_{id}")])
        .expect("the job's events")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let pair = |from: &str, key: &str| (from.to_string(), key.to_string());
    assert_eq!(
        recorded,
        [
            pair("observer", "k:usage"),
            pair("observer", "k"),
            pair("usage", "k")
        ]
    );
    store.cost_record(&json!({})).expect("the cost fold");
    let folded: Vec<(String, String, Option<i64>)> = client
        .query(SQL_Q052, &[])
        .expect("the folded call")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        folded,
        [(format!("remote:{id}:k"), format!("exec_{id}"), Some(42))]
    );
}

/// An agent job runtime 2 would refuse is never queued: the ledger
/// checks at enqueue what Go's `startRuntime2` checks at the node, and
/// that the terminal is the job (its usage's execution).
#[test]
fn an_agent_job_runtime_2_would_refuse_is_never_queued() {
    type Change = fn(&mut RemoteJobSpec);
    let (store, _schema) = store("rj_agent_admission");
    let cases: [(&str, Change); 14] = [
        ("terminal", |j| {
            j.spec["inputs"]["terminal"] = json!("t7");
        }),
        ("no terminal", |j| {
            j.spec["inputs"].as_object_mut().unwrap().remove("terminal");
        }),
        ("no workspace", |j| {
            j.spec["inputs"]
                .as_object_mut()
                .unwrap()
                .remove("workspace");
        }),
        ("repo ..", |j| {
            j.spec["inputs"]["workspace"]["repo"] = json!("spawn..git");
        }),
        ("working_dir", |j| {
            j.spec["inputs"]["working_dir"] = json!("spawn");
        }),
        ("no engine slot", |j| {
            j.cost.remove("agent_claude");
        }),
        ("both tiers", |j| {
            j.cost.insert("scratch_mb".into(), 1);
        }),
        ("unattended, interactive", |j| {
            j.spec["inputs"]["prompt_mode"] = json!("interactive");
        }),
        ("unattended, no tier", |j| {
            j.cost.remove("tmpfs_mb");
        }),
        ("unattended, attended-only engine", |j| {
            j.spec["inputs"]["engine"] = json!("gemini");
            j.cost.remove("agent_claude");
            j.cost.insert("agent_gemini".into(), 1);
        }),
        ("attended, oneshot", |j| {
            j.attended_on = Some("mac24".into());
            j.cost.remove("tmpfs_mb");
        }),
        // A resumed session names its native session, a non-empty one; any
        // other names none (Rust's `AgentInputs::validate`).
        ("resume without its session", |j| {
            attend(j, "resume");
        }),
        ("resume with an empty session", |j| {
            attend(j, "resume");
            j.spec["inputs"]["resume_native_session_id"] = json!("");
        }),
        ("a session outside resume", |j| {
            attend(j, "interactive");
            j.spec["inputs"]["resume_native_session_id"] = json!("nat-1");
        }),
    ];
    assert_agent_admission_arms(&store, "agent-refused", &cases);
    let mut attended_tmpfs = agent_job("agent-attended-l0", Some("mac24"));
    attended_tmpfs.cost.insert("tmpfs_mb".into(), 1);
    assert!(
        store.remote_job_enqueue(&attended_tmpfs).is_err(),
        "attended on L0"
    );
    // Not vacuous: each shape, unchanged, is queued.
    store
        .remote_job_enqueue(&agent_job("agent-admitted-01", None))
        .expect("unattended");
    store
        .remote_job_enqueue(&agent_job("agent-admitted-02", Some("mac24")))
        .expect("attended");
    let mut unattended_scratch = agent_job("agent-admitted-03", None);
    unattended_scratch.cost.remove("tmpfs_mb");
    unattended_scratch.cost.insert("scratch_mb".into(), 32_768);
    store
        .remote_job_enqueue(&unattended_scratch)
        .expect("unattended on L1");
    let mut resumed = agent_job("agent-admitted-04", None);
    attend(&mut resumed, "resume");
    resumed.spec["inputs"]["resume_native_session_id"] = json!("nat-1");
    store
        .remote_job_enqueue(&resumed)
        .expect("an attended session resumed");

    // `agy` joins the unattended allowlist: an oneshot L0 job charging
    // `agent_agy` (with its Gemini orchestrator model as input) is admitted.
    let mut agy = agent_job("agent-admitted-05", None);
    agy.spec["inputs"]["engine"] = json!("agy");
    agy.spec["inputs"]["model"] = json!("gemini-pro-orchestrator-neon");
    agy.cost.remove("agent_claude");
    agy.cost.insert("agent_agy".into(), 1);
    store
        .remote_job_enqueue(&agy)
        .expect("an unattended agy oneshot with the agent_agy slot is admitted");
}

/// Makes `job` attended on Mac24 (no L0), started as `mode`.
fn attend(job: &mut RemoteJobSpec, mode: &str) {
    job.attended_on = Some("mac24".into());
    job.cost.remove("tmpfs_mb");
    job.spec["inputs"]["prompt_mode"] = json!(mode);
}

/// An agent job whose grant the gateway would refuse is never queued
/// either, so it is never granted, refused and requeued over and over: a
/// `prompt_mode` it does not know, an optional input of the wrong type, a
/// timeout past 2^53, an env name outside `AGENT_GRANT_ENV`, a grant over
/// 32 KiB.
#[test]
fn an_agent_job_the_gateway_cannot_grant_is_never_queued() {
    type Change = fn(&mut RemoteJobSpec);
    let (store, _schema) = store("rj_agent_grantable");
    let cases: [(&str, Change); 7] = [
        ("unknown prompt_mode", |j| attend(j, "chat")),
        ("prompt_mode not a string", |j| {
            j.spec["inputs"]["prompt_mode"] = json!(1);
        }),
        ("model not a string", |j| {
            j.spec["inputs"]["model"] = json!(5);
        }),
        ("turn timeout past 2^53", |j| {
            j.spec["inputs"]["turn_timeout_s"] = json!(9_007_199_254_740_992_u64);
        }),
        ("timeout not an integer", |j| {
            j.spec["timeout_s"] = json!(1.5);
        }),
        ("env outside the allowlist", |j| {
            j.spec["env"] = json!({"PATH": "/tmp"});
        }),
        ("over 32 KiB", |j| {
            j.spec["inputs"]["initial_prompt"] = json!("x".repeat(32768));
        }),
    ];
    assert_agent_admission_arms(&store, "agent-ungrantable", &cases);
    // Not vacuous: the same inputs in bounds are queued.
    let mut fine = agent_job("agent-grantable-0001", None);
    fine.spec["inputs"]["model"] = json!("claude-opus-5-5");
    fine.spec["inputs"]["turn_timeout_s"] = json!(900);
    fine.spec["inputs"]["initial_prompt"] = json!("x".repeat(4096));
    fine.spec["env"] = json!({"SPAWN_TASK_ID": "42", "LANG": "C.UTF-8"});
    store.remote_job_enqueue(&fine).expect("in bounds");
}

/// An artifact the gateway takes: a known role, a `sha256:` digest, an
/// integer size and `url`.
fn artifact(url: &str) -> Value {
    json!({"role": "delta_bundle", "digest": format!("sha256:{}", "a".repeat(64)),
           "size": 1024, "url": url})
}

/// Admission reads `spec.requires` and `spec.artifact_urls` as the
/// gateway's `JobSpec` does, counts them toward the 32 KiB grant, takes a
/// tier key only as a positive charge, and an id only as an execution
/// id's body (no `.`: its events name `exec_<job_id>`).
#[test]
fn an_agent_jobs_holds_artifacts_tiers_and_id_are_the_gateways() {
    type Change = fn(&mut RemoteJobSpec);
    let (store, _schema) = store("rj_agent_spec_fields");
    let cases: [(&str, Change); 16] = [
        ("a dotted id", |j| {
            j.job_id = "agent.dotted-0001".into();
            j.spec["inputs"]["terminal"] = json!("agent.dotted-0001");
        }),
        ("a zero L0 key beside L1", |j| {
            j.cost.insert("tmpfs_mb".into(), 0);
            j.cost.insert("scratch_mb".into(), 20_480);
        }),
        ("a negative L1 key", |j| {
            j.cost.insert("scratch_mb".into(), -1);
        }),
        ("requires not an object", |j| {
            j.spec["requires"] = json!(["pg"]);
        }),
        ("a hold not a string", |j| {
            j.spec["requires"] = json!({"registry": 5});
        }),
        ("artifact_urls not an array", |j| {
            j.spec["artifact_urls"] = json!({"url": "/node/v1/artifacts/x"});
        }),
        ("an artifact not an object", |j| {
            j.spec["artifact_urls"] = json!(["/node/v1/artifacts/x"]);
        }),
        ("an unknown role", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1/artifacts/x")]);
            j.spec["artifact_urls"][0]["role"] = json!("source_tarball");
        }),
        ("a blake3 digest", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1/artifacts/x")]);
            j.spec["artifact_urls"][0]["digest"] = json!(format!("blake3:{}", "a".repeat(64)));
        }),
        ("a fractional size", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1/artifacts/x")]);
            j.spec["artifact_urls"][0]["size"] = json!(1.5);
        }),
        ("a size as text", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1/artifacts/x")]);
            j.spec["artifact_urls"][0]["size"] = json!("1024");
        }),
        ("a dot-dot segment", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1/artifacts/../keys")]);
        }),
        ("a double slash", |j| {
            j.spec["artifact_urls"] = json!([artifact("/node/v1//artifacts/x")]);
        }),
        ("outside /node/v1/", |j| {
            j.spec["artifact_urls"] = json!([artifact("/admin/artifacts/x")]);
        }),
        ("plain http", |j| {
            j.spec["artifact_urls"] = json!([artifact("http://example.com/x")]);
        }),
        ("over 32 KiB in artifacts", |j| {
            let long = format!("https://example.com/{}", "x".repeat(2000));
            j.spec["artifact_urls"] = Value::Array(vec![artifact(&long); 17]);
        }),
    ];
    assert_agent_admission_arms(&store, "agent-specfield", &cases);
    // Not vacuous: holds and artifacts in bounds are queued, both URL kinds.
    let mut fine = agent_job("agent-specfield-ok01", None);
    fine.spec["requires"] = json!({"toolchain": "1.95", "pg": null});
    fine.spec["artifact_urls"] = json!([
        artifact("/node/v1/artifacts/sha256:abc?part=1"),
        artifact("https://example.com/x")
    ]);
    store.remote_job_enqueue(&fine).expect("in bounds");
}

/// The candidate scan takes the jobs a node may run at all before its
/// limit of 32: forty attended jobs pinned to a node that is offline,
/// ahead in the queue, never starve the gate and the unattended agent
/// behind them.
#[test]
fn jobs_pinned_elsewhere_never_starve_the_ones_behind_them() {
    let (store, _schema) = store("rj_agent_starve");
    let n252 = enroll_with(&store, "n252", 40, &agent_spec("n252"));
    for n in 0..40 {
        let mut pinned = agent_job(&format!("agent-pinned-{n:05}"), Some("mac24"));
        pinned.priority = Some(10);
        store.remote_job_enqueue(&pinned).expect("enqueue");
    }
    store
        .remote_job_enqueue(&job("gate-behind-00001", &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    store
        .remote_job_enqueue(&agent_job("agent-behind-0001", None))
        .expect("enqueue");
    let answer = idle_beat(&store, &n252, 1);
    let mut granted: Vec<String> = grants(&answer).into_iter().map(|(id, _)| id).collect();
    granted.sort();
    assert_eq!(
        granted,
        ["agent-behind-0001", "gate-behind-00001"],
        "{answer}"
    );
}

/// An agent's return comes only from an agent job; a completed agent job
/// waits for collection at its result's epoch, until it is judged.
#[test]
fn an_agent_return_is_an_agent_jobs_and_waits_for_collection() {
    let (store, _schema) = store("rj_agent_return");
    let node = enroll_with(&store, "n252", 36, &agent_spec("n252"));
    store
        .remote_job_enqueue(&job("gate-return-0001", &[], &[("gate_sandbox", 1)]))
        .expect("enqueue");
    store
        .remote_job_enqueue(&agent_job("agent-return-0001", None))
        .expect("enqueue");
    let answer = idle_beat(&store, &node, 1);
    assert_eq!(
        grants(&answer),
        [
            ("gate-return-0001".to_string(), 1),
            ("agent-return-0001".to_string(), 1)
        ]
    );
    let returned = result_at_1('a', true);
    assert!(
        !gw_result_answer(&store, &node, "gate-return-0001", 1, &returned, "a result"),
        "a gate returns no agent work"
    );
    assert_eq!(
        state(&store, "gate-return-0001").state(),
        RemoteJobState::Leased
    );
    assert_eq!(store.remote_agent_jobs_completed().expect("list"), []);
    assert!(gw_result_answer(
        &store,
        &node,
        "agent-return-0001",
        1,
        &returned,
        "a result"
    ));
    assert_eq!(
        store.remote_agent_jobs_completed().expect("list"),
        [spawn_postgres::RemoteAgentCompleted {
            job_id: "agent-return-0001".to_string(),
            lease_epoch: 1,
            task_id: Some(42),
            node: "n252".to_string(),
        }]
    );
    assert!(
        store
            .remote_job_valid("agent-return-0001", 1)
            .expect("valid")
    );
    assert_eq!(
        store.remote_agent_jobs_completed().expect("list"),
        [],
        "judged: collected"
    );
}

/// The kind check takes `agent` in place on a database made before AR-5C,
/// and `attended_on` names a node of an agent job only.
#[test]
fn the_agent_kind_migrates_in_place_and_attended_on_is_an_agents() {
    let (store, _schema, mut client) = rj_fixture("rj_agent_kind");
    let definition = |client: &mut Client| -> String {
        client
            .query_one(SQL_Q053, &[])
            .expect("the kind check")
            .get(0)
    };
    let fresh = definition(&mut client);
    assert!(fresh.contains("'agent'"), "{fresh}");
    client.batch_execute(SQL_Q054).expect("the stage-1 check");
    assert!(
        store
            .remote_job_enqueue(&agent_job("agent-kind-00001", None))
            .is_err()
    );
    store.migrate().expect("migrate");
    assert_eq!(definition(&mut client), fresh);
    store
        .remote_job_enqueue(&agent_job("agent-kind-00001", Some("n252")))
        .expect("an attended agent job");
    let mut gate = job("gate-kind-000001", &[], &[("gate_sandbox", 1)]);
    gate.attended_on = Some("n252".to_string());
    assert!(
        store.remote_job_enqueue(&gate).is_err(),
        "a gate is never attended"
    );
    for name in ["", "-n252", "n252/t7", &"n".repeat(64)] {
        assert!(
            store
                .remote_job_enqueue(&agent_job("agent-kind-00002", Some(name)))
                .is_err(),
            "{name:?}"
        );
    }
    let stored: Option<String> = sql_scalar(&mut client, "the job", SQL_Q055, &[]);
    assert_eq!(stored.as_deref(), Some("n252"));
}

/// A remote delivery is one step: the task's own agent job queued and
/// `task.delivered` recorded naming it, or nothing.
#[test]
fn a_remote_delivery_queues_the_tasks_agent_job_with_its_record() {
    let (store, _schema, mut client) = rj_fixture("rj_delivered_remote");
    let mission = add_mission(&store, "Remote agents", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix it remotely").expect("a task");
    let mut agent = agent_job("agent-task-000001", None);
    agent.task_id = Some(task);
    agent.mission_id = Some(mission);
    let worker = worker_of(&store, task);
    let fence = worker_fence(&worker);
    let mut gate = job("gate-task-0000001", &[], &[("gate_sandbox", 1)]);
    gate.task_id = Some(task);
    assert!(
        store.task_delivered_remote(task, &fence, &gate).is_err(),
        "a gate"
    );
    let mut other = agent.clone();
    other.task_id = Some(task + 1);
    assert!(
        store.task_delivered_remote(task, &fence, &other).is_err(),
        "another task"
    );
    assert!(store.remote_job("agent-task-000001").unwrap().is_none());

    assert!(
        store
            .task_delivered_remote(task, &fence, &agent)
            .expect("delivered")
    );
    let job = state(&store, "agent-task-000001");
    assert_eq!(
        (job.kind, job.state(), job.task_id),
        (RemoteJobKind::Agent, RemoteJobState::Queued, Some(task))
    );
    let (task_state, records): (String, i64) = {
        let row = client.query_one(SQL_Q056, &[&task]).expect("the task");
        (row.get(0), row.get(1))
    };
    assert_eq!((task_state.as_str(), records), ("delivered", 1));
    // Delivered already: refused, and nothing more is queued.
    let mut again = agent;
    again.job_id = "agent-task-000002".to_string();
    assert!(
        !store
            .task_delivered_remote(task, &fence, &again)
            .expect("answered")
    );
    assert!(store.remote_job("agent-task-000002").unwrap().is_none());
}

/// A task delivered to a remote agent job is busy by the job's own events
/// (`task_activity`, which `task_stalled` reads): its node's
/// `agent.observed` entries and its usage under `exec_<job_id>` move
/// `at_ms`, and its `tool_started` entries count as tool calls; another
/// job's events never do.
#[test]
fn a_remote_tasks_activity_is_its_jobs_observations_and_usage() {
    let (store, _schema) = store("rj_remote_activity");
    let mission = add_mission(&store, "Remote activity", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "work remotely").expect("a task");
    let id = "agent-activity-0001";
    let mut agent = agent_job(id, None);
    deliver_agent_job(&store, task, mission, &mut agent);
    let other = "agent-activity-0002";
    store
        .remote_job_enqueue(&agent_job(other, None))
        .expect("enqueue the other");
    let activity = || store.task_activity().expect("activity")[task.to_string()].clone();
    let quiet = &activity();
    assert_eq!(
        (&quiet["at_ms"], &quiet["event"], &quiet["tool_calls"]),
        (&Value::Null, &Value::Null, &json!(0)),
        "{quiet}"
    );

    let n252 = enroll_with(&store, "n252", 42, &agent_spec("n252"));
    let granted = idle_beat(&store, &n252, 1);
    assert_eq!(grants(&granted).len(), 2, "{granted}");
    let observed = |key: &str| {
        json!({"source_event_id": key,
               "kind": {"name": "agent.observed",
                        "detail": {"engine": "claude", "fidelity": "session_enriched",
                                   "origins": ["native_session"], "event_kind": "tool_started",
                                   "summary": "ran check", "metadata": {}}}})
    };
    let push = |terminal: &str, payload: &Value| {
        let answer = agent_events_ok(&store, &n252, terminal, payload, "agent events");
        assert_eq!(answer["ok"], true, "{answer}");
    };
    // The other job's events: never this task's.
    push(
        other,
        &json!({"events": [observed("obs-other-1")], "usage": [usage_entry("use-other-1")]}),
    );
    let still = &activity();
    assert_eq!(
        (&still["event"], &still["tool_calls"]),
        (&Value::Null, &json!(0))
    );

    push(
        id,
        &json!({"events": [observed("obs-1"), observed("obs-2")]}),
    );
    let busy = &activity();
    assert_eq!(
        (&busy["event"], &busy["tool_calls"]),
        (&json!("agent.observed"), &json!(2)),
        "{busy}"
    );
    assert!(busy["at_ms"].is_i64(), "{busy}");
    push(id, &json!({"events": [], "usage": [usage_entry("use-1")]}));
    let used = &activity();
    assert_eq!(
        (&used["event"], &used["tool_calls"]),
        (&json!("model.usage"), &json!(2)),
        "{used}"
    );
}

/// Admission reads a job's terminal, artifact sizes and tier charges as
/// the gateway deserializes them: the terminal the very string of the job
/// id (never the number an all-digit id reads as), a size below 2^53, a
/// tier charge a positive integer below 2^53 (never zero, fractional,
/// negative or past 2^53, before placement casts it).
#[test]
fn an_agent_jobs_terminal_sizes_and_tier_charges_are_exact() {
    let (store, _schema, mut client) = rj_fixture("rj_agent_exact_numbers");
    let mut digits = agent_job("12345678", None);
    digits.spec["inputs"]["terminal"] = json!(12_345_678);
    assert!(
        store.remote_job_enqueue(&digits).is_err(),
        "a numeric terminal"
    );
    digits.spec["inputs"]["terminal"] = json!("12345678");
    store
        .remote_job_enqueue(&digits)
        .expect("the same id as a string");

    let sized = |id: &str, size: u64| {
        let mut job = agent_job(id, None);
        job.spec["artifact_urls"] = json!([{"role": "delta_bundle",
            "digest": format!("sha256:{}", "a".repeat(64)), "size": size,
            "url": "https://example.com/x"}]);
        job
    };
    assert!(
        store
            .remote_job_enqueue(&sized("agent-exact-size-01", 9_007_199_254_740_992))
            .is_err(),
        "a size of 2^53"
    );
    store
        .remote_job_enqueue(&sized("agent-exact-size-02", 9_007_199_254_740_991))
        .expect("2^53 - 1");
    let mut wide = agent_job("agent-exact-tier-01", None);
    wide.cost.insert("tmpfs_mb".into(), 9_007_199_254_740_992);
    assert!(store.remote_job_enqueue(&wide).is_err(), "an L0 of 2^53");

    // What the typed spec cannot carry, through the check itself.
    let base = serde_json::to_value(agent_job("agent-exact-tier-02", None)).expect("json");
    let mut problem = |cost: Value| -> Option<String> {
        let mut job = base.clone();
        job["cost"] = cost;
        client
            .query_one("select spawn_remote_agent_job_problem($1)", &[&job])
            .expect("checked")
            .get(0)
    };
    for tmpfs in [
        json!(1.5),
        json!(0),
        json!(-1),
        json!("32768"),
        json!(1e300),
    ] {
        assert_eq!(
            problem(json!({"agent_claude": 1, "tmpfs_mb": tmpfs})).as_deref(),
            Some("tier"),
            "tmpfs_mb {tmpfs}"
        );
    }
    assert_eq!(
        problem(json!({"agent_claude": 1, "scratch_mb": 2.5})).as_deref(),
        Some("tier")
    );
    assert_eq!(
        problem(json!({"agent_claude": 1, "tmpfs_mb": 32_768})),
        None,
        "not vacuous"
    );
}

/// A fault judged `keep` closes the completion like any judging: the epoch
/// moves, so an agent job kept is not listed for collection again, and
/// neither a second fault nor a valid judging at the old epoch applies.
#[test]
fn a_kept_agent_fault_is_never_collected_or_judged_again() {
    let (store, _schema) = store("rj_agent_kept_fault");
    let id = "agent-kept-000001";
    let node = agent_granted_once(&store, "n252", 43, id);
    let returned = result_at_1('a', true);
    assert!(gw_result_answer(
        &store, &node, id, 1, &returned, "a result"
    ));
    assert_eq!(agent_completed_pairs(&store), vec![(id.to_string(), 1)]);
    let kept = store
        .remote_job_fault(id, 1, "unreadable_result", false, FaultNext::Keep)
        .expect("a fault");
    assert!(
        matches!(
            kept,
            FaultOutcome::Applied {
                next: FaultNext::Keep,
                ..
            }
        ),
        "{kept:?}"
    );
    let row = state(&store, id);
    assert_eq!(
        (row.state(), row.lease_epoch),
        (RemoteJobState::Completed, 2)
    );
    assert_eq!(
        store.remote_agent_jobs_completed().expect("list"),
        [],
        "judged: never collected again"
    );
    assert_eq!(
        store
            .remote_job_fault(id, 1, "unreadable_result", false, FaultNext::Keep)
            .expect("a second fault"),
        FaultOutcome::NotApplied
    );
    assert!(!store.remote_job_valid(id, 1).expect("a stale valid"));
}

/// Admission reads an agent job's engine and workspace as the strings the
/// grant's inputs are, and every pool's charge as a positive integer below
/// 2^53. jsonb keeps a number as its numeric: an exponent that is a whole
/// number in range (`1.5e1`, `1e3`) is stored and sent as `15`, `1000`,
/// and so taken; one that is not (`1e-1`, `1.5e0`, `1e16`) is refused.
#[test]
fn an_agent_jobs_inputs_and_every_charge_have_the_grants_types() {
    type Change = fn(&mut RemoteJobSpec);
    let (store, _schema, mut client) = rj_fixture("rj_agent_wire_types");
    let cases: [(&str, Change); 4] = [
        ("a numeric repo", |j| {
            j.spec["inputs"]["workspace"]["repo"] = json!(123);
        }),
        ("a numeric base of 40 digits", |j| {
            j.spec["inputs"]["workspace"]["base"] = json!(1e39);
        }),
        ("a numeric engine", |j| {
            j.spec["inputs"]["engine"] = json!(123);
            j.cost.remove("agent_claude");
            j.cost.insert("agent_123".into(), 1);
        }),
        ("a negative extra charge", |j| {
            j.cost.insert("gpu".into(), -1);
        }),
    ];
    assert_agent_admission_arms(&store, "agent-wiretype", &cases);

    // The cost as JSON text, exponents as written.
    let base = serde_json::to_value(agent_job("agent-wiretype-ok01", None)).expect("json");
    let mut problem = |cost: &str| -> Option<String> {
        client
            .query_one(SQL_Q057, &[&base, &cost])
            .expect("checked")
            .get(0)
    };
    for (cost, expected) in [
        (r#"{"agent_claude": 1, "tmpfs_mb": 1e-1}"#, Some("tier")),
        (r#"{"agent_claude": 1, "tmpfs_mb": 1.5e0}"#, Some("tier")),
        (r#"{"agent_claude": 1, "tmpfs_mb": 1e16}"#, Some("tier")),
        (r#"{"agent_claude": 1, "tmpfs_mb": 1.5e1}"#, None),
        (r#"{"agent_claude": 1, "tmpfs_mb": 1e3}"#, None),
        (
            r#"{"agent_claude": 1, "tmpfs_mb": 8, "gpu": 1e-1}"#,
            Some("cost"),
        ),
        (
            r#"{"agent_claude": 1, "tmpfs_mb": 8, "gpu": 1e16}"#,
            Some("cost"),
        ),
        (
            r#"{"agent_claude": 1, "tmpfs_mb": 8, "gpu": 0}"#,
            Some("cost"),
        ),
        (
            r#"{"agent_claude": 1, "tmpfs_mb": 8, "gpu": "1"}"#,
            Some("cost"),
        ),
        (r#"{"agent_claude": 1.0, "tmpfs_mb": 8}"#, Some("cost")),
        (r#"{"agent_claude": 1, "tmpfs_mb": 8, "gpu": 1.5e1}"#, None),
    ] {
        assert_eq!(problem(cost).as_deref(), expected, "{cost}");
    }
}

/// A result sent at epoch 1, as the gateway records it (the metadata line
/// names its epoch; `digest` repeated is its line's SHA-256), with an
/// agent's return when `agent`.
fn result_at_1(digest: char, agent: bool) -> Value {
    let mut body = result(0, digest);
    body["lease_epoch"] = json!(1);
    if agent {
        body["agent_return"] = json!({"base": "c".repeat(40), "head": "d".repeat(40),
                                      "bundle_bytes": 81, "bundle_sha256": "b".repeat(64),
                                      "report": "done"});
    }
    body
}

/// Host disk GC keeps an agent job's result while it is completed and not
/// yet judged (the integrator collects its bundle from it); judging it,
/// valid or a kept fault, releases it.
#[test]
fn an_unjudged_agent_result_is_kept_from_gc_until_judged() {
    let (store, _schema) = store("rj_agent_gc_refs");
    let (valid, kept) = ("agent-gcref-000001", "agent-gcref-000002");
    let node = agent_pair_granted_once(&store, "n252", 44, valid, kept);
    assert_eq!(
        active_ref_ids(&store, "refs"),
        BTreeSet::from([valid.into(), kept.into()])
    );
    for id in [valid, kept] {
        assert!(gw_result_answer(
            &store,
            &node,
            id,
            1,
            &result_at_1('a', true),
            "a result"
        ));
    }
    assert_eq!(
        active_ref_ids(&store, "refs"),
        BTreeSet::from([valid.into(), kept.into()]),
        "completed, not judged: still in use"
    );
    assert!(store.remote_job_valid(valid, 1).expect("valid"));
    assert_eq!(
        active_ref_ids(&store, "refs"),
        BTreeSet::from([kept.into()])
    );
    store
        .remote_job_fault(kept, 1, "unreadable_result", false, FaultNext::Keep)
        .expect("kept");
    assert_eq!(active_ref_ids(&store, "refs"), BTreeSet::<String>::new());
}

/// A node's result retry whose answer was lost is acknowledged even once
/// the result was judged (valid or kept moves the epoch past it): the same
/// result at its epoch is `true`, any other `false`. Gates, shadow gates
/// and agents alike.
#[test]
fn a_result_retry_after_its_judging_is_acknowledged() {
    let (store, _schema) = store("rj_result_retry_judged");
    let node = enroll_with(&store, "n252", 45, &agent_spec("n252"));
    let mut shadow = job("gate-retry-shadow-01", &[], &[("gate_sandbox", 1)]);
    shadow.kind = RemoteJobKind::GateShadow;
    let jobs = [
        (
            job("gate-retry-gate-0001", &[], &[("gate_sandbox", 1)]),
            false,
        ),
        (shadow, false),
        (agent_job("agent-retry-000001", None), true),
        (agent_job("agent-retry-000002", None), true),
    ];
    let mut granted = Vec::new();
    for (n, (spec, agent)) in jobs.iter().enumerate() {
        store.remote_job_enqueue(spec).expect("enqueue");
        let seq = i64::try_from(n).unwrap() + 1;
        let answer = idle_beat(&store, &node, seq);
        assert_eq!(grants(&answer), [(spec.job_id.clone(), 1)], "{answer}");
        assert!(gw_result_answer(
            &store,
            &node,
            &spec.job_id,
            1,
            &result_at_1('a', *agent),
            "a result"
        ));
        granted.push((spec.job_id.as_str(), *agent));
    }
    // The last agent judged valid, every other kept.
    for (n, (id, _)) in granted.iter().enumerate() {
        if n == granted.len() - 1 {
            assert!(store.remote_job_valid(id, 1).expect("valid"));
        } else {
            store
                .remote_job_fault(id, 1, "unreadable_result", false, FaultNext::Keep)
                .expect("kept");
        }
        assert_eq!(state(&store, id).lease_epoch, 2, "{id}");
    }
    for (id, agent) in granted {
        let retry = |digest: char| {
            gw_result_answer(&store, &node, id, 1, &result_at_1(digest, agent), "a retry")
        };
        assert!(retry('a'), "{id}: the same result");
        assert!(!retry('f'), "{id}: another result");
        assert_eq!(state(&store, id).lease_epoch, 2, "{id}: nothing written");
    }
}

/// The row sweep (`spawn_gc_sweep`, dry run and applied alike) never counts
/// or deletes an agent job completed and not yet judged, however old: the
/// integrator has its bundle still to collect. Judged, valid or kept, it
/// is counted and pruned as any terminal row.
#[test]
fn the_row_sweep_spares_an_unjudged_agent_result() {
    let (store, schema) = store("rj_agent_gc_rows");
    let (valid, kept) = ("agent-gcrow-000001", "agent-gcrow-000002");
    let node = agent_pair_granted_once(&store, "n252", 46, valid, kept);
    for id in [valid, kept] {
        assert!(gw_result_answer(
            &store,
            &node,
            id,
            1,
            &result_at_1('a', true),
            "a result"
        ));
    }
    admin(&schema)
        .batch_execute("update spawn_remote_jobs set finished_at_ms = 1")
        .expect("age the results past retention");
    let sweep = |apply: bool| {
        store
            .gc_sweep(&spawn_postgres::GcPolicy {
                apply,
                ..spawn_postgres::GcPolicy::default()
            })
            .expect("a sweep")
            .deleted_remote_jobs
    };
    assert_eq!(sweep(false), 0, "dry run: nothing to prune");
    assert_eq!(sweep(true), 0, "applied: nothing pruned");
    assert!(store.remote_job(valid).unwrap().is_some());
    assert!(store.remote_job(kept).unwrap().is_some());

    assert!(store.remote_job_valid(valid, 1).expect("valid"));
    store
        .remote_job_fault(kept, 1, "unreadable_result", false, FaultNext::Keep)
        .expect("kept");
    assert_eq!(sweep(false), 2, "dry run: both judged");
    assert_eq!(sweep(true), 2, "applied: both pruned");
    assert!(store.remote_job(valid).unwrap().is_none());
    assert!(store.remote_job(kept).unwrap().is_none());
}

/// The epoch a result names is the call's, or the result is refused (the
/// job stays leased); a result that names none (the IPC path may omit it)
/// is stored with the call's, so collection and GC find it.
#[test]
fn a_result_names_its_calls_epoch_or_is_stamped_with_it() {
    let (store, schema) = store("rj_result_epoch_stamp");
    let id = "agent-stamp-000001";
    let node = agent_granted_once(&store, "n252", 47, id);
    for named in [json!(2), json!("1"), json!(1.0), Value::Null] {
        let mut body = result_at_1('a', true);
        body["lease_epoch"] = named.clone();
        assert!(
            !gw_result_answer(&store, &node, id, 1, &body, "an answer"),
            "lease_epoch {named}"
        );
        assert_eq!(state(&store, id).state(), RemoteJobState::Leased, "{named}");
    }
    let mut unnamed = result_at_1('a', true);
    unnamed.as_object_mut().unwrap().remove("lease_epoch");
    assert!(gw_result_answer(&store, &node, id, 1, &unnamed, "a result"));
    let stamped: Option<String> = sql_scalar(&mut admin(&schema), "the row", SQL_Q058, &[&id]);
    assert_eq!(stamped.as_deref(), Some("1"));
    assert_eq!(agent_completed_pairs(&store), vec![(id.to_string(), 1)]);
    assert!(active_ref_ids(&store, "refs").contains(id));
    // Its retry, unnamed as it was: acknowledged.
    assert!(gw_result_answer(&store, &node, id, 1, &unnamed, "a retry"));
}

/// `len` hex bytes of a xorshift stream: text no compressor shrinks much
/// (an incompressible key is what passes PostgreSQL's B-tree limit).
fn noise(len: usize) -> String {
    use std::fmt::Write as _;
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut text = String::with_capacity(len);
    while text.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let _ = write!(text, "{state:016x}");
    }
    text.truncate(len);
    text
}

/// A usage entry's message id and model are bounded as a key is (1 to 256
/// bytes, no control character): an oversized one is refused at ingest, so
/// the cost fold, which keys `remote:<job>:<message id>` in a B-tree, never
/// meets one and folds the rest.
#[test]
fn an_oversized_usage_id_or_model_is_refused_and_never_wedges_the_cost_fold() {
    let (store, schema) = store("rj_usage_key_bounds");
    let id = "agent-usage-bound-01";
    let n252 = agent_granted_once(&store, "n252", 48, id);
    let push = |entry: Value| {
        let payload = json!({"events": [], "usage": [entry]});
        agent_events_ok(&store, &n252, id, &payload, "an answer")
    };
    for (field, bad) in [
        ("message_id", noise(3000)),
        ("model", noise(3000)),
        ("message_id", "m".repeat(257)),
        ("model", "opus\u{85}".to_string()),
    ] {
        let mut entry = usage_entry("use-bound-bad");
        entry["kind"]["detail"][field] = json!(bad);
        let answer = push(entry);
        assert_eq!(
            answer["error"],
            "bad_request",
            "{field}: {} bytes",
            bad.len()
        );
    }
    let mut widest = usage_entry("use-bound-ok");
    widest["kind"]["detail"]["message_id"] = json!("m".repeat(256));
    widest["kind"]["detail"]["model"] = json!("o".repeat(256));
    assert_eq!(push(widest)["usage_inserted"], 1);
    store.cost_record(&json!({})).expect("the cost fold runs");
    let (rows, widest_key): (i64, Option<i32>) = {
        let row = admin(&schema)
            .query_one(SQL_Q059, &[])
            .expect("the folded calls");
        (row.get(0), row.get(1))
    };
    assert_eq!(rows, 1);
    assert_eq!(widest_key, Some(i32::try_from(8 + id.len() + 256).unwrap()));
}

/// What a node's result comes to before the gateway stores a byte of it
/// (`spawn_node_gw_result_preflight`): `accept` while the node holds that
/// epoch's lease; `acked` for the very result it completed with, judged
/// since or not; `conflict` for another result at that epoch; `fenced` for
/// anything else, a W3 spill's requeue included, the epoch a judging moved
/// the row to, or another node, another epoch, no such job.
#[test]
fn a_results_preflight_tells_accept_acked_conflict_and_fenced_apart() {
    use spawn_postgres::ResultPreflight::{Accept, Acked, Conflict, Fenced};
    let (store, _schema) = store("rj_result_preflight");
    let n199 = enroll_with(&store, "n199", 50, &agent_spec("n199"));
    let (spilled, judged) = ("agent-preflight-01", "agent-preflight-02");
    let n252 = agent_pair_granted_once(&store, "n252", 49, spilled, judged);
    let (same, other) = ("a".repeat(64), "f".repeat(64));
    let preflight = |node: &str, id: &str, epoch: i64, sha: &str| {
        store
            .node_gw_result_preflight(node, id, epoch, sha)
            .expect("a preflight")
    };
    assert_eq!(preflight(&n252, spilled, 1, &same), Accept);
    assert_eq!(preflight(&n252, spilled, 2, &same), Fenced, "another epoch");
    assert_eq!(preflight(&n199, spilled, 1, &same), Fenced, "another node");
    assert_eq!(preflight(&n252, "agent-preflight-99", 1, &same), Fenced);
    for id in [spilled, judged] {
        assert!(gw_result_answer(
            &store,
            &n252,
            id,
            1,
            &result_at_1('a', true),
            "a result"
        ));
    }
    assert_eq!(preflight(&n252, spilled, 1, &same), Acked);
    assert_eq!(preflight(&n252, spilled, 1, &other), Conflict);
    assert_eq!(preflight(&n199, spilled, 1, &same), Fenced);

    // Judged valid: the same result still acked, at the epoch it was sent at.
    assert!(store.remote_job_valid(judged, 1).expect("valid"));
    assert_eq!(preflight(&n252, judged, 1, &same), Acked);
    assert_eq!(preflight(&n252, judged, 1, &other), Conflict);
    // The epoch the judging moved the row to was never a lease's: fenced,
    // whatever the result (the stored one names epoch 1).
    assert_eq!(state(&store, judged).lease_epoch, 2);
    assert_eq!(preflight(&n252, judged, 2, &same), Fenced, "judged's epoch");
    assert_eq!(
        preflight(&n252, judged, 2, &other),
        Fenced,
        "judged's epoch"
    );

    // A W3 spill requeues the job at the next epoch: the old one is fenced.
    let spill = store
        .remote_job_fault(
            spilled,
            1,
            "tmpfs_budget_exceeded",
            false,
            FaultNext::Queued,
        )
        .expect("a spill");
    assert!(
        matches!(
            spill,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }
        ),
        "{spill:?}"
    );
    let row = state(&store, spilled);
    assert_eq!((row.state(), row.lease_epoch), (RemoteJobState::Queued, 2));
    assert_eq!(preflight(&n252, spilled, 1, &same), Fenced, "requeued");
    assert_eq!(preflight(&n252, spilled, 2, &same), Fenced, "not leased");
}

/// An agent job's inputs name an agent's members only: a gate's (`repo`,
/// `candidate`, ...) beside them, or any other, is refused at admission,
/// as a grant's inputs are read by its kind and such members are no
/// agent's.
#[test]
fn an_agent_job_naming_a_gates_inputs_is_never_queued() {
    let (store, _schema) = store("rj_agent_input_keys");
    for (n, key) in [
        "repo",
        "base",
        "candidate",
        "controller",
        "scenarios_sha256",
        "scenario",
        "script",
        "anything",
    ]
    .iter()
    .enumerate()
    {
        let mut mixed = agent_job(&format!("agent-mixed-{n:04}"), None);
        mixed.spec["inputs"][*key] = json!("x");
        assert!(store.remote_job_enqueue(&mixed).is_err(), "{key}");
    }
    // Not vacuous: every member an agent's inputs may name, set.
    let mut full = agent_job("agent-mixed-ok01", None);
    full.spec["inputs"]["initial_prompt"] = json!("go");
    full.spec["inputs"]["model"] = json!("claude-opus-5-5");
    full.spec["inputs"]["herdr_session"] = json!("h1");
    full.spec["inputs"]["turn_timeout_s"] = json!(900);
    full.spec["inputs"]["working_dir"] = json!("");
    store
        .remote_job_enqueue(&full)
        .expect("an agent's members only");
}

/// An agent job's context (Phase 2A, Track 2B wire): a `context_digest`
/// (a lowercase `sha256:` digest) and one `context_pack` artifact of that
/// digest come together, as `Grant::validate` reads them; either alone, a
/// pack of another digest or two packs are refused at admission.
#[test]
fn an_agent_jobs_context_pack_and_digest_come_together_once() {
    let (store, _schema) = store("rj_agent_context_pack");
    let pack = format!("sha256:{}", "e".repeat(64));
    let other = format!("sha256:{}", "f".repeat(64));
    let url = |digest: &str| {
        json!({"role": "context_pack", "digest": digest, "size": 2048,
               "url": format!("/node/v1/artifacts/{digest}")})
    };
    let with = |n: usize, digest: Option<&str>, artifacts: Value| {
        let mut job = agent_job(&format!("agent-context-{n:04}"), None);
        if let Some(digest) = digest {
            job.spec["inputs"]["context_digest"] = json!(digest);
        }
        job.spec["artifact_urls"] = artifacts;
        job
    };
    let refused = [
        with(1, Some(pack.as_str()), json!([])),
        with(2, None, json!([url(&pack)])),
        with(3, Some(pack.as_str()), json!([url(&other)])),
        with(4, Some(pack.as_str()), json!([url(&pack), url(&pack)])),
        with(5, Some(pack.to_uppercase().as_str()), json!([url(&pack)])),
        with(6, Some("sha256:"), json!([])),
    ];
    for job in &refused {
        assert!(
            store.remote_job_enqueue(job).is_err(),
            "{}: {}",
            job.job_id,
            job.spec
        );
    }
    let mut not_text = with(7, None, json!([]));
    not_text.spec["inputs"]["context_digest"] = json!(7);
    assert!(store.remote_job_enqueue(&not_text).is_err());
    // Not vacuous: both, once, beside a baseline; and neither, as before.
    let baseline = format!("sha256:{}", "b".repeat(64));
    let both = with(
        8,
        Some(pack.as_str()),
        json!([{"role": "baseline_bundle", "digest": baseline, "size": 10,
                "url": format!("/node/v1/artifacts/{baseline}")}, url(&pack)]),
    );
    store
        .remote_job_enqueue(&both)
        .expect("a pack and its digest");
    store
        .remote_job_enqueue(&with(9, None, json!([])))
        .expect("no context at all");
}

/// A task under a contract delivered to a node as agent job `job`: refused
/// without its context pack named, and refused with the pack but without
/// its contract digest named (22023 each, nothing queued), then delivered
/// with both. The task and its worker.
fn deliver_contracted(store: &PostgresStore, job: &str) -> (i64, (i32, String, String)) {
    use common::coord::{contract, lease};
    use spawn_core::coord::LeaseMode::Exclusive;
    let source = "/tmp/spawn-coord-repo";
    let mission = add_mission(store, "contracted remote", &json!([source])).expect("a mission");
    let task = gate_task(store, mission, "seal it remotely").expect("a task");
    store
        .task_contract(&contract(
            task,
            mission,
            source,
            1,
            &[lease("src/r/", Exclusive)],
        ))
        .expect("contracted");
    let worker = worker_of(store, task);
    let mut agent = agent_job(job, None);
    agent.task_id = Some(task);
    agent.mission_id = Some(mission);
    let refused = store
        .task_delivered_remote(task, &worker_fence(&worker), &agent)
        .expect_err("no context pack");
    assert!(refused.to_string().contains("context pack"), "{refused}");
    assert!(store.remote_job(job).expect("the ledger").is_none());
    let pack = format!("sha256:{}", "e".repeat(64));
    agent.spec["inputs"]["context_digest"] = json!(pack);
    agent.spec["artifact_urls"] = json!([{"role": "context_pack", "digest": pack, "size": 2048,
                                          "url": format!("/node/v1/artifacts/{pack}")}]);
    // The pack alone is not enough: an unfenced delivery of a contracted
    // task is refused, so no caller may deliver one without naming the
    // contract its pack was built from.
    let unfenced = store
        .task_delivered_remote(task, &worker_fence(&worker), &agent)
        .expect_err("no contract digest named");
    assert!(unfenced.to_string().contains("22023"), "{unfenced}");
    assert!(
        unfenced.to_string().contains("contract digest"),
        "{unfenced}"
    );
    assert!(store.remote_job(job).expect("the ledger").is_none());
    let digest = store
        .task_contract_held(task)
        .expect("its contract")
        .expect("held")
        .digest
        .to_string();
    assert!(
        store
            .task_delivered_remote_as_built(
                task,
                &worker_fence(&worker),
                &agent,
                &RemoteDeliveryFence {
                    contract_digest: Some(digest.as_str()),
                    ..RemoteDeliveryFence::default()
                },
            )
            .expect("delivered with its context")
    );
    (task, worker)
}

/// Phase 2A: a remote delivery carries its resident's memory, folded from
/// the handoffs its agent had sealed when the job was built
/// (`spawn_agent_handoff_gen` over the very rows the fold read). A handoff
/// a local sibling seals in between leaves that memory stale, so the
/// delivery answers false and queues nothing, and the task stays as it
/// was; named as the log stands then, the same job goes.
#[test]
fn a_handoff_sealed_since_the_memory_was_read_leaves_the_delivery_unqueued() {
    use common::coord::{contract, sealed};
    let (store, _schema, mut client) = rj_fixture("rj_memory_fence");
    let source = "/tmp/spawn-coord-repo";
    let mission = add_mission(&store, "memory fence", &json!([source])).expect("a mission");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    let sibling = resident_task(&store, mission, "the turn before").expect("the sibling task");
    let next = resident_task(&store, mission, "fix it on a node").expect("the task to deliver");
    let worker = worker_of(&store, next);
    let agent = worker.1.clone();
    let mut handoff_gen = || -> i64 {
        sql_scalar(
            &mut client,
            "the agent's handoff generation",
            "select spawn_agent_handoff_gen($1)",
            &[&agent],
        )
    };
    let before = handoff_gen();
    assert_eq!(before, 0, "its agent has sealed none yet");
    // The sibling's own turn is sealed here, as a local delivery of it
    // reports: the agent's memory moves with it.
    let held = contract(sibling, mission, source, 1, &[]);
    store.task_contract(&held).expect("contracted");
    store.task_delivered(sibling, 1).expect("delivered");
    assert!(
        store
            .task_reported_handoff(&sealed(sibling, &held))
            .expect("the sibling's handoff is sealed")
    );
    let after = handoff_gen();
    assert!(after > before, "the log moved: {after} > {before}");
    let job = "agent-memory-00000001";
    let mut spec = agent_job(job, None);
    spec.task_id = Some(next);
    spec.mission_id = Some(mission);
    let fence = worker_fence(&worker);
    let deliver = |seq: i64| {
        store
            .task_delivered_remote_as_built(
                next,
                &fence,
                &spec,
                &RemoteDeliveryFence {
                    handoff_seq: Some(seq),
                    ..RemoteDeliveryFence::default()
                },
            )
            .expect("answered")
    };
    assert!(!deliver(before), "the memory the job packed is stale");
    assert!(
        store.remote_job(job).expect("the ledger").is_none(),
        "nothing queued"
    );
    let mut state_of = || -> String {
        sql_scalar(
            &mut client,
            "the task's state",
            "select state from mission_tasks where id = $1",
            &[&next],
        )
    };
    assert_eq!(state_of(), "assigned", "nothing moved");
    assert!(deliver(after), "the memory as the log stands now");
    assert!(store.remote_job(job).expect("the ledger").is_some());
    assert_eq!(state_of(), "delivered");
}

/// Phase 2A: a remote delivery goes only under the contract its context
/// pack was built from, checked under the mission's lock: a contract
/// attached since the delivery read none (`""`), or revised since it read
/// one, leaves the job unqueued and the task as it was (false); the
/// latest one read, it goes.
#[test]
fn a_contract_attached_or_revised_meanwhile_leaves_a_remote_delivery_unqueued() {
    use common::coord::{contract, lease};
    use spawn_core::coord::LeaseMode::Exclusive;
    let (store, _schema) = store("rj_contract_fence");
    let source = "/tmp/spawn-coord-repo";
    let mission = add_mission(&store, "contract fence", &json!([source])).expect("a mission");
    let task = gate_task(&store, mission, "fence it").expect("a task");
    let worker = worker_of(&store, task);
    let pack = format!("sha256:{}", "e".repeat(64));
    let deliver = |job: &str, packed: &str| {
        let mut agent = agent_job(job, None);
        agent.task_id = Some(task);
        agent.mission_id = Some(mission);
        agent.spec["inputs"]["context_digest"] = json!(pack);
        agent.spec["artifact_urls"] = json!([{"role": "context_pack", "digest": pack,
                                              "size": 2048,
                                              "url": format!("/node/v1/artifacts/{pack}")}]);
        let delivered = store
            .task_delivered_remote_as_built(
                task,
                &worker_fence(&worker),
                &agent,
                &RemoteDeliveryFence {
                    contract_digest: Some(packed),
                    ..RemoteDeliveryFence::default()
                },
            )
            .expect("answered");
        let queued = store.remote_job(job).expect("the ledger").is_some();
        assert_eq!(delivered, queued, "{job}: queued exactly when delivered");
        delivered
    };
    let latest = || {
        store
            .task_contract_held(task)
            .expect("its contract")
            .expect("held")
            .digest
            .to_string()
    };
    store
        .task_contract(&contract(
            task,
            mission,
            source,
            1,
            &[lease("src/r/", Exclusive)],
        ))
        .expect("contracted");
    assert!(!deliver("agent-fence-0001", ""), "attached meanwhile");
    let first = latest();
    store
        .task_contract(&contract(
            task,
            mission,
            source,
            2,
            &[lease("src/s/", Exclusive)],
        ))
        .expect("revised");
    assert!(!deliver("agent-fence-0002", &first), "revised meanwhile");
    let facts = store
        .task_remote_facts(task)
        .expect("the facts")
        .expect("the task");
    assert_eq!(facts["state"], json!("assigned"), "nothing moved");
    assert!(
        deliver("agent-fence-0003", &latest()),
        "the latest one read"
    );
}

/// Phase 2A: a job carrying a task's context pack is placed only on a
/// node that unpacks one (`versions["context-pack"]`). A node older than
/// Phase 2A at agent runtime 2 is admitted, placed and granted every job
/// that carries none, and refused every job that carries a pack: by
/// `spawn_node_admits`, by `spawn_node_place`, and so by its beat.
#[test]
fn a_node_that_unpacks_no_context_pack_is_granted_no_pack_bearing_job() {
    let (store, _schema, mut client) = rj_fixture("rj_context_pack_place");
    let older = agent_spec_without_pack("n199");
    let packing = agent_spec("n252");
    let (plain, packed) = ("agent-plain-00000001", "agent-packed-0000001");
    let pack = format!("sha256:{}", "e".repeat(64));
    store
        .remote_job_enqueue(&agent_job(plain, None))
        .expect("a job with no pack");
    let mut bearing = agent_job(packed, None);
    bearing.spec["inputs"]["context_digest"] = json!(pack);
    bearing.spec["artifact_urls"] = json!([{"role": "context_pack", "digest": pack, "size": 2048,
                                            "url": format!("/node/v1/artifacts/{pack}")}]);
    store
        .remote_job_enqueue(&bearing)
        .expect("a job carrying a pack");
    let avail = json!({"agent_claude": 8, "gate_sandbox": 12,
                       "tmpfs_mb": 1_048_576, "scratch_mb": 0});
    // What the ledger says of one (node, job): admitted at all, and placed
    // with a cost.
    let mut takes = |spec: &Value, job: &str| -> (bool, bool) {
        let name = spec["name"].as_str().expect("its name").to_string();
        let row = client
            .query_one(SQL_Q060, &[&name, spec, &avail, &job])
            .expect("spawn_node_admits");
        (row.get(0), row.get(1))
    };
    assert_eq!(takes(&older, plain), (true, true), "no pack asked of it");
    assert_eq!(
        takes(&older, packed),
        (false, false),
        "a pack it unpacks not"
    );
    assert_eq!(
        takes(&packing, plain),
        (true, true),
        "a packing node, plain"
    );
    assert_eq!(takes(&packing, packed), (true, true), "and with its pack");
    // Its beat says the same: the older node leases the plain job only,
    // and the node that unpacks a pack takes the one left.
    let older_id = enroll_with(&store, "n199", 61, &older);
    let packing_id = enroll_with(&store, "n252", 62, &packing);
    assert_eq!(
        grants(&idle_beat(&store, &older_id, 1)),
        vec![(plain.to_string(), 1)],
        "the older node leases what carries no pack"
    );
    assert_eq!(
        grants(&idle_beat(&store, &packing_id, 1)),
        vec![(packed.to_string(), 1)],
        "and the pack-bearing job waits for a node that unpacks it"
    );
}

/// Model admission: a node advertising `spec.engine_models.<engine>` (an
/// array of model names) takes only the agent jobs whose `inputs.model` that
/// array holds, so an incompatible gateway's model is never scheduled there;
/// a job naming no model, a node with no array for the job's engine, and an
/// empty array are admitted as before (backward compatible).
#[test]
fn a_node_admits_only_the_models_its_engine_advertises() {
    let (store, _schema, mut client) = rj_fixture("rj_engine_models_admits");
    let mut advertising = agent_spec("n300");
    advertising["engine_models"] = json!({"claude": ["claude-opus-5-5", "claude-sonnet-5-5"]});
    let mut other_engine = agent_spec("n301");
    other_engine["engine_models"] = json!({"agy": ["gemini-pro-orchestrator-neon"]});
    let mut empty = agent_spec("n302");
    empty["engine_models"] = json!({"claude": []});
    let older = agent_spec("n303");
    let (listed, unlisted, unnamed) = (
        "agent-model-listed-001",
        "agent-model-unlisted-01",
        "agent-model-unnamed-001",
    );
    let mut jobs = [
        agent_job(listed, None),
        agent_job(unlisted, None),
        agent_job(unnamed, None),
    ];
    jobs[0].spec["inputs"]["model"] = json!("claude-opus-5-5");
    jobs[1].spec["inputs"]["model"] = json!("claude-haiku-5-5");
    jobs[2].spec["inputs"]
        .as_object_mut()
        .expect("its inputs")
        .remove("model");
    for job in &jobs {
        store.remote_job_enqueue(job).expect("a job");
    }
    let mut admits = |spec: &Value, job: &str| -> bool {
        let name = spec["name"].as_str().expect("its name").to_string();
        client
            .query_one(SQL_Q061, &[&name, spec, &job])
            .expect("spawn_node_admits")
            .get(0)
    };
    assert!(admits(&advertising, listed), "the model it advertises");
    assert!(
        !admits(&advertising, unlisted),
        "a model it does not run is never scheduled there"
    );
    assert!(admits(&advertising, unnamed), "a job naming no model");
    assert!(admits(&older, unlisted), "a node advertising no models");
    assert!(
        admits(&other_engine, unlisted),
        "no array for the job's engine"
    );
    assert!(admits(&empty, unlisted), "an empty array admits any model");
}

/// Phase 2A: a contracted task goes to a node only with its context pack
/// named (22023 otherwise), and the publication of its return reports it
/// by the handoff sealed from the returned commit only: prose for it is
/// refused (22023) and moves nothing, the checkpoint and the release
/// recorded all the same; the sealed packet is taken, its summary the
/// report.
#[test]
fn a_contracted_remote_return_is_reported_by_its_sealed_handoff_only() {
    use spawn_core::coord::Canonical as _;
    let (store, schema) = store("rj_contracted_handoff");
    let job = "agent-contracted-0001";
    let (task, worker) = deliver_contracted(&store, job);
    completed_at(&schema, job, 1);
    let contracted = store
        .task_contract_held(task)
        .expect("its contract")
        .expect("held");
    let packet = common::coord::sealed(task, &contracted.contract);
    let head = packet.commit.as_str().to_string();
    let ours = writer("collector-sealed");
    let publish = |handoff: Option<&spawn_core::coord::HandoffPacket>| {
        assert_eq!(
            store
                .remote_return_reserve(task, job, 1, &head, &ours)
                .expect("reserved"),
            Reservation::Reserved(ReturnState::Publishing)
        );
        store
            .remote_return_commit(NodeReturn {
                task,
                agent: &worker.1,
                session: &worker.2,
                job_id: job,
                lease_epoch: 1,
                artifact: spawn_core::event::ArtifactRef {
                    project: "missions".to_string(),
                    branch: spawn_core::id::BranchName::new(worker.1.as_str()).expect("a branch"),
                    commit: spawn_core::id::CommitId::new(head.as_str()).expect("a commit"),
                },
                report: "prose the contract does not take",
                handoff,
                writer: &ours,
            })
            .expect("committed")
    };
    let state = || {
        store
            .task_remote_facts(task)
            .expect("the facts")
            .expect("the task")["state"]
            .clone()
    };
    match publish(None) {
        Publication::Recorded(Err(error)) => {
            assert!(error.to_string().contains("22023"), "{error}");
        }
        other => panic!("prose is refused: {other:?}"),
    }
    assert_eq!(state(), json!("delivered"), "nothing moved");
    let taken = publish(Some(&packet));
    assert!(
        matches!(taken, Publication::Recorded(Ok(true))),
        "{taken:?}"
    );
    let facts = store
        .task_remote_facts(task)
        .expect("the facts")
        .expect("the task");
    assert_eq!(facts["state"], json!("reported"));
    let recorded: Value = admin(&schema)
        .query_one(SQL_Q062, &[])
        .expect("the report")
        .get(0);
    assert_eq!(recorded["report"], json!(packet.summary.as_str()));
    assert_eq!(recorded["commit"], json!(head));
    assert_eq!(
        recorded["handoff_digest"],
        json!(packet.digest().expect("a digest").to_string())
    );
}

// ── CAS auth + checkpoint gateway cluster (PR#399 D6) ─────────────────────
// Every scenario starts from the same harness: one enrolled gate node with
// its spec ensured, one mttr gate job enqueued and granted at epoch 1 via
// the canonical `beat(&[], &[], 1, 1000)` beat. The verbose gateway calls go
// through [`ckpt`] / [`cas_auth`]; refusal paths that surface an `Err`
// (23505 / 55000) keep the direct call and `expect_err`.

/// Standard CAS/checkpoint harness. Returns `(store, schema, node_id, epoch)`
/// with the single job granted to `node` at lease epoch 1.
fn cas_harness(
    case: &str,
    node: &str,
    seed: u8,
    job: &RemoteJobSpec,
    grant_label: &str,
) -> (PostgresStore, common::Schema, String, i64) {
    let (owner, schema) = store(case);
    let node_id = enroll(&owner, node, seed, &json!({}));
    beat_and_ensure_spec(&owner, &node_id, 1);
    owner.remote_job_enqueue(job).expect("enqueue");
    let granted = beat_once(&owner, &node_id, &boot(1), 2, &beat(&[], &[], 1, 1000));
    let epoch = grants(&granted).first().map(|g| g.1).expect(grant_label);
    (owner, schema, node_id, epoch)
}

/// [`cas_harness`] with its canonical `"cas harness grant"` label.
fn cas_harness_std(
    case: &str,
    node: &str,
    seed: u8,
    job: &RemoteJobSpec,
) -> (PostgresStore, common::Schema, String, i64) {
    cas_harness(case, node, seed, job, "cas harness grant")
}

#[test]
fn gateway_cas_auth_and_checkpoint_enforce_lease_monotonicity_and_idempotency() {
    let job_id = "job-ckpt-0001";
    let (owner, schema, node_a, epoch) =
        cas_harness_std("rj_gw_cas_ckpt", "n_cas_a", 26, &mttr_job(job_id));
    let node_b = enroll(&owner, "n_cas_b", 27, &json!({}));
    beat_and_ensure_spec(&owner, &node_b, 1);

    let auth_ok = cas_auth(&owner, &node_a, job_id, epoch, true, "auth node a");
    assert!(auth_ok.committed);

    let wrong_node = cas_auth(&owner, &node_b, job_id, epoch, true, "auth node b");
    assert!(!wrong_node.committed);
    assert_eq!(wrong_node.answer["error"], "lease_fenced");

    let snap1 = format!("sha256:{}", "11".repeat(32));
    let tree1 = format!("sha256:{}", "22".repeat(32));
    let payload1 = json!({
        "turn_seq": 1,
        "snapshot_digest": snap1,
        "tree_digest": tree1,
        "git_oid": "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        "source_event_id": "evt-001",
        "idempotency_key": "idem-001",
        "reason": "periodic",
        "delta_bytes": 512,
    });
    let c1 = ck(&owner, &node_a, job_id, epoch).send(&payload1, "ckpt 1");
    assert!(c1.committed);
    assert_eq!(c1.answer["dedup"], false);
    let recorded_ms = c1.answer["recorded_at_ms"]
        .as_i64()
        .expect("recorded_at_ms");

    // Identical retry deduplicates cleanly.
    let c1_retry = ck(&owner, &node_a, job_id, epoch).send(&payload1, "ckpt 1 retry");
    assert!(c1_retry.committed);
    assert_eq!(c1_retry.answer["dedup"], true);
    assert_eq!(c1_retry.answer["recorded_at_ms"], recorded_ms);

    // Same idempotency_key with different snapshot is an idempotency conflict
    // (PR#399 R2 P1 #6: the SQL compares every persisted metadata field
    // NULL-safe). The answer carries the node pubkey so the gateway's
    // verify-then-commit callback signs the refusal.
    let mut conflicting = payload1.clone();
    conflicting["snapshot_digest"] = json!(format!("sha256:{}", "33".repeat(32)));
    let c1_conflict = ck(&owner, &node_a, job_id, epoch).send(&conflicting, "ckpt conflict");
    assert!(!c1_conflict.committed);
    assert_eq!(c1_conflict.answer["error"], "idempotency_conflict");
    assert!(
        c1_conflict.answer["pubkey"]
            .as_str()
            .is_some_and(|pubkey| !pubkey.is_empty()),
        "idempotency conflict answer must carry the caller pubkey: {}",
        c1_conflict.answer
    );

    // Non-monotonic turn_seq <= 1 is rejected (`bad_request`).
    let stale_turn = json!({
        "turn_seq": 1,
        "snapshot_digest": format!("sha256:{}", "44".repeat(32)),
        "tree_digest": tree1,
        "git_oid": "a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4",
        "source_event_id": "evt-002",
        "idempotency_key": "idem-002",
    });
    let non_mono = ck(&owner, &node_a, job_id, epoch).send(&stale_turn, "non-monotonic");
    assert!(!non_mono.committed);
    assert_eq!(non_mono.answer["error"], "bad_request");

    // Force lease expiration & sweep -> epoch moves, old epoch gets `lease_fenced`.
    assert_fenced_cas_and_checkpoint(&owner, &schema, &node_a, job_id, epoch);
}

/// PR#399 R2 P1 #6: one idempotency key names one exact checkpoint
/// submission. Drift in ANY persisted metadata field — a changed value or a
/// field present in one submission and absent (SQL NULL) in the other — must
/// answer `idempotency_conflict` with the caller pubkey, insert no extra row,
/// while the byte-identical retry dedups with the same recorded_at_ms.
#[test]
#[allow(clippy::too_many_lines)]
fn gateway_checkpoint_idempotency_conflict_covers_every_metadata_field() {
    let job_id = "job-idem-fields-01";
    let (owner, schema, node_a, epoch) = cas_harness_std(
        "rj_ckpt_idem_fields",
        "n_idem_fields",
        31,
        &mttr_job(job_id),
    );

    let digest = |byte: u8| format!("sha256:{}", format!("{byte:02x}").repeat(32));
    let snap0 = digest(0x11);
    let tree0 = digest(0x22);
    let parent0 = digest(0x61);
    let bundle0 = digest(0x62);
    let tail0 = digest(0x63);
    let idem_all = "idem-fields-all";
    let baseline = json!({
        "turn_seq": 1,
        "snapshot_digest": snap0,
        "tree_digest": tree0,
        "parent_snapshot_digest": parent0,
        "context_bundle_digest": bundle0,
        "transcript_tail_digest": tail0,
        "git_oid": "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1",
        "native_session_id": "sess-idem-fields-1",
        "source_event_id": "evt-idem-fields-1",
        "idempotency_key": idem_all,
        "reason": "periodic",
        "summary": "baseline summary",
        "delta_bytes": 4096,
    });
    let first = ck(&owner, &node_a, job_id, epoch).send(&baseline, "baseline checkpoint");
    assert!(first.committed);
    assert_eq!(first.answer["dedup"], false);
    let recorded_ms = first.answer["recorded_at_ms"]
        .as_i64()
        .expect("recorded_at_ms");

    // Each mutable payload field changed to a distinct valid value, same key.
    let mutations: [(&str, Value); 11] = [
        ("turn_seq", json!(2)),
        ("snapshot_digest", json!(digest(0x33))),
        ("tree_digest", json!(digest(0x44))),
        ("parent_snapshot_digest", json!(digest(0x55))),
        ("context_bundle_digest", json!(digest(0x66))),
        ("transcript_tail_digest", json!(digest(0x77))),
        ("native_session_id", json!("sess-idem-fields-2")),
        ("source_event_id", json!("evt-idem-fields-2")),
        ("reason", json!("manual")),
        ("summary", json!("mutated summary")),
        ("delta_bytes", json!(9999)),
    ];
    for (field, value) in mutations {
        let mut mutated = baseline.clone();
        mutated[field] = value;
        let res = ck(&owner, &node_a, job_id, epoch).send(&mutated, "conflict checkpoint call");
        assert!(!res.committed, "{field} drift must not commit");
        assert_eq!(
            res.answer["error"], "idempotency_conflict",
            "drift in {field} must be an idempotency conflict"
        );
        assert!(
            res.answer["pubkey"]
                .as_str()
                .is_some_and(|pubkey| !pubkey.is_empty()),
            "conflict on {field} must carry the caller pubkey"
        );
    }

    // A field the baseline carried but the retry omits arrives as SQL NULL and
    // is drift too (omitted reason falls back to its default 'turn_end').
    for field in [
        "parent_snapshot_digest",
        "context_bundle_digest",
        "transcript_tail_digest",
        "native_session_id",
        "summary",
        "delta_bytes",
        "reason",
    ] {
        let mut stripped = baseline.clone();
        stripped.as_object_mut().expect("json object").remove(field);
        let res = ck(&owner, &node_a, job_id, epoch).send(&stripped, "stripped conflict call");
        assert_eq!(
            res.answer["error"], "idempotency_conflict",
            "omitting {field} must be an idempotency conflict"
        );
    }

    // Reverse direction: a sparse first submission (optionals NULL, reason
    // defaulted) then a same-key submission that adds values conflicts.
    let idem_sparse = "idem-fields-sparse";
    let sparse = json!({
        "turn_seq": 2,
        "snapshot_digest": digest(0x88),
        "tree_digest": digest(0x99),
        "git_oid": "b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8",
        "source_event_id": "evt-idem-fields-sparse",
        "idempotency_key": idem_sparse,
    });
    let sparse_first = ck(&owner, &node_a, job_id, epoch).send(&sparse, "sparse baseline");
    assert!(sparse_first.committed);
    assert_eq!(sparse_first.answer["dedup"], false);
    for (field, value) in [
        ("parent_snapshot_digest", json!(digest(0x1a))),
        ("reason", json!("final")),
        ("delta_bytes", json!(7)),
        ("summary", json!("added later")),
    ] {
        let mut added = sparse.clone();
        added[field] = value;
        let res = ck(&owner, &node_a, job_id, epoch).send(&added, "sparse add conflict call");
        assert_eq!(
            res.answer["error"], "idempotency_conflict",
            "adding {field} to a sparse key must conflict"
        );
    }
    // The sparse key's identical retry dedups.
    let sparse_retry = ck(&owner, &node_a, job_id, epoch).send(&sparse, "sparse retry");
    assert!(sparse_retry.committed);
    assert_eq!(sparse_retry.answer["dedup"], true);

    // The full baseline's byte-identical retry dedups with the same timestamp.
    let retry = ck(&owner, &node_a, job_id, epoch).send(&baseline, "identical retry");
    assert!(retry.committed);
    assert_eq!(retry.answer["dedup"], true);
    assert_eq!(retry.answer["recorded_at_ms"].as_i64(), Some(recorded_ms));

    // Exactly two durable rows (one per idempotency key); every conflict was
    // rejected before insert and the baseline row keeps its original values.
    let mut client = admin(&schema);
    assert_eq!(count_sql(&mut client, "count", SQL_Q063, &[&job_id]), 2);
    let row = client
        .query_one(SQL_Q064, &[&job_id, &idem_all])
        .expect("baseline row");
    let snap: String = row.get(0);
    let reason: String = row.get(1);
    let summary: Option<String> = row.get(2);
    let delta: Option<i64> = row.get(3);
    let parent: Option<String> = row.get(4);
    assert_eq!(snap, snap0);
    assert_eq!(reason, "periodic");
    assert_eq!(summary.as_deref(), Some("baseline summary"));
    assert_eq!(delta, Some(4096));
    assert_eq!(parent.as_deref(), Some(parent0.as_str()));
}

/// PR#399 R2 P1 #6: the idempotency comparison is epoch-scoped too. A key
/// first recorded by node A at lease epoch 1 (enqueue starts the row at 0;
/// A's grant advances it to 1); the completed job is owner-faulted back to
/// the queue (the fault advances 1 -> 2 and excludes A), node B wins the
/// next grant (the grant advances 2 -> 3), and B reuses the exact key and
/// payload at its epoch-3 lease. The lease fence passes for B (the job's
/// current owner is B at epoch 3), but the NULL-safe `lease_epoch` compare
/// finds the stored 1 <> 3 and returns `idempotency_conflict`.
#[test]
fn gateway_checkpoint_same_key_across_lease_epoch_is_idempotency_conflict() {
    let job_id = "job-idem-epoch-01";
    let (owner, schema, node_a, epoch1) = cas_harness(
        "rj_ckpt_epoch_drift",
        "n_idem_epoch_a",
        32,
        &job(job_id, &[], &[("gate_sandbox", 1)]),
        "epoch-1 grant",
    );
    assert_eq!(epoch1, 1);
    let node_b = enroll(&owner, "n_idem_epoch_b", 33, &json!({}));
    beat_and_ensure_spec(&owner, &node_b, 1);

    let payload = json!({
        "turn_seq": 1,
        "snapshot_digest": format!("sha256:{}", "11".repeat(32)),
        "tree_digest": format!("sha256:{}", "22".repeat(32)),
        "git_oid": "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1",
        "source_event_id": "evt-epoch-drift-1",
        "idempotency_key": "idem-epoch-drift",
        "reason": "periodic",
    });
    let c1 = ck(&owner, &node_a, job_id, epoch1).send(&payload, "epoch-1 checkpoint");
    assert!(c1.committed);
    assert_eq!(c1.answer["dedup"], false);

    // Complete the run, then owner-judge a generic fault back to the queue:
    // the row moves to epoch 2 and the old node is excluded from re-grant.
    complete(&owner, &node_a, job_id, epoch1);
    let fault = owner
        .remote_job_fault(
            job_id,
            epoch1,
            "node_reported_failure",
            false,
            FaultNext::Queued,
        )
        .expect("fault requeue");
    assert!(
        matches!(
            fault,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }
        ),
        "{fault:?}"
    );
    let row = state(&owner, job_id);
    assert_eq!((row.state(), row.lease_epoch), (RemoteJobState::Queued, 2));

    // Node B's next beat wins the re-grant; the grant itself advances the
    // row's epoch once more (2 -> 3), and the grant answer carries that epoch.
    let granted2 = beat_once(&owner, &node_b, &boot(1), 2, &beat(&[], &[], 1, 1000));
    let epoch2 = grants(&granted2)
        .into_iter()
        .find(|(id, _)| id == job_id)
        .map(|(_, epoch)| epoch)
        .expect("re-grant to node B");
    assert_eq!(epoch2, 3);

    // Same key + identical payload at B's epoch: the stored checkpoint names
    // epoch 1, so the lease_epoch compare mismatches -> idempotency_conflict.
    let c2 = ck(&owner, &node_b, job_id, epoch2).send(&payload, "epoch-drift same-key checkpoint");
    assert!(!c2.committed);
    assert_eq!(c2.answer["error"], "idempotency_conflict");
    assert!(
        c2.answer["pubkey"]
            .as_str()
            .is_some_and(|pubkey| !pubkey.is_empty())
    );

    assert_eq!(
        count_sql(&mut admin(&schema), "count", SQL_Q063, &[&job_id]),
        1,
        "the epoch-drift conflict must not insert a row"
    );
}

fn assert_fenced_cas_and_checkpoint(
    owner: &PostgresStore,
    schema: &common::Schema,
    node_a: &str,
    job_id: &str,
    epoch: i64,
) {
    let mut client = admin(schema);
    expire_job_lease_grace(&mut client, job_id).expect("expire lease");
    let _ = owner
        .node_sweep()
        .expect("sweep #1 (leased -> result_pending)");
    expire_job_grace(&mut client, job_id).expect("expire grace");
    assert_eq!(owner.node_sweep().expect("sweep #2").fenced, 1);

    let fenced_turn = json!({
        "turn_seq": 2,
        "snapshot_digest": format!("sha256:{}", "55".repeat(32)),
        "tree_digest": format!("sha256:{}", "22".repeat(32)),
        "git_oid": "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5",
        "source_event_id": "evt-003",
        "idempotency_key": "idem-003",
    });
    let fenced_res = ck(owner, node_a, job_id, epoch).send(&fenced_turn, "fenced ckpt");
    assert!(!fenced_res.committed);
    assert_eq!(fenced_res.answer["error"], "lease_fenced");

    let fenced_auth = cas_auth(owner, node_a, job_id, epoch, false, "fenced auth");
    assert!(!fenced_auth.committed);
    assert_eq!(fenced_auth.answer["error"], "lease_fenced");
}

/// PR#399 R6 P1-3: the checkpoint function canonicalizes the wire snapshot
/// through the same three-step rule as `spawn_snapshot_record`, persists the
/// exact `snapshot_parents` array on the canonical snapshot row and names
/// the canonical id in the ref row, ref log and the answer's
/// `ref_snapshot` (while the checkpoint row keeps the wire digest). Malformed
/// parent arrays are `bad_request`; a shared git_oid with different content
/// raises 23505, which rolls the whole checkpoint transaction back.
#[test]
#[allow(clippy::too_many_lines)]
fn gateway_checkpoint_r6_canonical_ref_snapshot_parents_and_23505() {
    let job_id = "job-r6-canon-01";
    let (owner, schema, node_a, epoch) =
        cas_harness_std("rj_r6_canonical", "n_r6_canon", 41, &mttr_job(job_id));

    let canonical_id = format!("sha256:{}", "aa".repeat(32));
    let wire_snapshot = format!("sha256:{}", "cc".repeat(32));
    let shared_tree = format!("sha256:{}", "bb".repeat(32));
    let shared_oid = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";
    owner
        .record_snapshot(
            &canonical_id,
            shared_oid,
            &shared_tree,
            &[],
            "_remote_checkpoints",
            1_700_000_000_000,
        )
        .expect("pre-seed canonical snapshot");

    // Turn 1: the wire digest is a different SHA-256 framing of the same
    // Git commit already recorded under `canonical_id` (same git_oid/tree/
    // empty parents). Canonicalization must fold the ref ledger onto the
    // pre-existing row.
    let payload1 = json!({
        "turn_seq": 1,
        "snapshot_digest": wire_snapshot,
        "tree_digest": shared_tree,
        "git_oid": shared_oid,
        "snapshot_parents": [],
        "source_event_id": "evt-r6-canon-1",
        "idempotency_key": "idem-r6-canon-1",
        "reason": "periodic",
    });
    let c1 = ck(&owner, &node_a, job_id, epoch).send(&payload1, "canonicalizing checkpoint");
    assert!(c1.committed);
    assert_eq!(c1.answer["dedup"], false);
    assert_eq!(c1.answer["ref_snapshot"], canonical_id);
    assert_eq!(c1.answer["git_oid"], shared_oid);
    assert_eq!(c1.answer["ref_project"], "_remote_checkpoints");
    assert_eq!(c1.answer["ref_name"], format!("remote-ckpt/{job_id}"));

    let mut client = admin(&schema);
    let wire_row: String = client
        .query_one(SQL_Q065, &[&job_id, &"idem-r6-canon-1"])
        .expect("checkpoint row")
        .get(0);
    assert_eq!(wire_row, wire_snapshot);

    let ref_name = format!("remote-ckpt/{job_id}");
    let ref_snap: String = client
        .query_one(SQL_Q066, &[&"_remote_checkpoints", &ref_name])
        .expect("ref row")
        .get(0);
    assert_eq!(ref_snap, canonical_id);

    let log_new: String = client
        .query_one(SQL_Q067, &[&"_remote_checkpoints", &ref_name])
        .expect("ref log row")
        .get(0);
    assert_eq!(log_new, canonical_id);

    // The wire digest was never inserted as a spawn_snapshots row; the
    // canonical row keeps its empty parent list.
    assert!(
        owner
            .get_snapshot(&wire_snapshot)
            .expect("get wire snapshot")
            .is_none()
    );
    let canon = owner
        .get_snapshot(&canonical_id)
        .expect("get canonical snapshot")
        .expect("canonical row");
    assert!(canon.parents.is_empty());

    // Turn 2: a brand-new snapshot carrying one exact parent digest is
    // recorded under its own wire id and the parent list survives.
    let parent_digest = format!("sha256:{}", "dd".repeat(32));
    let snap2 = format!("sha256:{}", "ee".repeat(32));
    let tree2 = format!("sha256:{}", "ff".repeat(32));
    let oid2 = "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1";
    let payload2 = json!({
        "turn_seq": 2,
        "snapshot_digest": snap2,
        "tree_digest": tree2,
        "git_oid": oid2,
        "snapshot_parents": [parent_digest],
        "source_event_id": "evt-r6-canon-2",
        "idempotency_key": "idem-r6-canon-2",
        "reason": "turn_end",
    });
    let c2 = ck(&owner, &node_a, job_id, epoch).send(&payload2, "parent-list checkpoint");
    assert!(c2.committed);
    assert_eq!(c2.answer["ref_snapshot"], snap2);
    let row2 = owner
        .get_snapshot(&snap2)
        .expect("get snap2")
        .expect("snap2 row");
    assert_eq!(row2.parents, vec![parent_digest.clone()]);

    // Malformed snapshot_parents shapes are client bad_requests and never
    // reach the ledger (unique idem keys and advancing turn seqs).
    let bad_parents: [Value; 4] = [
        json!("not-an-array"),
        json!([123]),
        json!(["sha256:not-hex"]),
        json!(["nope"]),
    ];
    for (i, bad) in bad_parents.iter().enumerate() {
        let mut p = payload2.clone();
        p["turn_seq"] = json!(3 + i64::try_from(i).expect("enumerate index fits i64"));
        p["idempotency_key"] = json!(format!("idem-r6-canon-bad-{i}"));
        p["source_event_id"] = json!(format!("evt-r6-canon-bad-{i}"));
        p["snapshot_parents"] = bad.clone();
        let res = ck(&owner, &node_a, job_id, epoch).send(&p, "malformed parents call");
        assert!(!res.committed, "bad parents {bad} must not commit");
        assert_eq!(
            res.answer["error"], "bad_request",
            "bad parents {bad} must be bad_request"
        );
    }

    // Same git_oid as the pre-seeded canonical row but a different tree:
    // canonicalization raises 23505; the call's transaction rolls back,
    // including the checkpoint row inserted just before canonicalization.
    let conflict = json!({
        "turn_seq": 7,
        "snapshot_digest": format!("sha256:{}", "12".repeat(32)),
        "tree_digest": format!("sha256:{}", "34".repeat(32)),
        "git_oid": shared_oid,
        "snapshot_parents": [],
        "source_event_id": "evt-r6-canon-conflict",
        "idempotency_key": "idem-r6-canon-conflict",
        "reason": "manual",
    });
    let err = owner
        .node_gw_checkpoint(&node_a, &boot(1), job_id, epoch, &conflict, |v| {
            v["ok"] == true
        })
        .expect_err("content collision must raise 23505");
    assert!(
        err.to_string().contains("different content"),
        "unexpected error: {err}"
    );

    assert_eq!(
        count_sql(&mut client, "count", SQL_Q063, &[&job_id]),
        2,
        "the 23505 transaction must roll its checkpoint row back"
    );
}

/// PR#399 R6b polish: an explicit JSON `"snapshot_parents": null` is the
/// jsonb null value rather than SQL NULL. The checkpoint function must treat
/// it exactly like an absent `snapshot_parents` key — fall back to the
/// single `parent_snapshot_digest` column (`[parent]`), or to `{}` when no
/// scalar parent is present — matching the `delta_bytes` null guard and the
/// function's documented fallback. The call must commit as `ok` (not
/// `bad_request`) and the canonical `spawn_snapshots.parents` text[] must
/// carry the fallback.
#[test]
fn gateway_checkpoint_snapshot_parents_json_null_falls_back() {
    let job_id = "job-r6b-pnull-01";
    let (owner, schema, node_a, epoch) =
        cas_harness_std("rj_r6b_parents_null", "n_r6b_pnull", 43, &mttr_job(job_id));

    // Turn 1: explicit JSON null parents together with a scalar
    // `parent_snapshot_digest` -> canonical parents must be exactly [parent].
    let parent_digest = format!("sha256:{}", "d1".repeat(32));
    let snap1 = format!("sha256:{}", "a1".repeat(32));
    let tree1 = format!("sha256:{}", "b1".repeat(32));
    let oid1 = "1111111111111111111111111111111111111111";
    let payload1 = json!({
        "turn_seq": 1,
        "snapshot_digest": snap1,
        "tree_digest": tree1,
        "git_oid": oid1,
        "parent_snapshot_digest": parent_digest,
        "snapshot_parents": null,
        "source_event_id": "evt-r6b-pnull-1",
        "idempotency_key": "idem-r6b-pnull-1",
        "reason": "periodic",
    });
    let c1 = ck(&owner, &node_a, job_id, epoch).send(
        &payload1,
        "explicit null parents with a scalar parent must succeed",
    );
    assert!(c1.committed, "answer: {}", c1.answer);
    assert!(
        c1.answer.get("error").is_none(),
        "success answer must not carry an error: {}",
        c1.answer
    );
    assert_eq!(c1.answer["ref_snapshot"], snap1);
    let row1 = owner
        .get_snapshot(&snap1)
        .expect("get snap1")
        .expect("snap1 canonical row");
    assert_eq!(row1.parents, vec![parent_digest.clone()]);

    // Turn 2: explicit JSON null parents and no scalar parent -> `{}`.
    let snap2 = format!("sha256:{}", "a2".repeat(32));
    let tree2 = format!("sha256:{}", "b2".repeat(32));
    let oid2 = "2222222222222222222222222222222222222222";
    let payload2 = json!({
        "turn_seq": 2,
        "snapshot_digest": snap2,
        "tree_digest": tree2,
        "git_oid": oid2,
        "snapshot_parents": null,
        "source_event_id": "evt-r6b-pnull-2",
        "idempotency_key": "idem-r6b-pnull-2",
        "reason": "turn_end",
    });
    let c2 = ck(&owner, &node_a, job_id, epoch).send(
        &payload2,
        "explicit null parents without a scalar parent must succeed",
    );
    assert!(c2.committed, "answer: {}", c2.answer);
    assert!(
        c2.answer.get("error").is_none(),
        "success answer must not carry an error: {}",
        c2.answer
    );
    assert_eq!(c2.answer["ref_snapshot"], snap2);
    let row2 = owner
        .get_snapshot(&snap2)
        .expect("get snap2")
        .expect("snap2 canonical row");
    assert!(
        row2.parents.is_empty(),
        "null snapshot_parents with no scalar parent must fall back to {{}}"
    );

    // Direct SQL reads of the persisted text[] confirm the fallback shape.
    let mut client = admin(&schema);
    let parents1: Vec<String> = client
        .query_one(
            "select parents from spawn_snapshots where id = $1",
            &[&snap1],
        )
        .expect("parents1 row")
        .get(0);
    assert_eq!(parents1, vec![parent_digest]);
    let parents2: Vec<String> = client
        .query_one(
            "select parents from spawn_snapshots where id = $1",
            &[&snap2],
        )
        .expect("parents2 row")
        .get(0);
    assert!(parents2.is_empty());
}

/// PR#399 R6 P1-4: every checkpoint must carry a strictly 40-hex
/// `git_oid`; the old `substr(snapshot_digest, 8, 40)` fallback that projected
/// a sha256 prefix is deleted. Missing, JSON null, empty, short, non-hex
/// and 39-char values are all `bad_request`; a valid OID commits and is
/// echoed in the answer.
#[test]
fn gateway_checkpoint_r6_git_oid_is_mandatory_40_hex() {
    let job_id = "job-r6-gitoid-01";
    let (owner, schema, node_a, epoch) =
        cas_harness_std("rj_r6_gitoid", "n_r6_gitoid", 42, &mttr_job(job_id));

    let base = json!({
        "turn_seq": 1,
        "snapshot_digest": format!("sha256:{}", "11".repeat(32)),
        "tree_digest": format!("sha256:{}", "22".repeat(32)),
        "source_event_id": "evt-r6-gitoid-1",
        "idempotency_key": "idem-r6-gitoid-1",
        "reason": "periodic",
    });
    let missing = ck(&owner, &node_a, job_id, epoch).send(&base, "missing git_oid call");
    assert!(!missing.committed);
    assert_eq!(missing.answer["error"], "bad_request");

    let bad_values: [Value; 5] = [
        Value::Null,
        json!(""),
        json!("abc123"),
        json!("g".repeat(40)),
        json!("0123456789abcdef0123456789abcdef0123456"),
    ];
    for (i, bad_oid) in bad_values.iter().enumerate() {
        let mut p = base.clone();
        p["git_oid"] = bad_oid.clone();
        p["turn_seq"] = json!(2 + i64::try_from(i).expect("enumerate index fits i64"));
        p["idempotency_key"] = json!(format!("idem-r6-gitoid-bad-{i}"));
        p["source_event_id"] = json!(format!("evt-r6-gitoid-bad-{i}"));
        let res = ck(&owner, &node_a, job_id, epoch).send(&p, "bad git_oid call");
        assert!(!res.committed, "git_oid {bad_oid} must be rejected");
        assert_eq!(
            res.answer["error"], "bad_request",
            "git_oid {bad_oid} must be bad_request"
        );
    }

    // The valid submission reuses the baseline turn/idempotency key: every
    // rejected attempt failed validation before any insert.
    let valid_oid = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
    let mut ok = base.clone();
    ok["git_oid"] = json!(valid_oid);
    let committed = ck(&owner, &node_a, job_id, epoch).send(&ok, "valid git_oid checkpoint");
    assert!(committed.committed);
    assert_eq!(committed.answer["git_oid"], valid_oid);

    assert_eq!(
        count_sql(&mut admin(&schema), "count", SQL_Q063, &[&job_id]),
        1,
        "only the valid git_oid submission may persist a row"
    );
}

/// Shared R7 55000 rollback harness for the two `collected`-snapshot branches.
/// Seeds a `collected` snapshot row under `seed_id` (branch 1 seeds the wire
/// id itself; branch 2 seeds a distinct alias sharing `git_oid`/`tree`),
/// then proves the raw SQL RPC raises SQLSTATE 55000 `not live`, the typed
/// store maps it to `StoreError::Backend` with the `(55000)` marker, and the
/// checkpoint / `spawn_refs` / `spawn_ref_log` rows all roll back while the
/// single seeded snapshot with that git_oid is untouched.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn assert_collected_snapshot_55000(
    case: &str,
    node_name: &str,
    seed: u8,
    job_id: &str,
    wire_snapshot: &str,
    seed_id: &str,
    tree: &str,
    git_oid: &str,
    event_id: &str,
    idem_key: &str,
    seed_label: &str,
    direct_label: &str,
) {
    let (owner, schema, node_a, epoch) = cas_harness_std(case, node_name, seed, &mttr_job(job_id));
    let mut admin = admin(&schema);
    // Seed the canonical row directly in the collected state. The snapshot
    // guard trigger only constrains UPDATE/DELETE, so an owner INSERT with
    // state='collected' is accepted.
    //
    // Branch 1 passes `seed_id == wire_snapshot`: the wire id itself is the
    // collected row. Branch 2 passes a distinct alias id.
    //
    // The collected canonical row lives under the alias id; the checkpoint's
    // wire id is a not-yet-recorded digest of the same Git content.
    admin
        .execute(SQL_Q068, &[&seed_id, &git_oid, &tree])
        .expect(seed_label);

    let payload = json!({
        "turn_seq": 1,
        "snapshot_digest": wire_snapshot,
        "tree_digest": tree,
        "git_oid": git_oid,
        "snapshot_parents": [],
        "source_event_id": event_id,
        "idempotency_key": idem_key,
        "reason": "turn_end",
    });

    // Direct SQL call: the exact custom SQLSTATE and message contract.
    let direct = admin
        .query_one(
            "select spawn_node_gw_checkpoint($1, $2, $3, $4, $5::jsonb)",
            &[&node_a, &boot(1), &job_id, &epoch, &payload],
        )
        .expect_err(direct_label);
    let db_err = direct
        .as_db_error()
        .expect("checkpoint canonicalization failure must be a server DB error");
    assert_eq!(db_err.code().code(), "55000", "{direct}");
    assert!(
        db_err.message().contains("not live"),
        "unexpected SQL message: {}",
        db_err.message()
    );

    // The typed store path maps the same SQLSTATE into StoreError::Backend
    // with the `(55000)` marker. The repeated call uses the same idempotency
    // key; the first attempt rolled its checkpoint insert back, so this one
    // reaches the same canonicalization and fails identically.
    let err = owner
        .node_gw_checkpoint(&node_a, &boot(1), job_id, epoch, &payload, |v| {
            v["ok"] == true
        })
        .expect_err("owner checkpoint must surface the 55000 backend error");
    assert!(
        matches!(&err, StoreError::Backend(m) if m.contains("(55000)") && m.contains("not live")),
        "{err:?}"
    );

    assert_eq!(
        count_sql(&mut admin, "count checkpoints", SQL_Q063, &[&job_id]),
        0,
        "the 55000 exception must roll the checkpoint insert back"
    );
    let ref_name = format!("remote-ckpt/{job_id}");
    assert_eq!(
        count_sql(
            &mut admin,
            "count refs",
            SQL_Q069,
            &[&"_remote_checkpoints", &ref_name]
        ),
        0,
        "no remote-ckpt ref may survive the rollback"
    );
    assert_eq!(
        count_sql(
            &mut admin,
            "count ref log",
            SQL_Q070,
            &[&"_remote_checkpoints", &ref_name]
        ),
        0,
        "no ref journal entry may survive the rollback"
    );
    // The seeded collected alias row itself is untouched (no state flip, no
    // duplicate row): exactly one snapshot with that git_oid.
    assert_eq!(
        count_sql(
            &mut admin,
            "count snapshots by oid",
            "select count(*) from spawn_snapshots where git_oid = $1",
            &[&git_oid]
        ),
        1,
        "the failed checkpoint must not insert the wire id"
    );
}

/// PR#399 R7 P1-1 (conflict branch 1): the checkpoint's wire snapshot id
/// already exists as a `collected` row with the same git_oid/tree/parents
/// (the shape `spawn_snapshot_mark_collected` leaves behind). The canonical
/// select `where id = v_snapshot` must raise SQLSTATE 55000
/// `snapshot % is %, not live`; the exception rolls the whole checkpoint
/// transaction back — zero `spawn_remote_checkpoints` rows and no
/// `remote-ckpt/<job>` ref or journal entry.
#[test]
fn gateway_checkpoint_r7_collected_direct_id_raises_55000() {
    let wire = format!("sha256:{}", "a7".repeat(32));
    let tree = format!("sha256:{}", "b8".repeat(32));
    let git_oid = "01".repeat(20);
    assert_collected_snapshot_55000(
        "rj_r7_collected_id",
        "n_r7_coll_id",
        47,
        "job-r7-coll-id-01",
        &wire,
        &wire,
        &tree,
        &git_oid,
        "evt-r7-coll-id-1",
        "idem-r7-coll-id-1",
        "seed collected snapshot under the wire id",
        "collected direct-id canonicalization must raise 55000",
    );
}

/// PR#399 R7 P1-1 (conflict branch 2): the wire snapshot id is fresh but
/// its `git_oid` already belongs to a DIFFERENT (`collected`) canonical
/// alias row with the same tree/parents (a host-landed snapshot recorded
/// under another SHA-256 framing that has since been collected). The
/// `where git_oid = v_git_oid` select must raise 55000, and the whole
/// checkpoint transaction rolls back exactly as in branch 1.
#[test]
fn gateway_checkpoint_r7_collected_git_oid_alias_raises_55000() {
    let wire = format!("sha256:{}", "d1".repeat(32));
    let alias = format!("sha256:{}", "e2".repeat(32));
    let tree = format!("sha256:{}", "f3".repeat(32));
    let git_oid = "a1".repeat(20);
    assert_collected_snapshot_55000(
        "rj_r7_collected_oid",
        "n_r7_coll_oid",
        48,
        "job-r7-coll-oid-01",
        &wire,
        &alias,
        &tree,
        &git_oid,
        "evt-r7-coll-oid-1",
        "idem-r7-coll-oid-1",
        "seed collected alias snapshot",
        "collected git_oid alias canonicalization must raise 55000",
    );
}
// ── Wave 2C recovery-region compaction kit (rec2c): repeated recovery/SQL shapes ──

type Rec2cRes = Result<Value, StoreError>;

const R2C_DEGRADED_BY_ID: &str = "update spawn_node_state set degraded = true where node_id = $1";
const R2C_NODE_SPEC: &str = "update spawn_node_state set spec = $1 where node_id = $2";
const R2C_DELETE_JOB: &str = "delete from spawn_remote_jobs where job_id = $1";
const R2C_EXCLUDED_ONE: &str =
    "update spawn_remote_jobs set excluded_nodes = array[$1] where job_id = $2";
const R2C_LOST_RECORDED: &str =
    "update spawn_node_state set lost_recorded = true where node_id = $1";
const R2C_LEASE_AGE: &str =
    "update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - $2 where job_id = $1";
const R2C_R61_NATIVE_ONE: &str = "update spawn_remote_checkpoints set native_session_id = 'nat-r61-live-1' where job_id = $1 and turn_seq = 1";
const R2C_R61_LIVE2: &str = "insert into spawn_remote_checkpoints (job_id, lease_epoch, turn_seq, node_id, snapshot_digest, tree_digest, native_session_id, source_event_id, idempotency_key, recorded_at_ms) values ($1, 1, 2, $2, $3, $4, 'nat-r61-live-2', 'evt-r61-live2', 'idem-r61-live2', spawn_now_ms())";
const R2C_DUP_INSERT: &str = "insert into spawn_remote_jobs (job_id, kind, cell_id, priority, judging_id, mission_id, task_id, spec, requires, cost, base_commit, excluded_nodes, max_attempts, enqueued_at_ms, queue_deadline_ms, attended_on) select 'agent-r25-dup-0001', kind, cell_id, priority, judging_id, mission_id, task_id, spec, requires, cost, base_commit, excluded_nodes, max_attempts, enqueued_at_ms, queue_deadline_ms, attended_on from spawn_remote_jobs where job_id = $1";
const R2C_CHAIN_HOPS: &str = "insert into spawn_remote_jobs (job_id, kind, cell_id, priority, mission_id, task_id, spec, requires, cost, base_commit, excluded_nodes, max_attempts, enqueued_at_ms, queue_deadline_ms, state) select format('agent-rjd-hop-%s', lpad(n::text, 4, '0')), 'agent', j.cell_id, j.priority, j.mission_id, j.task_id, j.spec || jsonb_build_object('recovered_from_job_id', case when n = 1 then $1 else format('agent-rjd-hop-%s', lpad((n - 1)::text, 4, '0')) end), j.requires, j.cost, j.base_commit, '{}', j.max_attempts, j.enqueued_at_ms, j.queue_deadline_ms, 'queued' from generate_series(1, 63) n, spawn_remote_jobs j where j.job_id = $1";
const R2C_FAULT_NEXT: &str = "select kind #>> '{detail,record,next}' from spawn_events where kind #>> '{detail,record,type}' = 'remote_job.host_fault' and kind #>> '{detail,record,job_id}' = $1";
const R2C_NODE_STATUS: &str = "select status from spawn_node_state where node_id = $1";
const R2C_NODE_LOST: &str = "select lost_recorded from spawn_node_state where node_id = $1";
const R2C_WAITING_LOCKS: &str = "select count(*) from pg_locks w where w.locktype = 'transactionid' and not w.granted and exists (select 1 from pg_locks b where b.locktype = 'transactionid' and b.granted and b.transactionid = w.transactionid and b.pid = $1)";
const R2C_JOB_COUNT: &str = "select count(*) from spawn_remote_jobs";
const R2C_EVENT_SOURCE: &str = "select count(*) from spawn_events where source_event_id = $1";
const R2C_EVENT_LIKE: &str = "select count(*) from spawn_events where source_event_id like $1";
const R2C_STRIKES: &str = "select host_fault_strikes from spawn_node_state where node_id = $1";
const R2C_TX1_LOCK: &str = "select 1 from spawn_remote_jobs where job_id = $1 for update";
const R2C_TX1_EXPIRE: &str = "update spawn_remote_jobs set lease_expires_ms = (extract(epoch from clock_timestamp()) * 1000 + 150)::bigint where job_id = $1";
const R2C_EXPIRY_POLL: &str =
    "select lease_expires_ms <= spawn_now_ms() from spawn_remote_jobs where job_id = $1";

fn rec2c_recover_empty(s: &PostgresStore, o: &str, n: &str, t: Option<&str>) -> Rec2cRes {
    s.remote_job_recover(o, n, t, &json!({}))
}
fn rec2c_recover_spec(
    store: &PostgresStore,
    old: &str,
    new: &str,
    target: Option<&str>,
    spec: &Value,
) -> Rec2cRes {
    store.remote_job_recover(old, new, target, spec)
}
fn rec2c_recover_cross(s: &PostgresStore, o: &str, n: &str, t: Option<&str>) -> Rec2cRes {
    s.remote_job_recover(o, n, t, &json!({"recovery_mode": "cross_host"}))
}
fn rec2c_enqueue_agent(s: &PostgresStore, job: &RemoteJobSpec) -> Result<String, StoreError> {
    s.remote_job_enqueue(job)
}
fn rec2c_seed_unattended(
    s: &PostgresStore,
    n: &str,
    h: &str,
    seq: i64,
    j: &str,
    turn: i64,
    key: &str,
) -> Result<String, StoreError> {
    let enqueued = s.remote_job_enqueue(&agent_job(j, None))?;
    assert_r2_grant(s, n, h, seq, j, 1);
    r2_checkpoint(s, n, j, 1, turn, key);
    Ok(enqueued)
}
fn rec2c_grant_ckpt(s: &PostgresStore, n: &str, h: &str, seq: i64, j: &str, turn: i64, key: &str) {
    assert_r2_grant(s, n, h, seq, j, 1);
    r2_checkpoint(s, n, j, 1, turn, key);
}
fn rec2c_ckpt_payload(turn: i64, key: &str, summary: &str) -> Value {
    json!({
        "turn_seq": turn,
        "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
        "tree_digest": format!("sha256:{}", "bb".repeat(32)),
        "git_oid": "cc".repeat(20),
        "source_event_id": format!("evt-{key}"),
        "idempotency_key": format!("idem-{key}"),
        "summary": summary,
    })
}
fn rec2c_job_count(client: &mut Client) -> i64 {
    count_sql(client, "count query", R2C_JOB_COUNT, &[])
}
fn rec2c_event_source_count(client: &mut Client, source_event_id: &str) -> i64 {
    count_sql(client, "count query", R2C_EVENT_SOURCE, &[&source_event_id])
}
fn rec2c_event_like_count(client: &mut Client, pattern: &str) -> i64 {
    count_sql(client, "count query", R2C_EVENT_LIKE, &[&pattern])
}
fn rec2c_job_fault(
    s: &PostgresStore,
    job: &str,
    epoch: i64,
    kind: &str,
    spill: bool,
    next: FaultNext,
) -> Result<FaultOutcome, StoreError> {
    s.remote_job_fault(job, epoch, kind, spill, next)
}
fn rec2c_gw_client(schema: &common::Schema) -> PostgresStore {
    let url = spawn_postgres::role_url_with_passfile(
        &common::schema_url(schema),
        "spawn_node_gateway",
        None,
    )
    .unwrap();
    PostgresStore::connect_with_options(&url, &spawn_postgres::ConnectOptions::default()).unwrap()
}
const R2C_PID: &str = "select pg_backend_pid()";
fn rec2c_delete_job(client: &mut Client, job: &str) -> Result<u64, postgres::Error> {
    client.execute(R2C_DELETE_JOB, &[&job])
}
#[test]
fn remote_job_latest_checkpoint_and_recover_pin_target_node_and_enforce_rbac() {
    let (owner, schema) = store("rj_recover_pin");
    let agent_spec_sha = "c".repeat(64);
    let node_a = enroll_agent_sandbox_node(&owner, "n_rec_a", 30, &agent_spec_sha);
    let node_b = enroll_agent_sandbox_node(&owner, "n_rec_b", 31, &agent_spec_sha);
    let node_c = enroll_agent_sandbox_node(&owner, "n_rec_c", 32, &agent_spec_sha);

    // Current-main AR-5C contract: an unattended agent job must use the
    // `claude`/`codex` engine allowlist, a 40-hex workspace base, terminal
    // == job id and one L0/L1 tier charge. The canonical `agent_job`
    // fixture carries exactly that shape. The #400 generalized engine
    // grammar remains covered by `spawn_node_admits`/placement and the
    // recovery planner unit tests.
    let seed_job = agent_job("agent-rec-0001", None);
    rec2c_enqueue_agent(&owner, &seed_job).expect("enqueue seed job");
    assert_eq!(
        owner
            .remote_job_latest_checkpoint("agent-rec-0001")
            .unwrap(),
        None
    );

    let seed_beat = r2_agent_beat(&agent_spec_sha, 8, &[]);
    let epoch = grants(&beat_once(&owner, &node_a, &boot(1), 2, &seed_beat))[0].1;
    // PR#399 R6: the direct SQL checkpoint path requires a mandatory
    // 40-hex canonical Git OID (the HTTP gateway projects it itself).
    let ckpt_payload = rec2c_ckpt_payload(2, "rec-2", "partial fix ready");
    assert!(
        ck(&owner, &node_a, "agent-rec-0001", epoch)
            .send(&ckpt_payload, "checkpoint committed")
            .committed
    );
    let row = owner
        .remote_job_latest_checkpoint("agent-rec-0001")
        .unwrap()
        .unwrap();
    assert_eq!((row.turn_seq, row.node_id.as_str()), (2, node_a.as_str()));

    let rec =
        rec2c_recover_cross(&owner, "agent-rec-0001", "agent-rec-0002", Some(&node_b)).unwrap();
    assert_eq!(
        (rec["ok"].clone(), rec["fenced_epoch"].clone()),
        (json!(true), json!(epoch + 1))
    );
    assert_eq!(
        owner
            .remote_jobs_recent(RemoteJobKind::Agent, 5)
            .unwrap()
            .len(),
        2
    );
    assert_recovery_pinning_and_rbac(&owner, &schema, &node_a, &node_b, &node_c, &seed_beat);
}

fn enroll_agent_sandbox_node(
    owner: &PostgresStore,
    name: &str,
    seed: u8,
    spec_sha: &str,
) -> String {
    let node_id = enroll(owner, name, seed, &json!({}));
    beat_once(owner, &node_id, &boot(1), 1, &beat(&[], &[], 0, 0));
    // AR-5C runtime-2 capability spec (spawn-hc + agent-runtime "2" +
    // non-empty jail + `sandbox:namespace` label, an `agent_claude` pool
    // and a 1 TiB tmpfs budget), matching the seed beat's capacities.
    let sandbox_spec = agent_spec(name);
    let res = owner
        .node_gw_spec(&node_id, &boot(1), spec_sha, &sandbox_spec, |v| {
            v["ok"] == true
        })
        .expect("node_gw_spec");
    assert!(res.committed, "spec committed: {}", res.answer);
    node_id
}

fn assert_recovery_pinning_and_rbac(
    owner: &PostgresStore,
    schema: &common::Schema,
    node_a: &str,
    node_b: &str,
    node_c: &str,
    seed_beat: &Value,
) {
    assert!(grants(&beat_once(owner, node_a, &boot(1), 3, seed_beat)).is_empty());
    assert!(grants(&beat_once(owner, node_c, &boot(1), 2, seed_beat)).is_empty());
    assert_eq!(
        grants(&beat_once(owner, node_b, &boot(1), 2, seed_beat)),
        vec![("agent-rec-0002".to_string(), 1)]
    );

    let gw = rec2c_gw_client(schema);
    assert!(gw.remote_job_latest_checkpoint("agent-rec-0001").is_err());
    assert!(rec2c_recover_empty(&gw, "agent-rec-0001", "agent-rec-0003", None).is_err());
}

// ── PR#400 R2: the five CR R1 P1 surgical fixes (2026-12-02) ─────────────

/// An agent-sandbox node enrolled in an explicit `cell`. The cell is fixed
/// by the enroll token (production `spawn_node_enroll_token`), exactly as
/// the cell-scoped grant scan (`j.cell_id = n.cell_id`) requires.
fn enroll_agent_sandbox_node_cell(
    owner: &PostgresStore,
    name: &str,
    seed: u8,
    cell: &str,
    spec_sha: &str,
) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(100); 32];
    owner
        .node_enroll_token(name, Some(cell), &token, 600_000)
        .expect("a cell enroll token");
    let enrolled = owner
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec: &json!({"v": 1, "name": name, "holds": {}}),
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll");
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    let node_id = enrolled.answer["node_id"]
        .as_str()
        .expect("a node id")
        .to_string();
    beat_once(owner, &node_id, &boot(1), 1, &beat(&[], &[], 0, 0));
    let mut spec = agent_spec(name);
    spec["cell_id"] = json!(cell);
    let res = owner
        .node_gw_spec(&node_id, &boot(1), spec_sha, &spec, |v| v["ok"] == true)
        .expect("node_gw_spec");
    assert!(res.committed, "spec committed: {}", res.answer);
    node_id
}

/// A ready agent beat advertising the canonical runtime-2 spec sha and
/// `free` slots in the `agent_claude` pool. `leases` is the set of leases
/// this node currently holds at their granted epochs; an empty list tells
/// the beat reconciliation that every DB lease on this node is `grant_lost`
/// and gets fenced/requeued, so beats that follow a grant must echo it.
fn r2_agent_beat(spec_sha: &str, free: i64, leases: &[(&str, i64)]) -> Value {
    let lease_pairs: Vec<(String, i64)> = leases
        .iter()
        .map(|(job_id, epoch)| (job_id.to_string(), *epoch))
        .collect();
    let mut body = beat(&lease_pairs, &[], 12, 1_048_576);
    body["spec_sha256"] = json!(spec_sha);
    body["capacities"]["agent_claude"] = json!({"free": free, "total": 8});
    body
}

/// Record one durable checkpoint for `job` at `epoch` from `node`.
fn r2_checkpoint(owner: &PostgresStore, node: &str, job: &str, epoch: i64, turn: i64, key: &str) {
    let payload = rec2c_ckpt_payload(turn, key, "R2 recovery checkpoint");
    let res = owner
        .node_gw_checkpoint(node, &boot(1), job, epoch, &payload, |v| v["ok"] == true)
        .expect("checkpoint call");
    assert!(res.committed, "checkpoint committed: {}", res.answer);
}

/// The raw `spawn_remote_jobs` row as JSON.
fn r2_job_json(client: &mut Client, id: &str) -> Value {
    client
        .query_one(SQL_Q071, &[&id])
        .expect("the job row")
        .get("j")
}

/// The four J6 pin-rejection target states exercised by
/// `r2_recover_rewrites_terminal_and_enforces_target_eligibility`. Each row
/// in `j6_reject_cases` keeps its original setup and rationale comment.
enum J6TargetBad {
    /// Cross-cell target (c1 node): rejected, J6 untouched.
    CrossCell,
    /// Revoked target: rejected, J6 untouched; the node-admin call names the
    /// enrolled node name (`r21_d`).
    RevokeName(&'static str),
    /// Drained target: rejected, J6 untouched; node-admin drain names
    /// `r21_e`.
    DrainName(&'static str),
    /// Degraded target (the three-strike flag): rejected; the flag is set
    /// directly via SQL on the target node.
    Degrade,
}

/// R2-1 + R2-2 (SQL half): a recovered successor carries
/// `inputs.terminal == its own job id` and passes the runtime-2 problem
/// validator; an explicit pin is rejected (`ineligible_target`) for a
/// cross-cell, revoked, drained or degraded node and for an attended job
/// whose operator name differs — every rejection leaves the old job leased
/// at its epoch and inserts no successor.
#[test]
#[allow(clippy::too_many_lines)]
fn r2_recover_rewrites_terminal_and_enforces_target_eligibility() {
    let (owner, _schema, mut client) = rj_fixture("rj_r2_r21_r22");
    let sha = "c".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "r21_a", 60, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r21_b", 61, "c0", &sha);
    let node_c1 = enroll_agent_sandbox_node_cell(&owner, "r21_c1", 62, "c1", &sha);
    let node_d = enroll_agent_sandbox_node_cell(&owner, "r21_d", 63, "c0", &sha);
    let node_e = enroll_agent_sandbox_node_cell(&owner, "r21_e", 64, "c0", &sha);

    // Seed J1: unattended c0 job leased on A with a durable checkpoint.
    let j1 = "agent-r21-j1-0001";
    rec2c_seed_unattended(&owner, &node_a, &sha, 2, j1, 2, "r21-j1").expect("enqueue j1");

    // R2-1: J1 -> J2 pinned to the healthy c0 node B.
    let j2 = "agent-r21-j2-0002";
    let rec = rec2c_recover_cross(&owner, j1, j2, Some(&node_b)).unwrap();
    assert_eq!(rec["ok"], true, "{rec}");
    assert_eq!(rec["dedup"], false);
    assert_eq!(rec["fenced_epoch"], json!(2));
    let row2 = r2_job_json(&mut client, j2);
    assert_eq!(row2["cell_id"], "c0");
    assert_eq!(row2["spec"]["inputs"]["terminal"], j2);
    assert_eq!(row2["spec"]["recovered_from_job_id"], j1);
    assert_eq!(row2["spec"]["target_node_id"], node_b);
    // The recovered job satisfies the same runtime-2 problem predicate the
    // enqueue path applies (the brief's `spawn_remote_agent_job_invalid` is
    // this function in the live schema).
    let problem: Option<String> = client.query_one(SQL_Q072, &[&j2]).unwrap().get(0);
    assert!(
        problem.is_none(),
        "recovered job must be valid: {problem:?}"
    );
    assert_eq!(state(&owner, j1).state(), RemoteJobState::Cancelled);

    // R2-1: a successor id outside the runtime-2 grammar is bad_request and
    // writes nothing.
    let bad = rec2c_recover_empty(&owner, j1, "bad id!", None).unwrap();
    assert_eq!(bad, json!({"ok": false, "error": "bad_request"}));

    // A fresh leased+checkpointed J6 carries every target-rejection case.
    let j6 = "agent-r21-j6-0006";
    rec2c_seed_unattended(&owner, &node_a, &sha, 3, j6, 1, "r21-j6").expect("enqueue j6");

    // Every target-rejection arm performs its exact original preparation,
    // then asserts the same refusal and J6-untouched invariants; the
    // successor-id absence check holds for each fresh proposed id.
    let j6_reject_cases: [(&str, &str, &str, J6TargetBad); 4] = [
        // Cross-cell target (c1 node): rejected, J6 untouched.
        (
            "cross-cell c1",
            &node_c1,
            "agent-r21-j7-0007",
            J6TargetBad::CrossCell,
        ),
        // Revoked target: rejected, J6 untouched.
        (
            "revoked d",
            &node_d,
            "agent-r21-j8-0008",
            J6TargetBad::RevokeName("r21_d"),
        ),
        // Drained target: rejected, J6 untouched.
        (
            "drained e",
            &node_e,
            "agent-r21-j9-0009",
            J6TargetBad::DrainName("r21_e"),
        ),
        // Degraded target (the three-strike flag): rejected.
        (
            "degraded b",
            &node_b,
            "agent-r21-j10-0010",
            J6TargetBad::Degrade,
        ),
    ];
    for case in &j6_reject_cases {
        let (label, target, succ, bad_kind) = case;
        match bad_kind {
            J6TargetBad::CrossCell => {}
            J6TargetBad::RevokeName(name) => {
                assert!(
                    owner
                        .node_admin(name, NodeAction::Revoke)
                        .expect("revoke d")
                );
            }
            J6TargetBad::DrainName(name) => {
                assert!(owner.node_admin(name, NodeAction::Drain).expect("drain e"));
            }
            J6TargetBad::Degrade => {
                client.execute(R2C_DEGRADED_BY_ID, &[target]).unwrap();
            }
        }
        let rejected = rec2c_recover_empty(&owner, j6, succ, Some(target)).unwrap();
        assert_eq!(rejected["error"], "ineligible_target", "{label}");
        assert_eq!(state(&owner, j6).state(), RemoteJobState::Leased, "{label}");
        assert_eq!(state(&owner, j6).lease_epoch, 1, "{label}");
        assert!(
            owner.remote_job(succ).unwrap().is_none(),
            "{label}: rejected recovery must insert no successor"
        );
    }

    // Attended J_A on operator `r21_a`: a pin to another operator's node is
    // rejected by the name gate; the matching operator recovers cleanly and
    // the successor keeps the attended binding and rewrites its terminal.
    let ja = "agent-r21-att-01";
    rec2c_enqueue_agent(&owner, &agent_job(ja, Some("r21_a"))).expect("enqueue attended ja");
    let ga = grants(&beat_once(
        &owner,
        &node_a,
        &boot(1),
        4,
        &r2_agent_beat(&sha, 1, &[(j6, 1)]),
    ));
    assert_eq!(ga, vec![(ja.to_string(), 1)]);
    r2_checkpoint(&owner, &node_a, ja, 1, 1, "r21-att");
    let wrong_op = rec2c_recover_empty(&owner, ja, "agent-r21-att2-02", Some(&node_b)).unwrap();
    assert_eq!(wrong_op["error"], "ineligible_target");
    assert_eq!(state(&owner, ja).state(), RemoteJobState::Leased);
    let ja2 = "agent-r21-att2-03";
    let ok_att = rec2c_recover_empty(&owner, ja, ja2, Some(&node_a)).unwrap();
    assert_eq!(ok_att["ok"], true, "{ok_att}");
    let row_a2 = r2_job_json(&mut client, ja2);
    assert_eq!(row_a2["spec"]["inputs"]["terminal"], ja2);
    assert_eq!(row_a2["attended_on"], "r21_a");
    assert_eq!(row_a2["cell_id"], "c0");
}

/// R2-5: a lost-response retry with a fresh proposed id returns the FIRST
/// successor (`dedup: true`) and inserts no second row / event; the partial
/// unique index is the hard backstop; a chained `J2 -> J3` recovery works;
/// and recovering a job that already reached `completed` returns
/// `already_succeeded` with the old row untouched.
#[test]
fn r2_recover_is_single_successor_idempotent_chains_and_rejects_completed() {
    let (owner, _schema, mut client) = rj_fixture("rj_r2_r25");
    let sha = "d".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "r25_a", 70, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r25_b", 71, "c0", &sha);

    let j1 = "agent-r25-j1-0001";
    rec2c_seed_unattended(&owner, &node_a, &sha, 2, j1, 2, "r25-j1").expect("enqueue j1");

    // First recovery J1 -> J2.
    let j2 = "agent-r25-j2-0002";
    let rec1 = rec2c_recover_cross(&owner, j1, j2, Some(&node_b)).unwrap();
    assert_eq!(rec1["ok"], true, "{rec1}");
    assert_eq!(rec1["dedup"], false);
    assert_eq!(rec1["new_job_id"], j2);

    // Lost-response retry with a different (but grammar-valid) proposed id.
    let rec2 = rec2c_recover_empty(&owner, j1, "agent-r25-j2-lost", Some(&node_b)).unwrap();
    assert_eq!(rec2["ok"], true, "{rec2}");
    assert_eq!(rec2["dedup"], true);
    assert_eq!(rec2["old_job_id"], j1);
    assert_eq!(rec2["new_job_id"], j2);
    let successor_count = recovery_successor_count(&mut client, j1);
    assert_eq!(successor_count, 1, "exactly one successor per old job");
    let lost_events =
        rec2c_event_source_count(&mut client, "remote_job:agent-r25-j2-lost:recovery");
    assert_eq!(lost_events, 0, "a deduped retry emits no recovery event");
    let j2_events = rec2c_event_source_count(&mut client, &format!("remote_job:{j2}:recovery"));
    assert_eq!(j2_events, 1);

    // The partial unique index itself rejects a second successor row even if
    // a writer bypasses the dedup lookup.
    let dup = client.execute(R2C_DUP_INSERT, &[&j2]);
    let dup_err = dup.expect_err("the partial unique index must reject a duplicate successor");
    let dup_db = dup_err
        .as_db_error()
        .unwrap_or_else(|| panic!("expected a server error for the duplicate insert: {dup_err:?}"));
    assert!(
        dup_db
            .message()
            .contains("spawn_remote_jobs_recovered_from_unique"),
        "expected the recovered_from unique index violation, got: {}",
        dup_db.message()
    );

    // Chained recovery J2 -> J3: grant J2 on its pin B, checkpoint it, recover.
    rec2c_grant_ckpt(&owner, &node_b, &sha, 2, j2, 3, "r25-j2");
    let j3 = "agent-r25-j3-0003";
    let rec3 = rec2c_recover_empty(&owner, j2, j3, Some(&node_b)).unwrap();
    assert_eq!(rec3["ok"], true, "{rec3}");
    assert_eq!(rec3["dedup"], false);
    let row3 = r2_job_json(&mut client, j3);
    assert_eq!(row3["spec"]["inputs"]["terminal"], j3);
    assert_eq!(row3["spec"]["recovered_from_job_id"], j2);
    assert_eq!(row3["spec"]["checkpoint"]["job_id"], j2);

    // A completed (successful) job is never recovered.
    let j4 = "agent-r25-j4-0004";
    rec2c_enqueue_agent(&owner, &agent_job(j4, None)).expect("enqueue j4");
    assert_r2_grant(&owner, &node_a, &sha, 3, j4, 1);
    complete(&owner, &node_a, j4, 1);
    assert_eq!(state(&owner, j4).state(), RemoteJobState::Completed);
    let done = rec2c_recover_empty(&owner, j4, "agent-r25-j5-0005", None).unwrap();
    assert_eq!(done, json!({"ok": false, "error": "already_succeeded"}));
    assert_eq!(state(&owner, j4).state(), RemoteJobState::Completed);
    assert!(owner.remote_job("agent-r25-j5-0005").unwrap().is_none());

    // J1, J2, J3, J4 only: the failed duplicate, the lost id and J5 wrote none.
    let total = rec2c_job_count(&mut client);
    assert_eq!(total, 4);
}

/// R2-3: a non-spill host fault on an explicitly PINNED unattended job
/// dead-letters (the pin would otherwise name the excluded faulting node and
/// leave the job trapped `queued` with zero eligible nodes); an UNPINNED
/// unattended job is requeued with the faulting node excluded and is granted
/// by the second cell peer (epoch advances through fault + re-grant).
#[test]
fn r2_3_pinned_host_fault_dead_letters_while_unpinned_fails_over() {
    let (owner, _schema, mut client) = rj_fixture("rj_r2_r23");
    let sha = "e".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "r23_a", 80, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r23_b", 81, "c0", &sha);

    // (a) Pinned job (the CLI explicit-target arm writes target_node_id).
    let jp = "agent-r23-pin-0001";
    let mut pinned = agent_job(jp, None);
    pinned.spec["target_node_id"] = json!(node_a);
    rec2c_enqueue_agent(&owner, &pinned).expect("enqueue pinned job");
    assert_r2_grant(&owner, &node_a, &sha, 2, jp, 1);
    complete(&owner, &node_a, jp, 1);
    let fault = rec2c_job_fault(&owner, jp, 1, "host_crash", false, FaultNext::Queued)
        .expect("pinned fault");
    assert!(
        matches!(
            fault,
            FaultOutcome::Applied {
                next: FaultNext::DeadLetter,
                ..
            }
        ),
        "{fault:?}"
    );
    assert_eq!(state(&owner, jp).state(), RemoteJobState::DeadLetter);
    let fault_next: String = client.query_one(R2C_FAULT_NEXT, &[&jp]).unwrap().get(0);
    assert_eq!(fault_next, "dead_letter");

    // (b) Unpinned job: ordinary non-spill fault requeues and excludes A.
    let ju = "agent-r23-free-0002";
    rec2c_enqueue_agent(&owner, &agent_job(ju, None)).expect("enqueue unpinned job");
    assert_r2_grant(&owner, &node_a, &sha, 3, ju, 1);
    complete(&owner, &node_a, ju, 1);
    let fault2 = rec2c_job_fault(&owner, ju, 1, "host_crash", false, FaultNext::Queued)
        .expect("unpinned fault");
    assert!(
        matches!(
            fault2,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }
        ),
        "{fault2:?}"
    );
    let requeued = state(&owner, ju);
    assert_eq!(requeued.state(), RemoteJobState::Queued);
    assert_eq!(requeued.excluded_nodes, vec![node_a.clone()]);
    // B (same cell, not excluded) wins the failover grant. The fault moved
    // the epoch 1 -> 2 and the grant assigns 3.
    assert_r2_grant(&owner, &node_b, &sha, 2, ju, 3);
}

// ── PR#400 R3: merged-spec gate, pin normalization and pre-fence target
//    validation, exclusion sets and canonical dedup (2026-12-02) ─────────

/// A complete valid runtime-2 `inputs` object for the unattended c0 claude
/// oneshot fixture ([`agent_job`]), with `terminal` set to the proposed
/// successor id; `spawn_remote_job_recover` rewrites it to the new job id
/// before the problem gate anyway.
fn r3_valid_inputs(new_job: &str) -> Value {
    json!({
        "engine": "claude",
        "terminal": new_job,
        "workspace": {"repo": "spawn", "base": "c".repeat(40)},
        "prompt_mode": "oneshot",
    })
}
// ── PR#400 R3/R4 recovery clusters (2026-12-02/03) ───────────────────────
// File-private builders and table-driven folds for the R3 merged-spec gate,
// exclusion/dedup failover and the R4-3/R4-4 attended lost-node gates. Every
// scenario comment from the pristine slice stays with its arm/block.

/// The runtime-2 problem validator's verdict for `job`: `None` when the row
/// passes (`spawn_remote_agent_job_problem` returns NULL), otherwise the
/// predicate reason string.
fn job_problem(client: &mut Client, job: &str) -> Option<String> {
    client.query_one(SQL_Q072, &[&job]).unwrap().get(0)
}

/// The canonical R3 cross-host checkpoint failover plan embedded in a
/// recovery spec and echoed by dedup answers: the first successor's pin,
/// the aa/bb snapshot/tree digests, `turn_seq = 1` and a cold target.
fn cross_host_failover_plan(target_node: &str, target_name: &str, summary: &str) -> Value {
    json!({
        "kind": "cross_host_checkpoint_failover",
        "target": {"node_id": target_node, "name": target_name, "warm_hit": false},
        "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
        "tree_digest": format!("sha256:{}", "bb".repeat(32)),
        "turn_seq": 1,
        "summary": summary,
    })
}

/// Attended seed: enqueue the operator-bound job, grant epoch 1 at seq 2 and
/// checkpoint at `turn_seq`. Returns the enqueue Result so the site keeps its
/// own `.expect(..)` label.
fn seed_attended_granted(
    owner: &PostgresStore,
    node: &str,
    operator_name: &str,
    spec_sha: &str,
    job: &str,
    turn_seq: i64,
    checkpoint_key: &str,
) -> Result<String, StoreError> {
    let enqueued = owner.remote_job_enqueue(&agent_job(job, Some(operator_name)))?;
    assert_r2_grant(owner, node, spec_sha, 2, job, 1);
    r2_checkpoint(owner, node, job, 1, turn_seq, checkpoint_key);
    Ok(enqueued)
}

/// The exact answer shape an R3 spec/pin rejection arm must return.
enum R3SpecArmExpect {
    /// `{"ok": false, "error": "bad_request", "problem": <reason>}`.
    Problem(&'static str),
    /// The exact bare `{"ok": false, "error": "bad_request"}` answer.
    BareBadRequest,
    /// A business refusal `{"ok": false, "error": "ineligible_target", ...}`.
    Ineligible,
}

/// Optional fixture mutation of a node's advertised spec before the
/// eligibility arm runs (the two runtime-2 gate arms).
enum R3SpecArmMutate {
    None,
    /// Advertise `agent-runtime` version 1 on `r3s_rt`.
    WeakRuntime,
    /// Remove `agent-jail` and reduce labels to `["os:linux"]` on `r3s_jail`.
    WeakJail,
}

/// One rejection arm of `r3_recover_validates_merged_spec_and_pins_before_fence`.
/// `param` is the explicit `p_target_node_id` argument; `payload` is the
/// recovery spec JSON; rows run in the pristine arm order.
struct R3SpecArm<'a> {
    /// Scenario label used in assertion failure messages.
    label: &'static str,
    /// The proposed successor job id (unique per arm).
    successor: &'static str,
    /// The explicit target parameter (`None` for the spec-only arms).
    param: Option<&'a str>,
    /// The recovery spec payload.
    payload: Value,
    expect: R3SpecArmExpect,
    mutate: R3SpecArmMutate,
}

/// R3-1/R3-2 (SQL half): the merged successor spec passes the strict
/// runtime-2 problem gate BEFORE any fence; malformed merged inputs return
/// the predicate reason (`engine`/`inputs`/`prompt_mode`); an empty or
/// conflicting pin is a bare `bad_request`; and pin normalization plus the
/// plain-read eligibility arms reject cross-cell, runtime-1 and
/// non-sandbox nodes as `ineligible_target`. Every rejection leaves the
/// single leased + checkpointed J0 untouched at epoch 1.
#[test]
#[allow(clippy::too_many_lines)]
fn r3_recover_validates_merged_spec_and_pins_before_fence() {
    let (owner, _schema, mut client) = rj_fixture("rj_r3_spec");
    let sha = "9".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "r3s_a", 90, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r3s_b", 91, "c0", &sha);
    let node_c1 = enroll_agent_sandbox_node_cell(&owner, "r3s_c1", 92, "c1", &sha);
    let node_rt = enroll_agent_sandbox_node_cell(&owner, "r3s_rt", 93, "c0", &sha);
    let node_jail = enroll_agent_sandbox_node_cell(&owner, "r3s_jail", 94, "c0", &sha);

    // One leased + checkpointed unattended J0 on the good c0 node A carries
    // the whole rejection cluster.
    let j0 = "agent-r3s-j0-0000";
    rec2c_seed_unattended(&owner, &node_a, &sha, 2, j0, 1, "r3s-j0").expect("enqueue j0");

    let arms: [R3SpecArm<'_>; 9] = [
        // R3-1: `{"inputs":{}}` merges over the old inputs wholesale; the
        // terminal rewrite leaves an object without an engine -> 'engine'.
        R3SpecArm {
            label: "{no_engine}", // pristine arm token; R2-B human label: no engine
            successor: "agent-r3s-bad-in-01",
            param: None,
            payload: json!({"inputs": {}}),
            expect: R3SpecArmExpect::Problem("engine"),
            mutate: R3SpecArmMutate::None,
        },
        // A non-object merged inputs is caught by the R3 object guard with the
        // explicit 'inputs' reason before the predicate runs.
        R3SpecArm {
            label: "{non_object}", // pristine arm token; R2-B human label: non-object inputs
            successor: "agent-r3s-bad-typ-02",
            param: None,
            payload: json!({"inputs": "not-an-object"}),
            expect: R3SpecArmExpect::Problem("inputs"),
            mutate: R3SpecArmMutate::None,
        },
        // A complete inputs object with an unknown prompt mode reaches the
        // predicate's prompt_mode clause.
        R3SpecArm {
            label: "{bad_mode}", // pristine arm token; R2-B human label: bad prompt mode
            successor: "agent-r3s-bad-mode-03",
            param: None,
            payload: json!({
                "inputs": {
                    "engine": "claude",
                    "terminal": "agent-r3s-bad-mode-03",
                    "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                    "prompt_mode": "bogus",
                }
            }),
            expect: R3SpecArmExpect::Problem("prompt_mode"),
            mutate: R3SpecArmMutate::None,
        },
        // R3-2: an empty string pin inside the recovery spec is a bare
        // bad_request (no problem payload).
        R3SpecArm {
            label: "{empty_pin}", // pristine arm token; R2-B human label: empty spec pin
            successor: "agent-r3s-bad-pin-04",
            param: None,
            payload: json!({
                "target_node_id": "",
                "inputs": r3_valid_inputs("agent-r3s-bad-pin-04"),
            }),
            expect: R3SpecArmExpect::BareBadRequest,
            mutate: R3SpecArmMutate::None,
        },
        // A non-empty explicit parameter disagreeing with the spec pin is a
        // bare bad_request.
        R3SpecArm {
            label: "{mismatch}", // pristine arm token; R2-B human label: pin mismatch
            successor: "agent-r3s-bad-mis-05",
            param: Some(node_a.as_str()),
            payload: json!({
                "target_node_id": node_b.as_str(),
                "inputs": r3_valid_inputs("agent-r3s-bad-mis-05"),
            }),
            expect: R3SpecArmExpect::BareBadRequest,
            mutate: R3SpecArmMutate::None,
        },
        // An empty explicit target parameter is rejected before the row load.
        R3SpecArm {
            label: "{empty_param}", // pristine arm token; R2-B human label: empty target param
            successor: "agent-r3s-bad-ptg-06",
            param: Some(""),
            payload: json!({}),
            expect: R3SpecArmExpect::BareBadRequest,
            mutate: R3SpecArmMutate::None,
        },
        // R3-2 eligibility arms (plain reads, pre-fence): a spec pin naming a
        // cross-cell node is ineligible.
        R3SpecArm {
            label: "{cross_cell}", // pristine arm token; R2-B human label: cross-cell spec pin
            successor: "agent-r3s-xcell-07",
            param: None,
            payload: json!({
                "target_node_id": node_c1.as_str(),
                "inputs": r3_valid_inputs("agent-r3s-xcell-07"),
            }),
            expect: R3SpecArmExpect::Ineligible,
            mutate: R3SpecArmMutate::None,
        },
        // A same-cell node advertising agent-runtime 1 fails the runtime-2 gate.
        R3SpecArm {
            label: "{weak_runtime}", // pristine arm token; R2-B human label: agent-runtime 1
            successor: "agent-r3s-wrt-08",
            param: Some(node_rt.as_str()),
            payload: json!({"inputs": r3_valid_inputs("agent-r3s-wrt-08")}),
            expect: R3SpecArmExpect::Ineligible,
            mutate: R3SpecArmMutate::WeakRuntime,
        },
        // A same-cell node without agent-jail and without the
        // sandbox:namespace label fails the unattended isolation gate.
        R3SpecArm {
            label: "{weak_isolation}", // pristine arm token; R2-B human label: missing agent-jail
            successor: "agent-r3s-wjail-09",
            param: Some(node_jail.as_str()),
            payload: json!({"inputs": r3_valid_inputs("agent-r3s-wjail-09")}),
            expect: R3SpecArmExpect::Ineligible,
            mutate: R3SpecArmMutate::WeakJail,
        },
    ];

    for arm in &arms {
        match arm.mutate {
            R3SpecArmMutate::None => {}
            R3SpecArmMutate::WeakRuntime => {
                let mut weak_rt = agent_spec("r3s_rt");
                weak_rt["versions"]["agent-runtime"] = json!("1");
                client
                    .execute(R2C_NODE_SPEC, &[&weak_rt, &node_rt])
                    .unwrap();
            }
            R3SpecArmMutate::WeakJail => {
                let mut weak_jail = agent_spec("r3s_jail");
                assert!(
                    weak_jail["versions"]
                        .as_object_mut()
                        .unwrap()
                        .remove("agent-jail")
                        .is_some()
                );
                weak_jail["labels"] = json!(["os:linux"]);
                client
                    .execute(R2C_NODE_SPEC, &[&weak_jail, &node_jail])
                    .unwrap();
            }
        }

        let answer =
            rec2c_recover_spec(&owner, j0, arm.successor, arm.param, &arm.payload).unwrap();
        match arm.expect {
            R3SpecArmExpect::Problem(problem) => {
                assert_eq!(answer["ok"], false, "{}: {answer}", arm.label);
                assert_eq!(answer["error"], "bad_request", "{}: {answer}", arm.label);
                assert_eq!(answer["problem"], problem, "{}: {answer}", arm.label);
            }
            R3SpecArmExpect::BareBadRequest => {
                assert_eq!(
                    answer,
                    json!({"ok": false, "error": "bad_request"}),
                    "{}: {answer}",
                    arm.label
                );
            }
            R3SpecArmExpect::Ineligible => {
                assert_eq!(
                    answer["error"], "ineligible_target",
                    "{}: {answer}",
                    arm.label
                );
            }
        }
    }

    // Zero mutation across the whole cluster: J0 is still leased at epoch 1
    // on A and it is the only job row in the schema.
    let j0_now = state(&owner, j0);
    assert_eq!(j0_now.state(), RemoteJobState::Leased);
    assert_eq!(j0_now.lease_epoch, 1);
    assert_eq!(j0_now.progress.node_id(), Some(node_a.as_str()));
    let total = rec2c_job_count(&mut client);
    assert_eq!(total, 1, "all rejection calls wrote no job");
    let recovery_events = recovery_event_count(&mut client);
    assert_eq!(recovery_events, 0);
}

/// Phase 2A (SQL half): a successor carries its predecessor's context
/// pack. A recovery spec that strips `inputs.context_digest` (with the
/// pack among its artifacts, so the runtime-2 predicate itself is happy),
/// or names another pack, is refused `bad_request`/`context_digest`
/// before anything is fenced and with zero mutation: a recovered turn
/// without its task's contract would start blind. The same recovery
/// keeping the pack commits its successor, carrying that very digest.
#[test]
fn a_recovery_that_drops_its_predecessors_context_pack_is_refused() {
    let (owner, _schema, mut client) = rj_fixture("rj_pack_recover");
    let sha = "7".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "rjp_a", 110, "c0", &sha);
    let job = "agent-rjp-packed-001";
    let pack = format!("sha256:{}", "e".repeat(64));
    let other = format!("sha256:{}", "d".repeat(64));
    let artifacts = |digest: &str| {
        json!([{"role": "context_pack", "digest": digest, "size": 2048,
                "url": format!("/node/v1/artifacts/{digest}")}])
    };
    let mut bearing = agent_job(job, None);
    bearing.spec["inputs"]["context_digest"] = json!(pack);
    bearing.spec["artifact_urls"] = artifacts(&pack);
    rec2c_enqueue_agent(&owner, &bearing).expect("a job carrying a pack");
    rec2c_grant_ckpt(&owner, &node_a, &sha, 2, job, 1, "rjp-packed");
    // A complete runtime-2 inputs object for the successor, with or
    // without a pack of its own.
    let inputs = |terminal: &str, digest: Option<&str>| {
        let mut inputs = json!({"engine": "claude", "terminal": terminal,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "oneshot"});
        if let Some(digest) = digest {
            inputs["context_digest"] = json!(digest);
        }
        inputs
    };
    for (label, successor, payload) in [
        (
            "no pack at all",
            "agent-rjp-nopack-001",
            json!({"inputs": inputs("agent-rjp-nopack-001", None), "artifact_urls": []}),
        ),
        (
            "another pack",
            "agent-rjp-other-0001",
            json!({"inputs": inputs("agent-rjp-other-0001", Some(other.as_str())),
                   "artifact_urls": artifacts(&other)}),
        ),
    ] {
        let answer = rec2c_recover_spec(&owner, job, successor, None, &payload)
            .expect("the recovery answers");
        assert_eq!(answer["ok"], false, "{label}: {answer}");
        assert_eq!(answer["error"], "bad_request", "{label}: {answer}");
        assert_eq!(answer["problem"], "context_digest", "{label}: {answer}");
    }
    // Zero mutation: the predecessor is still leased at epoch 1 on A, it
    // is the only job row, and no recovery was recorded.
    let unfenced = state(&owner, job);
    assert_eq!(unfenced.state(), RemoteJobState::Leased);
    assert_eq!(unfenced.lease_epoch, 1);
    assert_eq!(unfenced.progress.node_id(), Some(node_a.as_str()));
    assert_eq!(
        rec2c_job_count(&mut client),
        1,
        "both refusals wrote no successor"
    );
    assert_eq!(recovery_event_count(&mut client), 0);
    // Not vacuous: keeping the pack, the very same recovery commits.
    let kept = "agent-rjp-kept-00001";
    let answer = rec2c_recover_empty(&owner, job, kept, None).expect("the recovery answers");
    assert_eq!(answer["ok"], true, "{answer}");
    let successor = state(&owner, kept);
    assert_eq!(successor.spec["inputs"]["context_digest"], json!(pack));
    assert_eq!(successor.spec["artifact_urls"], artifacts(&pack));
}

/// The remote job task `task` is delivered as now: the end of that
/// delivery's recovery chain (`spawn_task_remote_job`).
fn task_remote_job(client: &mut Client, task: i64) -> Option<String> {
    sql_scalar(
        client,
        "the task's remote job",
        "select spawn_task_remote_job($1)",
        &[&task],
    )
}

/// Whether job `job`'s return stored at `epoch` may still be published for
/// task `task` (`spawn_task_remote_return_current`).
fn return_current(client: &mut Client, task: i64, job: &str, epoch: i64) -> bool {
    sql_scalar(
        client,
        "whether the return may still be published",
        "select spawn_task_remote_return_current($1, $2, $3)",
        &[&task, &job, &epoch],
    )
}

/// Phase 2A (SQL half): a recovery is the same delivery, so the task's
/// remote job is the END of its recovery chain. `spawn_remote_job_recover`
/// cancels the job the delivery named and enqueues its successor, and
/// records nothing of the task: read from the delivery record alone a
/// recovered task would wait forever on a cancelled J0, and the return of
/// the job actually running would be dropped. The chain is walked over the
/// live successors — and over the append-only record a recovery wrote, for
/// a hop swept since — so J0's and J1's returns are past and only J2's is
/// the delivery's, however each hop's ledger row ends.
#[test]
fn a_recovered_delivery_is_current_at_the_end_of_its_chain() {
    let (owner, schema, mut client) = rj_fixture("rj_recover_chain");
    let sha = "5".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "rjc_a", 120, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "rjc_b", 121, "c0", &sha);
    let mission = add_mission(&owner, "a recovered delivery", &json!([])).expect("a mission");
    let task = gate_task(&owner, mission, "the recovered brief").expect("a task");
    let (j0, j1, j2) = (
        "agent-rjc-j0-0001",
        "agent-rjc-j1-0001",
        "agent-rjc-j2-0001",
    );
    let mut delivered = agent_job(j0, None);
    deliver_agent_job(&owner, task, mission, &mut delivered);
    assert_eq!(
        task_remote_job(&mut client, task).as_deref(),
        Some(j0),
        "the delivery's own"
    );

    // Two hops, each granted, checkpointed and recovered. An unpinned
    // recovery excludes its origin, so the second lands on the cell's
    // other node.
    rec2c_grant_ckpt(&owner, &node_a, &sha, 2, j0, 1, "rjc-j0");
    let first = rec2c_recover_empty(&owner, j0, j1, None).expect("the first recovery answers");
    assert_eq!(first["ok"], true, "{first}");
    let one_on = task_remote_job(&mut client, task);
    assert_eq!(one_on.as_deref(), Some(j1), "one hop on");
    rec2c_grant_ckpt(&owner, &node_b, &sha, 2, j1, 2, "rjc-j1");
    let second = rec2c_recover_empty(&owner, j1, j2, None).expect("the second recovery answers");
    assert_eq!(second["ok"], true, "{second}");
    let two_on = task_remote_job(&mut client, task);
    assert_eq!(two_on.as_deref(), Some(j2), "two hops on");

    // Every hop's ledger row says completed at the epoch it ended on, so
    // the only thing that can refuse a predecessor's return is the chain.
    completed_at(&schema, j0, 2);
    completed_at(&schema, j1, 2);
    completed_at(&schema, j2, 1);
    assert!(
        !return_current(&mut client, task, j0, 2),
        "the first hop's return is past"
    );
    assert!(
        !return_current(&mut client, task, j1, 2),
        "the middle hop's return is past"
    );
    assert!(
        return_current(&mut client, task, j2, 1),
        "the last hop's return is this delivery's"
    );

    // And the report of the delivery is taken from that hop only.
    let head = "c".repeat(40);
    assert!(
        !owner
            .task_reported_remote(task, j0, "half the parser", &head)
            .expect("the first hop's report answers"),
        "a predecessor never reports the delivery"
    );
    assert!(
        owner
            .task_reported_remote(task, j2, "done", &head)
            .expect("the last hop's report answers"),
        "the job the delivery is now reports it"
    );

    // A middle hop swept since (`spawn_gc_sweep` keeps no cancelled job
    // forever) is read from the record its recovery wrote, so the chain
    // still ends where it ends.
    rec2c_delete_job(&mut client, j1).expect("the swept hop, its checkpoints with it");
    let swept = task_remote_job(&mut client, task);
    assert_eq!(swept.as_deref(), Some(j2), "over the swept hop");
}

/// A durable checkpoint of `job` written straight into the ledger: what a
/// synthetic chain needs to be recoverable at all, with no node to hold a
/// lease of it.
fn checkpoint_row(client: &mut Client, job: &str) {
    client.execute(SQL_Q073, &[&job]).expect("a checkpoint");
}

/// One `remote_job.recovery_enqueued` record, as `spawn_remote_job_recover`
/// writes it, with `fields` beside the two job ids. Its key names both
/// ids where the writer's names the successor alone: one key records one
/// thing only, and a synthetic chain no writer could have left — two hops
/// into one job — needs both recorded.
fn recovery_record(client: &mut Client, old: &str, new: &str, fields: &Value) {
    client
        .query_one(SQL_Q074, &[&old, &new, fields])
        .expect("a recovery record");
}

/// A live agent-job row `new` of `old`'s task, copied from `old`'s own
/// row, naming `from` as the job it recovered (none: naming none): the
/// ledger's half of a hop, with no recovery to write it.
fn successor_row(client: &mut Client, old: &str, new: &str, from: Option<&str>) {
    let rows = client
        .execute(SQL_Q075, &[&old, &new, &from])
        .expect("a successor row");
    assert_eq!(rows, 1);
}

/// The state task `task` is in now.
fn task_state(client: &mut Client, task: i64) -> String {
    sql_scalar(
        client,
        "the task's state",
        "select state from mission_tasks where id = $1",
        &[&task],
    )
}

/// A task of a mission of its own, delivered to the agent job `job`: the
/// task, with `task.delivered` naming that job.
fn delivered_task(store: &PostgresStore, agent: &str, job: &str) -> i64 {
    let mission = add_mission(store, &format!("a chain of {job}"), &json!([])).expect("a mission");
    let task =
        ephemeral_task(store, mission, agent, &format!("the brief of {job}")).expect("a task");
    let mut queued = agent_job(job, None);
    deliver_agent_job(store, task, mission, &mut queued);
    task
}

/// Phase 2A (SQL half): a recovery chain is bounded at the 64 hops its
/// reader walks. A job 63 recoveries deep is recovered once more — the
/// 64th hop, which the reader still reaches — and the job that makes is
/// refused another: the 65th would be past the walk, so the reader would
/// read the whole chain as no job at all and the task would wait
/// forever. Refused before anything is fenced, with the 64th hop exactly
/// as it was and nothing queued.
#[test]
fn a_recovery_past_the_64_hops_the_reader_walks_is_refused_unfenced() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_depth");
    let root = "agent-rjd-root-0001";
    rec2c_enqueue_agent(&owner, &agent_job(root, None)).expect("the root job");
    // 63 hops behind it, each the recovery of the one before, as the
    // ledger holds them.
    let hops = client.execute(R2C_CHAIN_HOPS, &[&root]).expect("the chain");
    assert_eq!(hops, 63);
    let hop = |n: i32| format!("agent-rjd-hop-{n:04}");
    checkpoint_row(&mut client, &hop(63));
    let within =
        rec2c_recover_empty(&owner, &hop(63), &hop(64), None).expect("the recovery answers");
    assert_eq!(within["ok"], true, "the 64th hop: {within}");
    checkpoint_row(&mut client, &hop(64));
    let past = rec2c_recover_empty(&owner, &hop(64), &hop(65), None).expect("the recovery answers");
    assert_eq!(past["error"], "bad_request", "{past}");
    assert_eq!(past["problem"], "recovery_depth", "{past}");
    // Nothing fenced, nothing queued.
    let kept = state(&owner, &hop(64));
    assert_eq!(kept.state(), RemoteJobState::Queued);
    assert_eq!(kept.lease_epoch, 0);
    assert!(owner.remote_job(&hop(65)).expect("the ledger").is_none());
}

/// Phase 2A (SQL half): a successor's id was never used before. A
/// recovery naming the job it recovers, one naming a job the ledger still
/// holds, and one naming a job some recovery already enqueued — even
/// after the sweep took that job's row, since the record of it stays — is
/// each refused before anything is fenced: a reused id joins two chains,
/// and the reader walking one delivery would walk into another's job.
#[test]
fn a_recovery_naming_a_job_id_already_used_is_refused_unfenced() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_reuse");
    let (first, second) = ("agent-rjr-first-001", "agent-rjr-second-01");
    let other = "agent-rjr-other-001";
    for job in [first, other] {
        rec2c_enqueue_agent(&owner, &agent_job(job, None)).expect("a job");
        checkpoint_row(&mut client, job);
    }
    let made = rec2c_recover_empty(&owner, first, second, None).expect("the recovery answers");
    assert_eq!(made["ok"], true, "{made}");
    // The sweep takes the successor's row; its recovery's record stays,
    // as every record does.
    rec2c_delete_job(&mut client, second).expect("the swept hop");
    let rows = rec2c_job_count(&mut client);
    for (label, old, new, problem) in [
        ("itself", first, first, "recovery_cycle"),
        ("a job the ledger holds", first, other, "job_id_reused"),
        ("a swept hop", first, second, "job_id_reused"),
        ("a hop of another chain", other, second, "job_id_reused"),
    ] {
        let refused = rec2c_recover_empty(&owner, old, new, None).expect("the recovery answers");
        assert_eq!(refused["ok"], false, "{label}: {refused}");
        assert_eq!(refused["error"], "bad_request", "{label}: {refused}");
        assert_eq!(refused["problem"], problem, "{label}: {refused}");
    }
    assert_eq!(
        rec2c_job_count(&mut client),
        rows,
        "every refusal wrote no job"
    );
}

/// Phase 2A (SQL half): a recovery chain the reader cannot trust names no
/// job at all, so its task waits rather than have a fenced job's return
/// published as this delivery's: a hop with two recorded successors to
/// choose between, a chain that comes back on itself, and one longer than
/// the 64 hops it walks. A chain of exactly 64 is walked whole. A record
/// bound to another task, or to an earlier delivery of this one, is not
/// this chain's and is passed over.
#[test]
fn a_recovery_chain_the_reader_cannot_trust_names_no_job() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_untrusted");
    let (amb, amb_job) = ("w_amb", "agent-rjc-amb-0001");
    let ambiguous = delivered_task(&owner, amb, amb_job);
    recovery_record(&mut client, amb_job, "agent-rjc-amb-one1", &json!({}));
    recovery_record(&mut client, amb_job, "agent-rjc-amb-two2", &json!({}));
    assert_eq!(
        task_remote_job(&mut client, ambiguous),
        None,
        "two successors to choose between"
    );
    // Back on itself past the job the delivery named, since the ledger
    // has the last word on a job it still holds: a record naming the
    // live delivery root, which recovered nothing, is passed over, so
    // only a cycle among the hops beyond it is one.
    let cyc_job = "agent-rjc-cyc-0001";
    let (one, two) = ("agent-rjc-cyc-one01", "agent-rjc-cyc-two02");
    let cycled = delivered_task(&owner, "w_cyc", cyc_job);
    recovery_record(&mut client, cyc_job, one, &json!({}));
    recovery_record(&mut client, one, two, &json!({}));
    recovery_record(&mut client, two, one, &json!({}));
    assert_eq!(
        task_remote_job(&mut client, cycled),
        None,
        "a chain back on itself"
    );
    // 64 hops are walked whole; the 65th is one too many for the reader,
    // which then trusts none of the chain.
    let hop = |tag: &str, n: i32| format!("agent-rjc-{tag}-{n:04}");
    for (tag, agent, hops, reaches) in [
        ("deep", "w_deep", 65, None),
        ("long", "w_long", 64, Some(64)),
    ] {
        let task = delivered_task(&owner, agent, &hop(tag, 0));
        for n in 1..=hops {
            recovery_record(&mut client, &hop(tag, n - 1), &hop(tag, n), &json!({}));
        }
        assert_eq!(
            task_remote_job(&mut client, task),
            reaches.map(|n| hop(tag, n)),
            "{tag}"
        );
    }
    // Neither of these records is this delivery's: both are passed over,
    // so the job the delivery named is still its job (and were either
    // taken, the one left would be read as the chain's end instead).
    let own_job = "agent-rjc-own-0001";
    let own = delivered_task(&owner, "w_own", own_job);
    recovery_record(
        &mut client,
        own_job,
        "agent-rjc-own-other",
        &json!({"task_id": ambiguous}),
    );
    recovery_record(
        &mut client,
        own_job,
        "agent-rjc-own-stale",
        &json!({"delivery_event_id": 1}),
    );
    assert_eq!(
        task_remote_job(&mut client, own).as_deref(),
        Some(own_job),
        "neither record is this delivery's"
    );
}

/// Phase 2A (SQL half): a job is recovered once. While the ledger holds
/// the successor the retry is the idempotent dedup; once the sweep takes
/// that row only the record of the recovery is left, and a second one
/// would fork the chain — a fork the reader trusts none of, so the task
/// would wait forever. Refused before anything is fenced, with the job
/// exactly as the first recovery left it and nothing queued.
#[test]
fn a_job_recovered_once_is_never_recovered_again_though_its_successor_was_swept() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_once");
    let (j0, j1, j2) = (
        "agent-rjo-j0-0001",
        "agent-rjo-j1-0001",
        "agent-rjo-j2-0001",
    );
    rec2c_enqueue_agent(&owner, &agent_job(j0, None)).expect("the job");
    checkpoint_row(&mut client, j0);
    let made = rec2c_recover_empty(&owner, j0, j1, None).expect("the recovery answers");
    assert_eq!(made["ok"], true, "{made}");
    // A retry while the successor is there is the dedup, not a refusal.
    let retry = rec2c_recover_empty(&owner, j0, j2, None).expect("the retry answers");
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["dedup"], true, "{retry}");
    assert_eq!(retry["new_job_id"], j1, "{retry}");
    // The sweep takes the successor's row; the record of its recovery
    // stays, as every record does.
    rec2c_delete_job(&mut client, j1).expect("the swept hop");
    let fenced = r2_job_json(&mut client, j0);
    let again = rec2c_recover_empty(&owner, j0, j2, None).expect("the recovery answers");
    assert_eq!(again["ok"], false, "{again}");
    assert_eq!(again["error"], "bad_request", "{again}");
    assert_eq!(again["problem"], "already_recovered", "{again}");
    assert_eq!(
        r2_job_json(&mut client, j0),
        fenced,
        "nothing of the job touched"
    );
    assert!(owner.remote_job(j2).expect("the ledger").is_none());
}

/// Phase 2A (SQL half): a hop's live successor and the hops the log
/// records of it are read as one set. A chain forked between the two —
/// the ledger holding one successor, the log recording another — names no
/// job at all: taking the ledger's would walk one of two chains as though
/// it were the only one, and a fenced job's return would be published as
/// this delivery's.
#[test]
fn a_chain_forked_between_a_live_row_and_a_record_names_no_job() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_forked");
    let j0 = "agent-rjf-j0-0001";
    let (row, recorded) = ("agent-rjf-row-0002", "agent-rjf-rec-0003");
    let task = delivered_task(&owner, "w_fork", j0);
    assert_eq!(
        task_remote_job(&mut client, task).as_deref(),
        Some(j0),
        "the delivery's own"
    );
    successor_row(&mut client, j0, row, Some(j0));
    assert_eq!(
        task_remote_job(&mut client, task).as_deref(),
        Some(row),
        "one hop on, by the row alone"
    );
    recovery_record(&mut client, j0, recorded, &json!({"task_id": task}));
    assert_eq!(
        task_remote_job(&mut client, task),
        None,
        "a row and a record that disagree are a chain nobody can read"
    );
}

/// Phase 2A (SQL half): nothing is queued on a chain the reader trusts
/// none of. A chain written before any of this holds both a hop swept to
/// the log and a live one, which the reader walking forward reads as two
/// successors to choose between and so as no job at all. Walking
/// backward, the live hop sees one predecessor at every step and nothing
/// of the fork ahead of it: recovered, it would be fenced and its
/// successor queued, and the collection would then read that successor's
/// return as nobody's while the task waits on forever. So the recovery
/// asks the reader itself whether this job is the one the delivery is
/// now, and refuses with nothing fenced, nothing queued and nothing
/// recorded when it is not.
#[test]
fn a_recovery_on_a_chain_the_reader_trusts_none_of_queues_nothing() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_forked_recover");
    let (root, swept, live, next) = (
        "agent-rjk-root-0001",
        "agent-rjk-swept-001",
        "agent-rjk-live-0001",
        "agent-rjk-next-0001",
    );
    let task = delivered_task(&owner, "w_forked", root);
    // The fork: one hop only the log holds, one only the ledger does.
    recovery_record(&mut client, root, swept, &json!({"task_id": task}));
    successor_row(&mut client, root, live, Some(root));
    checkpoint_row(&mut client, live);
    assert_eq!(
        task_remote_job(&mut client, task),
        None,
        "two successors to choose between"
    );
    let refused = rec2c_recover_empty(&owner, live, next, None).expect("the recovery answers");
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"], "bad_request", "{refused}");
    assert_eq!(refused["problem"], "recovery_ambiguous", "{refused}");
    let kept = state(&owner, live);
    assert_eq!(kept.state(), RemoteJobState::Queued);
    assert_eq!(kept.lease_epoch, 0);
    assert!(owner.remote_job(next).expect("the ledger").is_none());
    assert_eq!(
        count_sql(&mut client, "count query", SQL_Q076, &[&next]),
        0,
        "nor is anything recorded of it"
    );
    // Not vacuous: the very same recovery of the very same shape of job,
    // on a chain with no fork in it, commits its successor.
    let (whole, hop, after) = (
        "agent-rjk-whole-001",
        "agent-rjk-hop-00001",
        "agent-rjk-after-001",
    );
    let unforked = delivered_task(&owner, "w_whole", whole);
    successor_row(&mut client, whole, hop, Some(whole));
    checkpoint_row(&mut client, hop);
    assert_eq!(
        task_remote_job(&mut client, unforked).as_deref(),
        Some(hop),
        "one hop on, and the reader knows which"
    );
    let made = rec2c_recover_empty(&owner, hop, after, None).expect("the recovery answers");
    assert_eq!(made["ok"], true, "{made}");
    assert_eq!(
        task_remote_job(&mut client, unforked).as_deref(),
        Some(after),
        "two hops on"
    );
}

/// Phase 2A (SQL half): the ledger has the last word on a job it still
/// holds. A recorded hop whose job the ledger holds for this task, as an
/// agent's, but with another predecessor — or with none — is not what the
/// record says it is, and is passed over: the delivery's own job is still
/// its job. The same record, over a job that does name this hop's
/// predecessor, is the chain's hop.
#[test]
fn a_record_whose_live_job_names_another_predecessor_is_not_this_chains_hop() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_disagree");
    for (tag, agent, names) in [
        ("none", "w_none", None),
        ("else", "w_else", Some("agent-rjd-else-0009")),
        ("same", "w_same", Some("agent-rjd-same-0001")),
    ] {
        let j0 = format!("agent-rjd-{tag}-0001");
        let hop = format!("agent-rjd-{tag}-0002");
        let task = delivered_task(&owner, agent, &j0);
        successor_row(&mut client, &j0, &hop, names);
        recovery_record(&mut client, &j0, &hop, &json!({"task_id": task}));
        // Only where the ledger's job names this very predecessor is the
        // record the chain's hop; `same` is that case, and not vacuous.
        let reaches = if names == Some(j0.as_str()) {
            &hop
        } else {
            &j0
        };
        assert_eq!(
            task_remote_job(&mut client, task).as_deref(),
            Some(reaches.as_str()),
            "{tag}"
        );
    }
}

/// Phase 2A (SQL half): a task delivered to a node takes no local report,
/// however its recovery chain reads. The chain reader is fail-closed — a
/// chain forked, back on itself, or longer than it walks reads as no job
/// — and a local report names no job either, so read from the chain alone
/// the two would match and a session here would report work a node may
/// still be doing. The delivery record itself says a node holds it
/// (`spawn_task_is_remote_delivery`), and that is what the fence asks.
#[test]
fn a_delivery_to_a_node_takes_no_local_report_though_its_chain_reads_as_nothing() {
    let (owner, _schema, mut client) = rj_fixture("rj_chain_local");
    let hop = |tag: &str, n: i32| format!("agent-rjl-{tag}-{n:04}");
    let (forked, back) = ([(0, 1), (0, 2)], [(0, 1), (1, 2), (2, 1)]);
    let deep: Vec<(i32, i32)> = (1..=65).map(|n| (n - 1, n)).collect();
    for (tag, agent, chain) in [
        ("amb", "w_amb", &forked[..]),
        ("cyc", "w_cyc", &back[..]),
        ("deep", "w_deep", &deep[..]),
    ] {
        let task = delivered_task(&owner, agent, &hop(tag, 0));
        for &(old, new) in chain {
            recovery_record(
                &mut client,
                &hop(tag, old),
                &hop(tag, new),
                &json!({"task_id": task}),
            );
        }
        assert_eq!(
            task_remote_job(&mut client, task),
            None,
            "{tag}: no job the reader trusts"
        );
        assert!(
            !owner
                .task_reported(task, "local prose")
                .expect("the report answers"),
            "{tag}: a node holds it, so no session here reports it"
        );
        assert_eq!(task_state(&mut client, task), "delivered", "{tag}");
    }
    // Not vacuous: the very same report of a task no node holds lands.
    let mission = add_mission(&owner, "a local report", &json!([])).expect("a mission");
    let local = ephemeral_task(&owner, mission, "w_local", "the local brief").expect("a task");
    owner.task_delivered(local, 1).expect("delivered here");
    assert!(
        owner
            .task_reported(local, "local prose")
            .expect("the report answers")
    );
}

/// R3-3 + R3-2 (SQL half): a 1-strike host fault dead-letters the pinned
/// job JP with the faulting node F in `excluded_nodes` and one strike on F;
/// recovering JP onto the excluded F is refused `ineligible_target` with
/// zero mutation. An unattended JU that faulted once onto F is requeued with
/// F excluded; its recovery onto healthy B commits a canonical cross-host
/// successor (pin B, exclusion [F], valid gate, JU fenced to epoch 3), B
/// grants the successor at epoch 1, and a retry naming the excluded F returns
/// the canonical B successor through the dedup branch.
#[test]
#[allow(clippy::too_many_lines)]
fn r3_recover_excluded_origin_rejected_and_unattended_failover_succeeds() {
    let (owner, _schema, mut client) = rj_fixture("rj_r3_excl");
    let sha = "a".repeat(64);
    let node_f = enroll_agent_sandbox_node_cell(&owner, "r3x_f", 100, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r3x_b", 101, "c0", &sha);

    // (a) Pinned JP on F: granted epoch 1, checkpointed, completed, then a
    // 1-strike host fault with explicit dead-letter next. The fault appends
    // F to excluded_nodes and increments F's strike count to 1.
    let jp = "agent-r3x-jp-0001";
    let mut pinned = agent_job(jp, None);
    pinned.spec["target_node_id"] = json!(node_f);
    rec2c_enqueue_agent(&owner, &pinned).expect("enqueue pinned jp");
    rec2c_grant_ckpt(&owner, &node_f, &sha, 2, jp, 1, "r3x-jp");
    complete(&owner, &node_f, jp, 1);
    assert!(
        matches!(
            rec2c_job_fault(&owner, jp, 1, "host_crash", true, FaultNext::DeadLetter)
                .expect("jp fault"),
            FaultOutcome::Applied {
                next: FaultNext::DeadLetter,
                ..
            }
        ),
        "the strike dead-letter fault on pinned JP must apply"
    );
    let jp_before = state(&owner, jp);
    assert_eq!(jp_before.state(), RemoteJobState::DeadLetter);
    assert_eq!(jp_before.excluded_nodes, vec![node_f.clone()]);
    let strikes_f: i32 = client.query_one(R2C_STRIKES, &[&node_f]).unwrap().get(0);
    assert_eq!(strikes_f, 1);

    // Recover JP onto the excluded F: R3-3 refuses before any fence/write.
    let jp_rec = rec2c_recover_empty(&owner, jp, "agent-r3x-jpr-0001", Some(&node_f)).unwrap();
    assert_eq!(jp_rec["ok"], false, "{jp_rec}");
    assert_eq!(jp_rec["error"], "ineligible_target");
    let jp_after = state(&owner, jp);
    assert_eq!(jp_after.state(), RemoteJobState::DeadLetter);
    assert_eq!(jp_after.lease_epoch, jp_before.lease_epoch);
    assert_eq!(jp_after.excluded_nodes, vec![node_f.clone()]);
    assert!(owner.remote_job("agent-r3x-jpr-0001").unwrap().is_none());

    // (b) Unpinned unattended JU on F: grant epoch 1, checkpoint, complete,
    // then a non-strike fault requeues it with F excluded (epoch 1 -> 2).
    let ju = "agent-r3x-ju-0002";
    rec2c_seed_unattended(&owner, &node_f, &sha, 3, ju, 1, "r3x-ju").expect("enqueue ju");
    complete(&owner, &node_f, ju, 1);
    assert!(
        matches!(
            rec2c_job_fault(&owner, ju, 1, "host_crash", false, FaultNext::Queued)
                .expect("ju fault"),
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }
        ),
        "the non-strike queued fault on JU must apply"
    );
    let ju_requeued = state(&owner, ju);
    assert_eq!(ju_requeued.state(), RemoteJobState::Queued);
    assert_eq!(ju_requeued.lease_epoch, 2);
    assert_eq!(ju_requeued.excluded_nodes, vec![node_f.clone()]);

    // Recover JU onto healthy B with a canonical cross-host plan embedded.
    let ju2 = "agent-r3x-ju2-0003";
    let cross_plan = cross_host_failover_plan(&node_b, "r3x_b", "R3 exclusion failover");
    let rec_ju = rec2c_recover_spec(
        &owner,
        ju,
        ju2,
        Some(&node_b),
        &json!({"recovery_plan": cross_plan.clone()}),
    )
    .unwrap();
    assert_eq!(rec_ju["ok"], true, "{rec_ju}");
    assert_eq!(rec_ju["dedup"], false);
    assert_eq!(rec_ju["new_job_id"], ju2);
    assert_eq!(rec_ju["target_node_id"], node_b);
    assert_eq!(
        rec_ju["recovery_plan"]["kind"],
        "cross_host_checkpoint_failover"
    );
    assert_eq!(rec_ju["recovery_plan"]["target"]["node_id"], node_b);

    let row_ju2 = r2_job_json(&mut client, ju2);
    assert_eq!(row_ju2["spec"]["inputs"]["terminal"], ju2);
    assert_eq!(row_ju2["spec"]["target_node_id"], node_b);
    assert_eq!(row_ju2["spec"]["recovery_plan"], cross_plan);
    assert_eq!(row_ju2["excluded_nodes"], json!([node_f.as_str()]));
    let problem = job_problem(&mut client, ju2);
    assert!(
        problem.is_none(),
        "JU2 must pass the runtime-2 gate: {problem:?}"
    );
    let ju_done = state(&owner, ju);
    assert_eq!(ju_done.state(), RemoteJobState::Cancelled);
    assert_eq!(ju_done.lease_epoch, 3, "queued epoch-2 lease fences to 3");
    let ju2_events = rec2c_event_source_count(&mut client, &format!("remote_job:{ju2}:recovery"));
    assert_eq!(ju2_events, 1);

    // B's next beat wins the pinned JU2 grant at epoch 1.
    assert_r2_grant(&owner, &node_b, &sha, 2, ju2, 1);

    // A retry naming the excluded F hits the dedup branch and returns the
    // canonical JU2/B successor (the p_target=F is never validated).
    let retry = rec2c_recover_empty(&owner, ju, "agent-r3x-ju2-retry", Some(&node_f)).unwrap();
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["dedup"], true);
    assert_eq!(retry["old_job_id"], ju);
    assert_eq!(retry["new_job_id"], ju2);
    assert_eq!(retry["target_node_id"], node_b);
    assert_eq!(
        retry["recovery_plan"]["kind"],
        "cross_host_checkpoint_failover"
    );
    let successor_count = recovery_successor_count(&mut client, ju);
    assert_eq!(successor_count, 1);
    let total = rec2c_job_count(&mut client);
    assert_eq!(
        total, 3,
        "JP, JU and JU2 only; every rejected/retry id wrote none"
    );
}

/// R3-5 (SQL half): the dedup answer carries the FIRST successor's
/// canonical pin and embedded plan even when the retry names a different
/// target; the partial unique index keeps exactly one successor row.
#[test]
fn r3_recover_dedup_returns_canonical_target_and_plan() {
    let (owner, _schema, mut client) = rj_fixture("rj_r3_dedup");
    let sha = "7".repeat(64);
    let node_a = enroll_agent_sandbox_node_cell(&owner, "r3d_a", 110, "c0", &sha);
    let node_b = enroll_agent_sandbox_node_cell(&owner, "r3d_b", 111, "c0", &sha);

    let jd = "agent-r3d-jd-0001";
    rec2c_seed_unattended(&owner, &node_a, &sha, 2, jd, 1, "r3d-jd").expect("enqueue jd");

    // First recovery JD -> JD2 pinned to B with the canonical plan embedded.
    let jd2 = "agent-r3d-jd2-0002";
    let canonical_plan = cross_host_failover_plan(&node_b, "r3d_b", "canonical R3 dedup plan");
    let rec1 = rec2c_recover_spec(
        &owner,
        jd,
        jd2,
        Some(&node_b),
        &json!({"recovery_plan": canonical_plan.clone()}),
    )
    .unwrap();
    assert_eq!(rec1["ok"], true, "{rec1}");
    assert_eq!(rec1["dedup"], false);
    assert_eq!(rec1["new_job_id"], jd2);
    assert_eq!(rec1["target_node_id"], node_b);
    assert_eq!(
        rec1["recovery_plan"]["kind"],
        "cross_host_checkpoint_failover"
    );
    assert_eq!(rec1["recovery_plan"]["target"]["node_id"], node_b);
    let row2 = r2_job_json(&mut client, jd2);
    assert_eq!(row2["spec"]["recovery_plan"], canonical_plan);
    assert_eq!(state(&owner, jd).state(), RemoteJobState::Cancelled);
    assert_eq!(state(&owner, jd).lease_epoch, 2);

    // Retry with a DIFFERENT target parameter (A): the dedup branch returns
    // the canonical JD2/B row and its plan, and writes nothing.
    let retry = rec2c_recover_empty(&owner, jd, "agent-r3d-jd-retry", Some(&node_a)).unwrap();
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["dedup"], true);
    assert_eq!(retry["old_job_id"], jd);
    assert_eq!(retry["new_job_id"], jd2);
    assert_eq!(retry["target_node_id"], node_b);
    assert_eq!(retry["recovery_plan"], canonical_plan);
    let successor_count = recovery_successor_count(&mut client, jd);
    assert_eq!(successor_count, 1);
    let total = rec2c_job_count(&mut client);
    assert_eq!(total, 2, "JD and JD2 only");
}

// ── PR#400 R4 author round: R4-3 unpinned attended self-exclusion and
// R4-4 known-lost node gates (2026-12-02) ────────────────────────────────

/// R4-3 SQL half: an UNPINNED attended recovery (`p_target_node_id = NULL`)
/// on the healthy operator named by `attended_on` resolves that node by name
/// BEFORE the exclusion set is computed, does NOT append the operator's own
/// origin to `excluded_nodes`, and commits the successor with no pin. An
/// explicit pin naming the same operator takes the identical path. A
/// fault-excluded attended operator (its node id already in
/// `excluded_nodes`) is rejected `ineligible_target` by both the unpinned
/// attended gate and the explicit-pin gate with ZERO mutation.
#[test]
fn r4_3_unpinned_attended_recovery_does_not_self_exclude() {
    let (owner, _schema, mut client) = rj_fixture("rj_r43_unpinned_att");
    let sha = "e".repeat(64);
    // Three independent operator nodes, one per scenario: an unpinned
    // attended successor stays queued on its operator and a later beat on the
    // same node would grant it alongside the next scenario's job.
    let op_ok = enroll_agent_sandbox_node_cell(&owner, "r43_ok", 120, "c0", &sha);
    let op_pin = enroll_agent_sandbox_node_cell(&owner, "r43_pin", 122, "c0", &sha);
    let op_fault = enroll_agent_sandbox_node_cell(&owner, "r43_fault", 123, "c0", &sha);

    // Scenario A: a healthy attended operator with an UNPINNED recovery.
    // The R4-3 fix resolves `r43_ok` by name before the exclusion set is
    // computed and must NOT append the operator's own origin.
    let j1 = "agent-r43-att-0001";
    seed_attended_granted(&owner, &op_ok, "r43_ok", &sha, j1, 1, "r43-j1")
        .expect("enqueue attended j1");

    let j2 = "agent-r43-att-0002";
    let rec = owner.remote_job_recover(j1, j2, None, &json!({})).unwrap();
    assert_eq!(rec["ok"], true, "{rec}");
    assert_eq!(rec["dedup"], false);
    assert!(
        rec["target_node_id"].is_null(),
        "unpinned answer carries a null target: {rec}"
    );
    let row2 = r2_job_json(&mut client, j2);
    assert_eq!(row2["attended_on"], "r43_ok");
    assert_eq!(row2["cell_id"], "c0");
    assert!(
        row2["spec"].get("target_node_id").is_none(),
        "an unpinned successor carries no target pin: {row2}"
    );
    assert_eq!(
        row2["excluded_nodes"],
        json!([]),
        "the healthy operator's own origin must not be self-excluded"
    );
    let problem = job_problem(&mut client, j2);
    assert!(
        problem.is_none(),
        "recovered attended job must be valid: {problem:?}"
    );
    assert_eq!(state(&owner, j1).state(), RemoteJobState::Cancelled);
    assert_eq!(state(&owner, j1).lease_epoch, 2);

    // Scenario B: an explicit pin naming the healthy operator takes the
    // identical success path with no self-exclusion.
    let j3 = "agent-r43-pin-0003";
    seed_attended_granted(&owner, &op_pin, "r43_pin", &sha, j3, 1, "r43-j3")
        .expect("enqueue attended j3");
    let j4 = "agent-r43-pin-0004";
    let rec4 = rec2c_recover_empty(&owner, j3, j4, Some(&op_pin)).unwrap();
    assert_eq!(rec4["ok"], true, "{rec4}");
    assert_eq!(rec4["target_node_id"], op_pin);
    let row4 = r2_job_json(&mut client, j4);
    assert_eq!(row4["spec"]["target_node_id"], op_pin);
    assert_eq!(row4["excluded_nodes"], json!([]));
    assert_eq!(state(&owner, j3).state(), RemoteJobState::Cancelled);
    assert_eq!(state(&owner, j3).lease_epoch, 2);

    // Scenario C: a fault-excluded attended operator — the job's exclusion
    // set already names the operator node (a prior host fault appended it).
    // Both the unpinned attended gate (`node_id = any(excluded)`) and the
    // explicit pin gate (`effective_target = any(excluded)`) reject with
    // ineligible_target and ZERO mutation.
    let j5 = "agent-r43-fault-0005";
    seed_attended_granted(&owner, &op_fault, "r43_fault", &sha, j5, 1, "r43-j5")
        .expect("enqueue attended j5");
    assert_eq!(
        client.execute(R2C_EXCLUDED_ONE, &[&op_fault, &j5]).unwrap(),
        1
    );

    let unpinned = rec2c_recover_empty(&owner, j5, "agent-r43-fault-0006", None).unwrap();
    assert_eq!(unpinned["error"], "ineligible_target", "{unpinned}");
    let pinned = rec2c_recover_empty(&owner, j5, "agent-r43-fault-0007", Some(&op_fault)).unwrap();
    assert_eq!(pinned["error"], "ineligible_target", "{pinned}");

    // Zero mutation: the old job stays leased at epoch 1 on the operator;
    // neither proposed successor exists; no recovery event was written.
    let row5 = r2_job_json(&mut client, j5);
    assert_eq!(row5["state"], "leased");
    assert_eq!(row5["lease_epoch"], 1);
    assert_eq!(row5["node_id"], op_fault);
    assert!(owner.remote_job("agent-r43-fault-0006").unwrap().is_none());
    assert!(owner.remote_job("agent-r43-fault-0007").unwrap().is_none());
    let rejected_events =
        rec2c_event_like_count(&mut client, "remote_job:agent-r43-fault-000%:recovery");
    assert_eq!(rejected_events, 0);
}

/// R4-4 SQL half: a node whose row still says `status = 'active'` but with
/// `lost_recorded = true` is known-lost. A pinned recovery onto it and an
/// unpinned ATTENDED recovery bound to its operator name both return
/// `ineligible_target` through the R4-4 `or v_target.lost_recorded` gates,
/// with ZERO mutation: both old jobs stay leased at epoch 1 on the lost
/// node, no proposed successor row exists and no recovery event is emitted.
#[test]
fn r4_4_lost_node_rejected_pinned_and_unpinned_attended_zero_mutation() {
    let (owner, _schema, mut client) = rj_fixture("rj_r44_lost");
    let sha = "f".repeat(64);
    let lost = enroll_agent_sandbox_node_cell(&owner, "r44_lost", 121, "c0", &sha);

    // Seed BOTH jobs while the node is healthy: one unattended (for the
    // pinned gate) and one attended on the operator name `r44_lost` (for the
    // unpinned attended gate). A single ready beat grants both (one slot
    // each); the beat's empty lease list is the grant beat itself.
    let j_un = "agent-r44-unatt-01";
    rec2c_enqueue_agent(&owner, &agent_job(j_un, None)).expect("enqueue unattended j_un");
    let j_att = "agent-r44-attend-02";
    rec2c_enqueue_agent(&owner, &agent_job(j_att, Some("r44_lost")))
        .expect("enqueue attended j_att");
    let grants_now = grants(&r2_idle_beat(&owner, &lost, &sha, 2));
    assert_eq!(
        grants_now,
        vec![(j_un.to_string(), 1), (j_att.to_string(), 1)],
        "the beat grants both queued jobs to the named node"
    );
    r2_checkpoint(&owner, &lost, j_un, 1, 1, "r44-un");
    r2_checkpoint(&owner, &lost, j_att, 1, 1, "r44-att");

    // The loss sweep records the marker while the status row is still active.
    assert_eq!(client.execute(R2C_LOST_RECORDED, &[&lost]).unwrap(), 1);
    let status: String = client.query_one(R2C_NODE_STATUS, &[&lost]).unwrap().get(0);
    assert_eq!(status, "active", "the fixture keeps status='active'");
    let lost_flag: bool = client.query_one(R2C_NODE_LOST, &[&lost]).unwrap().get(0);
    assert!(lost_flag);

    // Pinned recovery of the unattended job onto the lost node -> rejected.
    let pinned_un = rec2c_recover_empty(&owner, j_un, "agent-r44-unatt-03", Some(&lost)).unwrap();
    assert_eq!(pinned_un["error"], "ineligible_target", "{pinned_un}");

    // Unpinned attended recovery of the attended job (resolves r44_lost by
    // name) -> the attended R4-4 gate rejects the lost node.
    let unpinned_att = rec2c_recover_empty(&owner, j_att, "agent-r44-attend-04", None).unwrap();
    assert_eq!(unpinned_att["error"], "ineligible_target", "{unpinned_att}");

    // Explicit pin of the attended job onto the same lost node -> rejected too.
    let pinned_att =
        rec2c_recover_empty(&owner, j_att, "agent-r44-attend-05", Some(&lost)).unwrap();
    assert_eq!(pinned_att["error"], "ineligible_target", "{pinned_att}");

    // Zero mutation on both old jobs.
    let row_un = r2_job_json(&mut client, j_un);
    assert_eq!(row_un["state"], "leased");
    assert_eq!(row_un["lease_epoch"], 1);
    assert_eq!(row_un["node_id"], lost);
    let row_att = r2_job_json(&mut client, j_att);
    assert_eq!(row_att["state"], "leased");
    assert_eq!(row_att["lease_epoch"], 1);
    assert_eq!(row_att["node_id"], lost);
    for proposed in [
        "agent-r44-unatt-03",
        "agent-r44-attend-04",
        "agent-r44-attend-05",
    ] {
        assert!(
            owner.remote_job(proposed).unwrap().is_none(),
            "rejected recovery must not insert {proposed}"
        );
    }
    let rejected_events = rec2c_event_like_count(&mut client, "remote_job:agent-r44-%:recovery");
    assert_eq!(rejected_events, 0);
}
// ── PR#400 R5/R6: the never-fence-a-renewed-lease guard and the
// post-lock clock refresh race (2026-12-02) ───────────────────────────────

/// Count successor rows whose spec records `recovered_from_job_id = job`.
/// The R5-1 and R6-1 tests each carried an identical closure for this query;
/// the shared helper issues the same SQL with the same `$1` parameter.
fn recovery_successor_count(client: &mut Client, job: &str) -> i64 {
    count_sql(client, "count query", SQL_Q077, &[&job])
}

/// Count recovery events across the schema (`remote_job:*:recovery`). The
/// R5-1 and R6-1 tests each carried an identical closure for this query.
fn recovery_event_count(client: &mut Client) -> i64 {
    count_sql(client, "count query", SQL_Q078, &[])
}

/// R5-1 (PR#400) SQL pin for the never-fence-a-renewed-lease guard.
///
/// `require_lease_expired: true` against a job whose lease is still live on
/// the ledger clock and matches the latest checkpoint's node/epoch returns
/// `lease_still_live` with the exact identity triple and performs ZERO
/// mutation (the old row's lease columns are unchanged, no successor, no
/// recovery event, and the control flag never reaches a spec). A non-boolean
/// flag is `bad_request` before the job row is locked and writes nothing.
/// Once the lease is expired the same opt-in call proceeds and fences
/// (epoch advances to 2, successor inserted with the flag stripped).
#[test]
fn r5_1_require_lease_expired_guard() {
    let (owner, _schema, mut client) = rj_fixture("rj_r51_lease_guard");
    let sha = "d".repeat(64);
    let node = enroll_agent_sandbox_node_cell(&owner, "r51_origin", 121, "c0", &sha);

    // An attended c0 job granted epoch 1 on the origin, with a checkpoint at
    // turn 3 carrying the same node/epoch.
    let job = "agent-r51-j1-0001";
    seed_attended_granted(&owner, &node, "r51_origin", &sha, job, 3, "r51-j1")
        .expect("enqueue attended j1");

    let before = r2_job_json(&mut client, job);
    assert_eq!(before["state"], "leased");
    assert_eq!(before["lease_epoch"], 1);
    assert_eq!(before["node_id"], node);
    let lease_expires_before = before["lease_expires_ms"].clone();
    assert!(
        lease_expires_before.as_i64().is_some_and(|ms| ms > 0),
        "the grant set a live lease expiry: {before}"
    );

    // (a) Live matching lease + opt-in -> lease_still_live with the exact
    // node/epoch/turn echo.
    let live = recover_expired(&owner, job, "agent-r51-j2-0002", Some(&node)).unwrap();
    assert_eq!(live["ok"], false, "{live}");
    assert_eq!(live["error"], "lease_still_live");
    assert_eq!(live["node_id"], node);
    assert_eq!(live["lease_epoch"], 1);
    assert_eq!(live["turn_seq"], 3);

    // Zero mutation/fencing/successors/events; the flag is not persisted.
    let after_live = r2_job_json(&mut client, job);
    assert_eq!(after_live["state"], "leased");
    assert_eq!(after_live["lease_epoch"], 1);
    assert_eq!(after_live["node_id"], node);
    assert_eq!(after_live["lease_expires_ms"], lease_expires_before);
    assert!(after_live["spec"].get("require_lease_expired").is_none());
    assert!(owner.remote_job("agent-r51-j2-0002").unwrap().is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 0);
    assert_eq!(recovery_event_count(&mut client), 0);

    // (b) A string flag is bad_request before any mutation.
    let bad_flag = rec2c_recover_spec(
        &owner,
        job,
        "agent-r51-j3-0003",
        Some(&node),
        &json!({"require_lease_expired": "yes"}),
    )
    .unwrap();
    assert_eq!(bad_flag, json!({"ok": false, "error": "bad_request"}));
    let after_bad = r2_job_json(&mut client, job);
    assert_eq!(after_bad["state"], "leased");
    assert_eq!(after_bad["lease_epoch"], 1);
    assert_eq!(after_bad["lease_expires_ms"], lease_expires_before);
    assert!(owner.remote_job("agent-r51-j3-0003").unwrap().is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 0);

    // A numeric flag is likewise rejected (the accepted types are null and
    // boolean only).
    let bad_number = rec2c_recover_spec(
        &owner,
        job,
        "agent-r51-j3b-003b",
        Some(&node),
        &json!({"require_lease_expired": 1}),
    )
    .unwrap();
    assert_eq!(bad_number, json!({"ok": false, "error": "bad_request"}));
    assert!(owner.remote_job("agent-r51-j3b-003b").unwrap().is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 0);

    // (c) Once the lease is expired on the ledger clock, the SAME opt-in
    // call proceeds: the fence advances the epoch to 2 and the successor is
    // inserted with the control flag stripped from its spec.
    assert_eq!(
        client.execute(R2C_LEASE_AGE, &[&job, &60000i64]).unwrap(),
        1
    );
    let fenced = recover_expired(&owner, job, "agent-r51-j4-0004", Some(&node)).unwrap();
    assert_eq!(fenced["ok"], true, "{fenced}");
    assert_eq!(fenced["dedup"], false);
    assert_eq!(fenced["fenced_epoch"], 2);
    assert_eq!(fenced["new_job_id"], "agent-r51-j4-0004");

    let old_after = r2_job_json(&mut client, job);
    assert_eq!(old_after["state"], "cancelled");
    assert_eq!(old_after["lease_epoch"], 2);
    assert!(old_after["node_id"].is_null());
    assert!(old_after["lease_expires_ms"].is_null());

    let succ = r2_job_json(&mut client, "agent-r51-j4-0004");
    assert_eq!(succ["spec"]["recovered_from_job_id"], job);
    assert!(succ["spec"].get("require_lease_expired").is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 1);
    assert_eq!(recovery_event_count(&mut client), 1);
}

/// R6-1A (PR#400 R6 P1/P2): `spawn_remote_job_recover` re-samples
/// `spawn_now_ms()` ONLY AFTER acquiring the `FOR UPDATE` job row lock. A call
/// that blocks behind a transaction holding the row while the lease's short
/// remaining lifetime elapses must judge expiry against the post-wait clock:
/// with `require_lease_expired` it then fences (epoch advances to 2 and the
/// successor is inserted) instead of falsely answering `lease_still_live`
/// from the function-entry clock sampled before the lock wait. The
/// `lease_still_live` echo also carries `native_session_id` from the SAME
/// locked latest checkpoint row (`v_ckpt`), including a newer turn-2
/// checkpoint with a different native id.
#[test]
#[allow(clippy::too_many_lines)]
fn r6_1_require_lease_expired_refreshes_clock_after_lock_wait() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (owner, schema, mut client) = rj_fixture("rj_r61_clock_wait");
    let sha = "e".repeat(64);
    let node = enroll_agent_sandbox_node_cell(&owner, "r61_origin", 122, "c0", &sha);

    // An attended c0 job granted epoch 1 on the origin, with a turn-1
    // checkpoint carrying its engine-native session id.
    let job = "agent-r61-j1-0001";
    seed_attended_granted(&owner, &node, "r61_origin", &sha, job, 1, "r61-j1")
        .expect("enqueue attended j1");
    assert_eq!(client.execute(R2C_R61_NATIVE_ONE, &[&job]).unwrap(), 1);

    // (a) Live matching lease + opt-in -> `lease_still_live` echoing turn 1
    // AND the native session id of the same locked checkpoint row.
    let live1 = recover_expired(&owner, job, "agent-r61-live-0002", Some(&node)).unwrap();
    assert_eq!(live1["ok"], false, "{live1}");
    assert_eq!(live1["error"], "lease_still_live");
    assert_eq!(live1["node_id"], node);
    assert_eq!(live1["lease_epoch"], 1);
    assert_eq!(live1["turn_seq"], 1);
    assert_eq!(live1["native_session_id"], "nat-r61-live-1");
    assert!(owner.remote_job("agent-r61-live-0002").unwrap().is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 0);
    assert_eq!(recovery_event_count(&mut client), 0);

    // (b) A newer committed checkpoint at turn 2 with a different native id is
    // the row the guard echoes (latest ordering: recorded desc, epoch desc,
    // turn desc). Both fields must come from that one row.
    let digest_a = format!("sha256:{}", "f".repeat(64));
    let digest_b = format!("sha256:{}", "0".repeat(64));
    assert_eq!(
        client
            .execute(R2C_R61_LIVE2, &[&job, &node, &digest_a, &digest_b])
            .unwrap(),
        1
    );
    let live2 = recover_expired(&owner, job, "agent-r61-live-0003", Some(&node)).unwrap();
    assert_eq!(live2["ok"], false, "{live2}");
    assert_eq!(live2["error"], "lease_still_live");
    assert_eq!(live2["lease_epoch"], 1);
    assert_eq!(live2["turn_seq"], 2);
    assert_eq!(live2["native_session_id"], "nat-r61-live-2");
    assert!(owner.remote_job("agent-r61-live-0003").unwrap().is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 0);
    assert_eq!(recovery_event_count(&mut client), 0);

    // (c) The R6-1A clock-refresh race. Tx1 acquires FOR UPDATE on the job and
    // sets a ~150 ms-future expiry, then keeps the transaction open until
    // that expiry has genuinely elapsed on the volatile ledger clock before
    // committing. Tx2's opt-in recover starts (and samples `v_now` at
    // function entry) BEFORE the wait, then blocks on the row lock; the
    // watcher proves the block is the transactionid wait. After tx1 commits,
    // the post-lock `v_now := spawn_now_ms()` re-sample sees the expiry past
    // and the call must fence + create the successor — never return
    // `lease_still_live` on the stale pre-wait clock.
    let wait_successor = "agent-r61-r6wait-0004";
    let schema_name = schema.name().to_string();
    let schema_url = schema.url().to_string();
    // Tx2 inputs live in the test frame so the scoped `move` closure owns
    // them (scoped spawn requires the closure captures to outlive the spawn).
    let tx2_owner = &owner;
    let tx2_job = job.to_string();
    let tx2_successor = wait_successor.to_string();
    let tx2_node = node.clone();

    let outcome = std::thread::scope(|scope| {
        let (locked_tx, locked_rx) = mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let (pid_tx, pid_rx) = mpsc::channel::<i32>();

        // Tx1: the lock-holding transaction that ages the short lease out.
        let tx1_job = job.to_string();
        let tx1_schema = schema_name.clone();
        let tx1_url = schema_url.clone();
        let tx1 = scope.spawn(move || {
            let mut tx1_client = Client::connect(&tx1_url, postgres::NoTls).expect("tx1 connect");
            tx1_client
                .batch_execute(&format!("set search_path to {tx1_schema}"))
                .expect("tx1 search_path");
            let tx1_pid: i32 = tx1_client.query_one(R2C_PID, &[]).expect("tx1 pid").get(0);
            pid_tx.send(tx1_pid).expect("pid signal");
            tx1_client.batch_execute("begin").expect("tx1 begin");
            assert_eq!(
                tx1_client
                    .execute(R2C_TX1_LOCK, &[&tx1_job])
                    .expect("tx1 row lock"),
                1
            );
            assert_eq!(
                tx1_client
                    .execute(R2C_TX1_EXPIRE, &[&tx1_job])
                    .expect("tx1 short-expiry update"),
                1
            );
            locked_tx.send(()).expect("locked signal");
            proceed_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("proceed signal");
            // Wait until the 150 ms window has elapsed on the ledger clock;
            // the row value read here is this transaction's own uncommitted
            // write, while `spawn_now_ms()` is volatile clock time.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let elapsed: bool = tx1_client
                    .query_one(R2C_EXPIRY_POLL, &[&tx1_job])
                    .expect("expiry poll")
                    .get(0);
                if elapsed || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            tx1_client.batch_execute("commit").expect("tx1 commit");
        });

        locked_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("tx1 locked signal");
        let tx1_pid = pid_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("tx1 pid signal");

        // Tx2: the opt-in recover through the real store; its SQL call blocks
        // inside `spawn_remote_job_recover` on tx1's row lock.
        let tx2 = scope
            .spawn(move || recover_expired(tx2_owner, &tx2_job, &tx2_successor, Some(&tx2_node)));

        // Deterministically observe tx2 waiting on tx1's transactionid
        // (an ungranted transactionid lock joined to tx1's granted xid lock;
        // this wait has no relation entry under PG16).
        let mut watcher = admin(&schema);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut saw_wait = false;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            let waiting: i64 = watcher
                .query_one(R2C_WAITING_LOCKS, &[&tx1_pid])
                .expect("lock poll")
                .get(0);
            if waiting > 0 {
                saw_wait = true;
                break;
            }
        }
        assert!(
            saw_wait,
            "tx2 spawn_remote_job_recover blocked on tx1's row/transactionid lock"
        );

        // Let tx1 age the lease out and commit; tx2's post-lock clock then
        // sees the expiry and fences.
        proceed_tx.send(()).expect("proceed send");
        let tx2_result = tx2.join().expect("tx2 thread join");
        tx1.join().expect("tx1 thread join");
        tx2_result
    })
    .expect("tx2 recover call must not return a transport error");

    assert_eq!(
        outcome["ok"], true,
        "expected the expired lease to fence: {outcome}"
    );
    assert!(outcome["error"].is_null(), "unexpected error: {outcome}");
    assert_eq!(outcome["fenced_epoch"], 2);
    assert_eq!(outcome["new_job_id"], wait_successor);
    // The fence embeds the latest locked checkpoint (turn 2 / nat-2).
    assert_eq!(outcome["checkpoint"]["turn_seq"], 2);
    assert_eq!(outcome["checkpoint"]["native_session_id"], "nat-r61-live-2");

    let old_after = r2_job_json(&mut client, job);
    assert_eq!(old_after["state"], "cancelled");
    assert_eq!(old_after["lease_epoch"], 2);
    assert!(old_after["node_id"].is_null());
    assert!(old_after["lease_expires_ms"].is_null());

    let succ = r2_job_json(&mut client, wait_successor);
    assert_eq!(succ["spec"]["recovered_from_job_id"], job);
    assert!(succ["spec"].get("require_lease_expired").is_none());
    assert_eq!(recovery_successor_count(&mut client, job), 1);
    assert_eq!(recovery_event_count(&mut client), 1);
}
/// The enrollment spec for a platform-label worker: the stock default worker
/// shape (`v`/`name`/`cell_id` `c0`) carrying explicit `labels` and `holds`.
fn label_worker_spec(name: &str, labels: &Value, holds: &Value) -> Value {
    json!({"v": 1, "name": name, "cell_id": "c0",
           "labels": labels, "holds": holds})
}

/// Enroll a platform-label worker with [`label_worker_spec`] and the seed key;
/// returns its node id. The placement workers and the registry worker differ
/// only in name/seed/labels/holds, so every enrollment site shares this.
fn enroll_label_worker(
    store: &PostgresStore,
    name: &str,
    seed: u8,
    labels: &Value,
    holds: &Value,
) -> String {
    enroll_with(store, name, seed, &label_worker_spec(name, labels, holds))
}

/// R3 P1 #3, SQL half: `spawn_node_effective_holds` normalizes the default
/// spawn-node `labels` into the `os`/`arch` hold grammar, lets explicit
/// `holds` keys win, and fails closed (key omitted) on missing or conflicting
/// label families. This matrix is the exact counterpart of the Rust unit
/// matrix in `spawn_core::node_proto::spec::tests`; the two must stay in
/// lockstep.
#[test]
fn effective_holds_derives_platform_from_labels_fail_closed() {
    let (_store, _schema, mut client) = rj_fixture("rj_r3_effective_holds_sql");
    let cases: Vec<(Value, Value)> = vec![
        (
            json!({"labels": ["linux", "x86_64"],
                   "holds": {"pg": "17", "toolchain": "1.95"}}),
            json!({"os": "linux", "arch": "x86_64", "pg": "17", "toolchain": "1.95"}),
        ),
        (
            json!({"labels": ["linux", "amd64"], "holds": {}}),
            json!({"os": "linux", "arch": "x86_64"}),
        ),
        (
            json!({"labels": ["linux", "aarch64"], "holds": {}}),
            json!({"os": "linux", "arch": "aarch64"}),
        ),
        (
            json!({"labels": ["linux", "arm64"], "holds": {}}),
            json!({"os": "linux", "arch": "aarch64"}),
        ),
        (
            json!({"labels": ["darwin", "aarch64"], "holds": {}}),
            json!({"os": "macos", "arch": "aarch64"}),
        ),
        (
            json!({"labels": ["macos", "arm64"], "holds": {}}),
            json!({"os": "macos", "arch": "aarch64"}),
        ),
        // Both arch families labeled: arch conflict fails closed.
        (
            json!({"labels": ["macos", "arm64", "amd64"], "holds": {}}),
            json!({"os": "macos"}),
        ),
        // Both arch families on linux: os survives, arch omitted.
        (
            json!({"labels": ["linux", "x86_64", "aarch64"], "holds": {}}),
            json!({"os": "linux"}),
        ),
        // Both OS families: os omitted; the coherent arch survives.
        (
            json!({"labels": ["linux", "darwin", "x86_64"], "holds": {}}),
            json!({"arch": "x86_64"}),
        ),
        // No platform labels: environment holds pass through untouched.
        (
            json!({"labels": [], "holds": {"registry": "r1"}}),
            json!({"registry": "r1"}),
        ),
        // No labels key at all.
        (json!({"holds": {"pg": "16"}}), json!({"pg": "16"})),
        // Explicit platform holds win even when labels say otherwise, and
        // explicit values are never rewritten/canonicalized.
        (
            json!({"labels": ["linux", "x86_64"],
                   "holds": {"os": "windows", "arch": "arm64"}}),
            json!({"os": "windows", "arch": "arm64"}),
        ),
        // A non-array labels value is treated as no labels.
        (json!({"labels": "linux", "holds": {}}), json!({})),
    ];
    for (spec, want) in &cases {
        let got: Value = client
            .query_one("select spawn_node_effective_holds($1::jsonb)", &[spec])
            .expect("spawn_node_effective_holds")
            .get(0);
        assert_eq!(&got, want, "effective_holds({spec})");
    }
}

/// R3 P1 #3, placement half: the stock default worker publishes platform only
/// in `labels`. A coherent `linux/x86_64` label worker leases an os/arch
/// constrained gate job; an aarch64 worker, a conflicted-label worker and a
/// label-less worker are dropped by `spawn_node_admits` before the gw beat's
/// `limit 32` candidate cut, so they get neither grants nor a need_sync
/// (the static platform keys must never reach the syncer).
#[test]
fn label_only_workers_lease_platform_jobs_and_exclude_incompatible() {
    let (store, _schema) = store("rj_r3_label_placement");
    let job_id = "gate-r3-x86-0001";
    store
        .remote_job_enqueue(&job(
            job_id,
            &[("os", "linux"), ("arch", "x86_64")],
            &[("gate_sandbox", 1), ("tmpfs_mb", 20480)],
        ))
        .expect("enqueue the platform-constrained gate job");

    let px86 = enroll_label_worker(
        &store,
        "px86",
        31,
        &json!(["linux", "x86_64"]),
        &json!({"pg": "17", "toolchain": "1.95.0"}),
    );
    let parm = enroll_label_worker(
        &store,
        "parm",
        32,
        &json!(["linux", "aarch64"]),
        &json!({"pg": "17"}),
    );
    let pbad = enroll_label_worker(
        &store,
        "pbad",
        33,
        &json!(["linux", "x86_64", "aarch64"]),
        &json!({}),
    );
    let pnone = enroll_label_worker(&store, "pnone", 34, &json!([]), &json!({}));

    let body = beat(&[], &[], 4, 262_144);
    for node in [&parm, &pbad, &pnone] {
        let answer = beat_once(&store, node, &boot(1), 1, &body);
        assert_eq!(grants(&answer), [], "{node} must not lease the x86 job");
        assert_eq!(
            answer["need_sync"],
            json!({}),
            "{node} must not receive os/arch sync asks: {answer}"
        );
    }

    let answer = beat_once(&store, &px86, &boot(1), 1, &body);
    assert_eq!(
        grants(&answer),
        vec![(job_id.to_string(), 1)],
        "the coherent label worker leases: {answer}"
    );
    assert_eq!(answer["need_sync"], json!({}), "{answer}");

    // The lease row is bound to px86 at epoch 1.
    let row = store
        .remote_job(job_id)
        .expect("fetch the job")
        .expect("the job exists");
    assert_eq!(row.state(), RemoteJobState::Leased);
    assert_eq!(row.node_id(), Some(px86.as_str()));
    assert_eq!(row.lease_epoch, 1);
}

/// R3 P1 #3, need_sync stripping + spec update half: a label-matching worker
/// missing a syncable hold (`registry`) is not leased and receives exactly
/// `{"registry":"r1"}` — os/arch are stripped from the sync set. After the
/// owner registers the completed spec under a new SHA and the node's next beat
/// carries that SHA, the job leases at epoch 1 with no pending sync.
#[test]
fn matching_label_worker_missing_registry_gets_stripped_need_sync_then_leases() {
    let (store, _schema) = store("rj_r3_stripped_sync");
    let job_id = "gate-r3-reg-x86-0001";
    store
        .remote_job_enqueue(&job(
            job_id,
            &[("os", "linux"), ("arch", "x86_64"), ("registry", "r1")],
            &[("gate_sandbox", 1), ("tmpfs_mb", 20480)],
        ))
        .expect("enqueue the platform+registry job");

    let pxreg = enroll_label_worker(
        &store,
        "pxreg",
        35,
        &json!(["linux", "x86_64"]),
        &json!({"pg": "17", "toolchain": "1.95.0"}),
    );

    let answer1 = beat_once(&store, &pxreg, &boot(1), 1, &beat(&[], &[], 4, 262_144));
    assert_eq!(grants(&answer1), [], "registry missing: no lease yet");
    assert_eq!(
        answer1["need_sync"],
        json!({"registry": "r1"}),
        "only the syncable key is asked; os/arch are stripped: {answer1}"
    );

    let new_sha = "c".repeat(64);
    let new_spec = label_worker_spec(
        "pxreg",
        &json!(["linux", "x86_64"]),
        &json!({"pg": "17", "toolchain": "1.95.0", "registry": "r1"}),
    );
    let registered = store
        .node_gw_spec(&pxreg, &boot(1), &new_sha, &new_spec, |answer| {
            answer["ok"] == true
        })
        .expect("node_gw_spec");
    assert!(
        registered.committed,
        "spec update commits: {}",
        registered.answer
    );
    assert_eq!(registered.answer["changed"], true);

    let mut body2 = beat(&[], &[], 4, 262_144);
    body2["spec_sha256"] = json!(new_sha);
    let answer2 = beat_once(&store, &pxreg, &boot(1), 2, &body2);
    assert_eq!(
        grants(&answer2),
        vec![(job_id.to_string(), 1)],
        "the completed spec leases the job: {answer2}"
    );
    assert_eq!(answer2["need_sync"], json!({}), "{answer2}");
}

// `remote_agent_revisions_waiting` (Part 2 auto re-dispatch selection).

/// Build one fully eligible waiting-revision row through the real delivery
/// and review path: an open mission, an ephemeral task delivered to an
/// unattended agent job linked as the task's latest remote job, a reported
/// return, the job completed, and a supervisor send-back (revision 1).
/// `reviewed = false` stops before the send-back (task stays `reported`);
/// `completed = false` leaves the job queued. Returns `(mission, task, job)`.
fn revision_candidate(
    store: &PostgresStore,
    schema: &str,
    job: &str,
    reviewed: bool,
    completed: bool,
) -> (i64, i64, String) {
    let mission =
        add_mission(store, &format!("revision matrix {job}"), &json!([])).expect("a mission");
    let task = gate_task(store, mission, &format!("revision matrix brief {job}")).expect("a task");
    let mut agent = agent_job(job, None);
    deliver_agent_job(store, task, mission, &mut agent);
    store
        .task_reported_remote(task, job, "done", &"c".repeat(40))
        .expect("reported");
    if completed {
        completed_at(schema, job, 1);
    }
    if reviewed {
        store
            .task_review(task, false, "another pass is needed", None)
            .expect("sent back");
    }
    (mission, task, job.to_string())
}

/// One predicate of `remote_agent_revisions_waiting` a candidate must fail.
/// A contract is none (Phase 2A): a contracted task goes back to a node
/// with its context pack.
#[derive(Clone, Copy)]
enum RevisionBlocker {
    /// The mission is owner-paused.
    Paused,
    /// The mission is halt-held.
    Halted,
    /// The mission reached a terminal state.
    MissionDone,
    /// A sibling task of the same session is `delivered`.
    SiblingDelivered,
    /// A return publication lock is still open.
    ReturnLock,
    /// The latest job is an attended (interactive) session.
    Attended,
    /// The latest job never completed.
    JobNotCompleted,
    /// The task itself never reached `revise` (setup omits the review).
    TaskNotRevise,
}

/// Apply one disqualifying condition to a candidate through the owner
/// connection, exercising exactly the SQL predicate under test.
fn block_revision_candidate(
    client: &mut Client,
    blocker: RevisionBlocker,
    mission: i64,
    task: i64,
    job: &str,
) {
    match blocker {
        RevisionBlocker::Paused => {
            client
                .execute(SQL_Q079, &[&mission])
                .expect("pause the mission");
        }
        RevisionBlocker::Halted => {
            client
                .execute(SQL_Q080, &[&mission])
                .expect("halt the mission");
        }
        RevisionBlocker::MissionDone => {
            client
                .execute(
                    "update mission_missions set state = 'done' where id = $1",
                    &[&mission],
                )
                .expect("close the mission");
        }
        RevisionBlocker::SiblingDelivered => {
            let session: String = sql_scalar(
                client,
                "the candidate session",
                "select session_id from mission_tasks where id = $1",
                &[&task],
            );
            client
                .execute(
                    SQL_Q081,
                    &[&mission, &format!("agent_sibling_{task}"), &session],
                )
                .expect("a delivered sibling");
        }
        RevisionBlocker::ReturnLock => {
            client
                .execute(SQL_Q082, &[&task, &job, &"d".repeat(40)])
                .expect("an open return lock");
        }
        RevisionBlocker::Attended => {
            client
                .execute(SQL_Q083, &[&job])
                .expect("mark the job attended");
        }
        RevisionBlocker::JobNotCompleted => {
            client
                .execute(SQL_Q084, &[&job])
                .expect("reopen the job state");
        }
        RevisionBlocker::TaskNotRevise => {
            // The setup built the candidate without the send-back review.
        }
    }
}

/// The waiting query returns the one fully eligible baseline and rejects
/// every candidate carrying a single blocking condition.
#[test]
fn remote_agent_revisions_waiting_matrix() {
    let (store, schema, mut client) = rj_fixture("rj_revisions_waiting_matrix");

    let (good_mission, good_task, good_job) =
        revision_candidate(&store, &schema, "agent-rev-wait-good01", true, true);
    let baseline = store
        .remote_agent_revisions_waiting()
        .expect("the baseline waiting rows");
    assert_eq!(
        baseline.len(),
        1,
        "the baseline alone is eligible: {baseline:?}"
    );
    assert_eq!(baseline[0].task_id, good_task);
    assert_eq!(baseline[0].mission_id, good_mission);
    assert_eq!(baseline[0].revisions, 1);
    assert!(baseline[0].updated_at_ms > 0);
    assert_eq!(baseline[0].engine.as_deref(), Some("claude"));
    assert_eq!(baseline[0].model, None);
    assert_eq!(baseline[0].timeout_s, Some(14_400));
    assert_eq!(good_job, "agent-rev-wait-good01");

    // A contracted candidate waits too (Phase 2A): no longer a blocker.
    let (contracted_mission, contracted_task, _) =
        revision_candidate(&store, &schema, "agent-rev-wait-contract", true, true);
    client
        .execute(
            SQL_Q085,
            &[
                &contracted_task,
                &contracted_mission,
                &json!({"contracted": "waits"}),
            ],
        )
        .expect("a coord contract row");

    let cases: [(&str, RevisionBlocker, bool, bool); 8] = [
        (
            "agent-rev-block-paused",
            RevisionBlocker::Paused,
            true,
            true,
        ),
        (
            "agent-rev-block-halted",
            RevisionBlocker::Halted,
            true,
            true,
        ),
        (
            "agent-rev-block-done",
            RevisionBlocker::MissionDone,
            true,
            true,
        ),
        (
            "agent-rev-block-sibling",
            RevisionBlocker::SiblingDelivered,
            true,
            true,
        ),
        (
            "agent-rev-block-lock",
            RevisionBlocker::ReturnLock,
            true,
            true,
        ),
        (
            "agent-rev-block-attended",
            RevisionBlocker::Attended,
            true,
            true,
        ),
        (
            "agent-rev-block-queued",
            RevisionBlocker::JobNotCompleted,
            true,
            false,
        ),
        (
            "agent-rev-block-norevise",
            RevisionBlocker::TaskNotRevise,
            false,
            true,
        ),
    ];
    for (job, blocker, reviewed, completed) in cases {
        let (mission, task, job_id) = revision_candidate(&store, &schema, job, reviewed, completed);
        block_revision_candidate(&mut client, blocker, mission, task, &job_id);
    }

    let waiting = store
        .remote_agent_revisions_waiting()
        .expect("the waiting rows after the matrix");
    let ids: Vec<i64> = waiting.iter().map(|row| row.task_id).collect();
    assert_eq!(
        ids,
        vec![good_task, contracted_task],
        "every single-predicate blocker excludes its candidate, and a contract is none: \
         {waiting:?}"
    );
}

/// The row maps the prior job's engine/model/timeout (including absent
/// model and a null timeout) and comes back oldest `updated_at_ms` first,
/// then by task id.
#[test]
fn remote_agent_revisions_waiting_maps_shape_and_orders_oldest_first() {
    let (store, schema, mut client) = rj_fixture("rj_revisions_shape_order");

    let (old_mission, old_task, old_job) =
        revision_candidate(&store, &schema, "agent-rev-shape-old01", true, true);
    client
        .execute(SQL_Q086, &[&old_job])
        .expect("shape the older job's spec");
    client
        .execute(SQL_Q087, &[&old_task])
        .expect("age the older task");

    let (_, new_task, _new_job) =
        revision_candidate(&store, &schema, "agent-rev-shape-new01", true, true);
    client
        .execute(SQL_Q088, &[&new_task])
        .expect("age the newer task");
    // A third row carries no timeout at all: the mapping must yield None.
    let (null_mission, null_task, null_job) =
        revision_candidate(&store, &schema, "agent-rev-shape-null01", true, true);
    client
        .execute(SQL_Q089, &[&null_job])
        .expect("drop the timeout from the spec");
    client
        .execute(SQL_Q090, &[&null_task])
        .expect("age the null-timeout task");

    let rows = store
        .remote_agent_revisions_waiting()
        .expect("the shaped waiting rows");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0].task_id, old_task);
    assert_eq!(rows[0].mission_id, old_mission);
    assert_eq!(rows[0].revisions, 3);
    assert_eq!(rows[0].updated_at_ms, 1_700_000_000_000);
    assert_eq!(rows[0].engine.as_deref(), Some("codex"));
    assert_eq!(rows[0].model.as_deref(), Some("codex-gpt-5"));
    assert_eq!(rows[0].timeout_s, Some(3_600));
    assert_eq!(rows[1].task_id, new_task);
    assert_eq!(rows[1].engine.as_deref(), Some("claude"));
    assert_eq!(rows[1].model, None);
    assert_eq!(rows[1].timeout_s, Some(14_400));
    assert_eq!(rows[2].task_id, null_task);
    assert_eq!(rows[2].mission_id, null_mission);
    assert_eq!(rows[2].timeout_s, None, "a missing timeout maps to None");
    assert_eq!(rows[2].engine.as_deref(), Some("claude"));
}

// `remote_placement_assigned_waiting` (Phase 3: a mission's placement).

/// One objective mission on a source, placed as `placement` says (none
/// leaves it local), with one assigned task of its own: `(mission, task,
/// session)`.
fn placed_mission(
    store: &PostgresStore,
    client: &mut Client,
    name: &str,
    placement: Option<&str>,
) -> (i64, i64, String) {
    let mission = add_mission(store, name, &json!(["/srv/acme"])).expect("a mission on a source");
    let mut objectives = json!({"backlog": "docs/feature-map/backlog/core",
                                "resident": format!("acme_{name}")});
    if let Some(placement) = placement {
        objectives["placement"] = json!(placement);
    }
    store
        .mission_configure(
            mission,
            Some("/srv/gate"),
            "gate",
            None,
            Some(&objectives),
            &[],
        )
        .expect("an objective mission");
    let task = gate_task(store, mission, &format!("{name} brief")).expect("an assigned task");
    let session: String = sql_scalar(
        client,
        "the task's session",
        "select session_id from mission_tasks where id = $1",
        &[&task],
    );
    (mission, task, session)
}

/// Phase 3: every condition that makes a delivery of a placed task wrong
/// now, applied to `remote_mission` and then undone, asserting the query
/// drops its one waiting row and takes it back. Each statement, the one
/// that blocks and the one that undoes it, takes the mission as `$1` and
/// reads `SESSION` as the task's session.
fn blockers_remove_a_placed_row(
    store: &PostgresStore,
    client: &mut Client,
    remote_mission: i64,
    session: &str,
) {
    let blockers: [(&str, &str, &str); 5] = [
        (
            "paused",
            "update mission_missions set pause_event = spawn_now_ms() where id = $1",
            "update mission_missions set pause_event = null where id = $1",
        ),
        (
            "halted",
            "update mission_missions set halted = 'held' where id = $1",
            "update mission_missions set halted = null where id = $1",
        ),
        (
            "closed",
            "update mission_missions set state = 'done' where id = $1",
            "update mission_missions set state = 'open' where id = $1",
        ),
        (
            "publishing a return",
            "insert into spawn_remote_return_locks
                 (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id,
                  fence_token, deadline_ms, state)
             select k.id, 'agent-placement-lock', 1, repeat('d', 40), spawn_now_ms(),
                    'collector', 'fence', spawn_now_ms() + 60000, 'publishing'
               from mission_tasks k where k.mission_id = $1 and k.state = 'assigned'",
            "delete from spawn_remote_return_locks where job_id = 'agent-placement-lock'
                and task_id in (select id from mission_tasks where mission_id = $1)",
        ),
        (
            "a sibling still worked",
            "insert into mission_tasks
                 (mission_id, kind, agent_id, session_id, brief, state, created_by,
                  created_at_ms, updated_at_ms)
             values ($1, 'ephemeral', 'agent_sibling_placement', 'SESSION',
                     'a delivered sibling', 'delivered', 'human', spawn_now_ms(),
                     spawn_now_ms())",
            "delete from mission_tasks where mission_id = $1
                and agent_id = 'agent_sibling_placement'",
        ),
    ];
    for (what, block, undo) in blockers {
        client
            .execute(&block.replace("SESSION", session), &[&remote_mission])
            .unwrap_or_else(|error| panic!("{what}: {error}"));
        let rows = store
            .remote_placement_assigned_waiting()
            .expect("the waiting rows");
        assert!(rows.is_empty(), "{what} must remove it: {rows:?}");
        client
            .execute(&undo.replace("SESSION", session), &[&remote_mission])
            .unwrap_or_else(|error| panic!("{what} undo: {error}"));
        let rows = store
            .remote_placement_assigned_waiting()
            .expect("the waiting rows");
        assert_eq!(rows.len(), 1, "{what} undone: {rows:?}");
    }
}

/// Phase 3: the query takes the first delivery of every assigned task its
/// mission places on a node, oldest first, with the engine and model its
/// own override or its graded preset names; it takes no task of a mission
/// placed here, and every condition that makes a delivery wrong now
/// (paused, halted, no longer open, an open return lock, a sibling of the
/// session still being worked) removes it.
#[test]
fn remote_placement_assigned_waiting_takes_the_first_delivery_of_a_placed_task() {
    let (store, _schema, mut client) = rj_fixture("rj_placement_assigned_waiting");
    let (remote_mission, remote_task, session) =
        placed_mission(&store, &mut client, "remote", Some("remote"));
    let (_, local_task, _) = placed_mission(&store, &mut client, "local", None);
    let (_, explicit_local, _) = placed_mission(&store, &mut client, "here", Some("local"));

    let rows = store
        .remote_placement_assigned_waiting()
        .expect("the waiting rows");
    let ids: Vec<i64> = rows.iter().map(|row| row.task_id).collect();
    assert_eq!(ids, vec![remote_task], "{rows:?}");
    assert!(!ids.contains(&local_task) && !ids.contains(&explicit_local));
    assert_eq!(rows[0].mission_id, remote_mission);
    assert_eq!(rows[0].revisions, 0, "its first delivery");
    assert!(rows[0].updated_at_ms > 0);
    assert_eq!(rows[0].engine, None, "the default engine");
    assert_eq!(rows[0].model_label, None);
    assert_eq!(rows[0].model, "default");

    // Its own engine and model label are projected over its preset's.
    client
        .execute(SQL_Q091, &[&remote_task])
        .expect("an engine and model override");
    let rows = store
        .remote_placement_assigned_waiting()
        .expect("the waiting rows");
    assert_eq!(rows[0].engine.as_deref(), Some("codex"));
    assert_eq!(rows[0].model_label.as_deref(), Some("codex-gpt-5"));
    assert_eq!(rows[0].model, "cheap");

    // Every blocking condition, applied and undone one at a time.
    blockers_remove_a_placed_row(&store, &mut client, remote_mission, &session);

    // An accepted sibling of a gated mission is still being worked; one of
    // a mission with no gate is done.
    client
        .execute(SQL_Q092, &[&remote_mission, &session])
        .expect("an accepted sibling of the gated mission");
    assert!(
        store
            .remote_placement_assigned_waiting()
            .expect("the waiting rows")
            .is_empty(),
        "an accepted sibling of a gated mission still has to land"
    );
    client
        .execute(
            "update mission_missions set gate = null where id = $1",
            &[&remote_mission],
        )
        .expect("ungate the mission");
    assert_eq!(
        store
            .remote_placement_assigned_waiting()
            .expect("the waiting rows")
            .len(),
        1,
        "with no gate, an accepted sibling is done"
    );
}

/// P2: a task's own `placement` (`spawn task assign --placement`, which the
/// supervisor's login may give) wins over its mission's in both
/// dispatchers' reads: the integrator's first deliveries and the local
/// dispatcher's rows. The local delivery fence refuses a task placed on a
/// node, a reassign keeps its placement, and a resident, an unknown value
/// and `remote` on a mission without a source are refused.
#[test]
fn a_tasks_own_placement_wins_over_its_missions_in_both_dispatchers() {
    let (store, schema, mut client) = rj_fixture("rj_task_placement");
    let (here, local_task, _) = placed_mission(&store, &mut client, "local", None);
    let (there, _, _) = placed_mission(&store, &mut client, "remote", Some("remote"));
    let mut supervisor = common::as_login(&schema, "spawn_supervisor");
    let assign = |client: &mut Client, mission: i64, kind: &str, placement: &str| {
        client
            .query_one(
                SQL_Q093,
                &[
                    &mission,
                    &kind,
                    &format!("{placement} {kind} {mission}"),
                    &placement,
                ],
            )
            .map(|row| row.get::<_, i64>(0))
    };
    let up = assign(&mut supervisor, here, "ephemeral", "remote").expect("placed on a node");
    let down = assign(&mut supervisor, there, "ephemeral", "local").expect("placed here");

    let waiting: Vec<i64> = store
        .remote_placement_assigned_waiting()
        .expect("the waiting rows")
        .iter()
        .map(|row| row.task_id)
        .collect();
    assert!(waiting.contains(&up), "{waiting:?}");
    assert!(
        !waiting.contains(&down) && !waiting.contains(&local_task),
        "{waiting:?}"
    );
    let rows = store.delivery_rows().expect("the dispatcher's rows");
    let placed = |task: i64| {
        rows.as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == json!(task))
            .map(|row| row["placement"].clone())
    };
    assert_eq!(placed(up), Some(json!("remote")));
    assert_eq!(placed(down), Some(json!("local")));
    assert_eq!(placed(local_task), Some(json!("local")));

    // Only the integrator delivers it: the local fence submits nothing.
    let submit = |client: &mut Client, task: i64| -> Option<i64> {
        client
            .query_one(SQL_Q094, &[&task])
            .expect("the fenced submit")
            .get(0)
    };
    assert_eq!(submit(&mut client, up), None);
    assert!(submit(&mut client, down).is_some());

    // A reassign carries it.
    client
        .execute(
            "update mission_tasks set state = 'delivered' where id = $1",
            &[&up],
        )
        .expect("delivered");
    let moved = store
        .task_reassign(up, Some("stalled"))
        .expect("reassigned");
    let placement: Option<String> = sql_scalar(
        &mut client,
        "the reassigned task's placement",
        "select placement from mission_tasks where id = $1",
        &[&moved["task"].as_i64().expect("its id")],
    );
    assert_eq!(placement.as_deref(), Some("remote"));

    for (mission, kind, placement, refusal) in [
        (
            here,
            "resident",
            "remote",
            "--placement is for an ephemeral task",
        ),
        (here, "ephemeral", "node", "placement is local or remote"),
    ] {
        let error = assign(&mut supervisor, mission, kind, placement).expect_err("refused");
        assert!(format!("{error:?}").contains(refusal), "{error:?}");
    }
    let sourceless =
        add_mission(&store, "no source", &json!([])).expect("a mission without a source");
    let error = assign(&mut supervisor, sourceless, "ephemeral", "remote").expect_err("refused");
    assert!(format!("{error:?}").contains("has no source"), "{error:?}");
}

/// CR R2: a contracted task its mission places on a node is among the
/// first deliveries, never stranded. Both `spawn task assign
/// --contract-file` and `spawn task contract` bind a contract while a task
/// is `assigned`, and nothing on this host delivers a task placed on a
/// node (`deliver::TaskRow::is_a_nodes_work`), so a query that skipped a
/// contracted one would leave it assigned for ever. Its delivery carries
/// the contract as its context pack and seals the handoff from what it
/// returns (Phase 2A, `agent_jobs::dispatch`).
#[test]
fn a_contracted_task_placed_on_a_node_is_still_its_first_delivery() {
    use common::coord::contract;

    let (store, _schema, mut client) = rj_fixture("rj_placement_contracted");
    let (mission, task, _) = placed_mission(&store, &mut client, "remote", Some("remote"));
    assert_eq!(
        store
            .remote_placement_assigned_waiting()
            .expect("the waiting rows")
            .len(),
        1,
        "the placed task waits for its first delivery"
    );

    store
        .task_contract(&contract(task, mission, "/srv/acme", 1, &[]))
        .expect("a contract taken while the task is assigned");
    let contracts: i64 = sql_scalar(
        &mut client,
        "the task's contract revisions",
        "select count(*) from coord_contracts where task = $1",
        &[&task],
    );
    assert_eq!(contracts, 1, "the contract is recorded");

    let rows = store
        .remote_placement_assigned_waiting()
        .expect("the waiting rows");
    assert_eq!(rows.len(), 1, "a contract strands no placed task: {rows:?}");
    assert_eq!(rows[0].task_id, task);
    assert_eq!(rows[0].mission_id, mission);
    assert_eq!(rows[0].revisions, 0, "still its first delivery");
}

/// R2 P1-3 CLI-half recheck predicate: `mission_remote_dispatch_open`
/// tracks exactly the live-mission condition the Auto dispatch tests
/// immediately before its fenced delivery — state `open`/`active` with
/// `pause_event` and `halted` null — over existing tables only.
#[test]
fn mission_remote_dispatch_open_tracks_live_mission_state() {
    let (store, _schema, mut client) = rj_fixture("rj_mission_dispatch_open");
    let mission = add_mission(&store, "Dispatch open", &json!([])).expect("a mission");
    let open = |id: i64| {
        store
            .mission_remote_dispatch_open(id)
            .expect("the predicate reads")
    };
    assert!(
        open(mission),
        "a fresh open mission with no pause or halt is dispatch-open"
    );
    client
        .execute(SQL_Q079, &[&mission])
        .expect("pause the mission");
    assert!(!open(mission), "a paused mission is not dispatch-open");
    client
        .execute(SQL_Q095, &[&mission])
        .expect("halt the mission");
    assert!(!open(mission), "a halted mission is not dispatch-open");
    client
        .execute(SQL_Q096, &[&mission])
        .expect("close the mission");
    assert!(!open(mission), "a terminal mission is not dispatch-open");
    assert!(!open(9_999_999), "a missing mission is not dispatch-open");
}

// ── N252 Seed Dev self-heal batch (RC1/RC2/RC3/RC7/RC10, 2026-12-05) ─────
// The 6-hour fleet outage's permanent ledger regressions. Each scenario
// drives the real gateway/fold functions against a fresh per-test schema.

/// Fire the same `alert.fired` record `agent_jobs::alert_dead_letter` writes.
fn fire_dead_letter_alert(store: &PostgresStore, job_id: &str, task: i64) {
    store
        .alert_record(&json!({
            "type": "alert.fired",
            "key": format!("remote_agent_dead:{job_id}"),
            "kind": "remote_agent_dead_letter",
            "subject": format!("task #{task}"),
            "evidence": {"job_id": job_id, "task": task, "reason": "dead-lettered"},
            "text": "its remote agent job is dead-lettered",
            "notice": false,
        }))
        .expect("the dead-letter alert");
}

/// Insert raw `node.recorded` facts through the ledger's event helper with an
/// inline jsonb literal: the synchronous test client encodes a Rust `String`
/// parameter as text, which the `$1::jsonb` parameter typing rejects. The
/// fixtures' JSON contains no single quotes.
fn node_events(client: &mut Client, facts: &Value) {
    let json = facts.to_string().replace('\'', "''");
    client
        .execute(&format!("select spawn_node_events('{json}'::jsonb)"), &[])
        .expect("node events inserted");
}

/// One grant -> stored failed result -> drain fault judging cycle on `id`,
/// returning the grant epoch the fault must be judged at.
fn drain_cycle(
    store: &PostgresStore,
    client: &mut Client,
    node: &str,
    id: &str,
    seq: &mut i64,
    drain_no: i32,
) -> FaultOutcome {
    *seq += 1;
    let answer = idle_beat(store, node, *seq);
    let granted = grants(&answer);
    let [(granted_id, epoch)] = granted.as_slice() else {
        panic!("drain {drain_no}: exactly one grant: {answer}");
    };
    assert_eq!(
        granted_id.as_str(),
        id,
        "drain {drain_no} re-grants the same job"
    );
    complete(store, node, id, *epoch);
    let outcome = store
        .remote_job_fault(id, *epoch, "agent_drained", false, FaultNext::Queued)
        .expect("the drain fault is judged");
    let job_row = client.query_one(SQL_Q097, &[&id]).expect("the job row");
    let row: (String, i32, i32, Vec<String>) = (
        job_row.get(0),
        job_row.get(1),
        job_row.get(2),
        job_row.get(3),
    );
    assert_eq!(row.0, "queued", "drain {drain_no}: requeued");
    assert_eq!(row.2, drain_no, "drain {drain_no}: one refund accounted");
    assert!(
        row.3.is_empty(),
        "drain {drain_no}: a graceful drain never excludes the node: {:?}",
        row.3
    );
    assert_eq!(
        row.1, 0,
        "drain {drain_no}: the claim's attempt is refunded, got attempts={}",
        row.1
    );
    outcome
}

/// RC1 (production task #8 / 7 yellow alerts): two consecutive graceful
/// drains (`wrapper_error:"agent_drained"`, no strike) used to increment the
/// claim attempts 1->2 against `max_attempts=2` and permanent-dead-letter
/// the job, so a routine node upgrade killed the task forever. The refund
/// keeps the job queued with the attempt given back and the draining node
/// eligible; a later successful run completes the job on the same chain.
#[test]
fn rc1_two_graceful_drains_never_dead_letter_and_the_job_completes() {
    let (store, _schema, mut client) = rj_fixture("rc1_drain_two");
    let node = enroll_with(&store, "rc1d", 61, &agent_spec("rc1d"));
    let mission = add_mission(&store, "RC1 drains", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "fix the drain").expect("a task");
    let id = "agent-rc1-drain-two-0001";
    let mut job = agent_job(id, None);
    deliver_agent_job(&store, task, mission, &mut job);

    let mut seq = 0;
    for drain_no in 1..=2 {
        let outcome = drain_cycle(&store, &mut client, &node, id, &mut seq, drain_no);
        assert!(
            matches!(
                outcome,
                FaultOutcome::Applied {
                    next: FaultNext::Queued,
                    ..
                }
            ),
            "drain {drain_no}: {outcome:?}"
        );
    }

    // The third run is healthy: grant, a successful result, valid judging.
    seq += 1;
    let answer = idle_beat(&store, &node, seq);
    let granted = grants(&answer);
    let [(granted_id, epoch)] = granted.as_slice() else {
        panic!("one grant for the healthy run: {answer}");
    };
    assert_eq!(granted_id.as_str(), id);
    let ok_body = json!({"v": 1, "exit_code": 0, "seconds": 2,
                         "result_sha256": "a".repeat(64),
                         "log_sha256": "e".repeat(64), "log_bytes": "2"});
    let done = store
        .node_gw_result(&node, id, *epoch, &ok_body, |done| *done)
        .expect("the successful result");
    assert!(done.answer, "the result is accepted");
    assert!(
        store.remote_job_valid(id, *epoch).expect("valid judging"),
        "the healthy run is judged valid"
    );
    assert_eq!(state(&store, id).state(), RemoteJobState::Completed);
    let canonical: String = sql_scalar(
        &mut client,
        "the task's canonical job",
        "select spawn_task_remote_job($1)",
        &[&task],
    );
    assert_eq!(canonical, id, "the task still chains to this job");
    assert!(
        store
            .remote_agent_jobs_dead_waiting()
            .expect("dead waiting")
            .is_empty(),
        "the job is not dead-waiting"
    );
}

/// RC1 safety cap: the refund is bounded to 6 per job. An endless drain loop
/// spends the six refunds and then accounts normally: the 8th drain (six
/// refunded claim cycles plus the normal two-attempt budget) dead-letters, so
/// a pathological node cannot requeue a job forever, while no drain ever
/// excludes the node.
#[test]
fn rc1_drain_refund_cap_bounds_endless_drains() {
    let (store, _schema, mut client) = rj_fixture("rc1_drain_cap");
    let node = enroll_with(&store, "rc1c", 62, &agent_spec("rc1c"));
    let mission = add_mission(&store, "RC1 cap", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "endless drain").expect("a task");
    let id = "agent-rc1-drain-cap-0001";
    let mut job = agent_job(id, None);
    deliver_agent_job(&store, task, mission, &mut job);

    let mut seq = 0;
    let mut dead_at: Option<(i32, i32)> = None;
    for drain_no in 1..=9 {
        seq += 1;
        let answer = idle_beat(&store, &node, seq);
        let granted = grants(&answer);
        let [(granted_id, epoch)] = granted.as_slice() else {
            panic!("drain {drain_no}: one grant: {answer}");
        };
        assert_eq!(granted_id.as_str(), id);
        complete(&store, &node, id, *epoch);
        let outcome = store
            .remote_job_fault(id, *epoch, "agent_drained", false, FaultNext::Queued)
            .expect("fault");
        let next = match outcome {
            FaultOutcome::Applied { next, .. } => next,
            FaultOutcome::NotApplied => panic!("drain {drain_no}: the fault was not applied"),
        };
        let refunds: i32 = sql_scalar(&mut client, "drain refunds", SQL_Q098, &[&id]);
        if next == FaultNext::DeadLetter {
            dead_at = Some((drain_no, refunds));
            break;
        }
        assert_eq!(next, FaultNext::Queued, "drain {drain_no} stays queued");
        assert!(refunds <= 6, "the refund cap is 6, got {refunds}");
    }
    let (drain_no, refunds) = dead_at.expect("an endless drain is eventually bounded");
    assert_eq!(drain_no, 8, "6 refunds + the normal 2-attempt budget");
    assert_eq!(refunds, 6, "the cap is exactly six refunds");
    let final_row = state(&store, id);
    assert_eq!(final_row.state(), RemoteJobState::DeadLetter);
    // The six refunded drains kept the node eligible; the terminal cap
    // dead-letter accounts the node as excluded (the ledger's dead-letter
    // invariant for a row still holding node_id).
    assert_eq!(
        final_row.excluded_nodes,
        vec![node],
        "the terminal drain excludes the node"
    );
}

/// RC2 (production n252 after the v0.1.11 upgrade): a `degraded=true` node
/// with healthy fresh beats used to stay degraded until a human ran
/// `spawn node undrain`. `spawn_node_auto_undegrade` now recovers it
/// auditable: condition A when the build/spec changed since the degradation
/// episode snapshot, condition B after the cooldown of continuous fresh
/// ready beats with no lost episode; recent/unchanged, drained and stale
/// candidates stay degraded.
#[test]
#[allow(clippy::too_many_lines)]
fn rc2_auto_undegrade_change_cooldown_and_guards() {
    let (store, _schema, mut client) = rj_fixture("rc2_auto");
    let old_build = "b".repeat(64);
    let new_build = "c".repeat(64);
    let old_spec = "a".repeat(64);

    // Guard candidates: admin-drained, and a silent/stale beat.
    let n_drain = enroll_with(&store, "rc2drain", 71, &agent_spec("rc2drain"));
    idle_beat(&store, &n_drain, 1);
    let n_stale = enroll_with(&store, "rc2stale", 72, &agent_spec("rc2stale"));
    idle_beat(&store, &n_stale, 1);
    // Condition B candidate: fresh ready beat, unchanged spec, recent flip.
    let n_cool = enroll_with(&store, "rc2cool", 73, &agent_spec("rc2cool"));
    idle_beat(&store, &n_cool, 1);
    // Condition A (build changed) candidate: its next beat names a new build.
    let n_build = enroll_with(&store, "rc2build", 74, &agent_spec("rc2build"));
    let mut build_beat = agent_beat("idle", &[], 8, 1_000_000, 0, &[]);
    build_beat["build_sha"] = json!(new_build);
    beat_once(&store, &n_build, &boot(1), 1, &build_beat);
    // Condition A (spec changed) candidate.
    let n_spec = enroll_with(&store, "rc2spec", 75, &agent_spec("rc2spec"));
    idle_beat(&store, &n_spec, 1);

    for name in ["rc2drain", "rc2stale", "rc2cool", "rc2build", "rc2spec"] {
        degrade_fixture_node(&mut client, name, &old_build, SPEC_SHA, 2000)
            .expect("degrade the fixture node");
    }
    client.execute(SQL_Q099, &[]).expect("drain the guard node");
    age_node_beat(&mut client, "rc2stale", 200_000).expect("age the stale beat");
    // The spec-change episode snapshots a DIFFERENT old spec.
    client
        .execute(SQL_Q100, &[&old_spec])
        .expect("spec episode snapshot");

    // First pass at the 15-minute cooldown: only the two change signals fire.
    let answer = store
        .node_auto_undegrade(900_000)
        .expect("auto-undegrade pass");
    assert_eq!(answer["count"], 2, "{answer}");
    let recovered: BTreeMap<String, String> = answer["recovered"]
        .as_array()
        .expect("recovered array")
        .iter()
        .map(|node| {
            (
                node["name"].as_str().expect("name").to_string(),
                node["reason"].as_str().expect("reason").to_string(),
            )
        })
        .collect();
    assert_eq!(
        recovered.get("rc2build").map(String::as_str),
        Some("build_changed")
    );
    assert_eq!(
        recovered.get("rc2spec").map(String::as_str),
        Some("spec_changed")
    );
    assert!(
        !recovered.contains_key("rc2cool"),
        "unchanged + recent stays degraded"
    );
    assert!(
        !recovered.contains_key("rc2drain"),
        "a drained node is not auto-recovered"
    );
    assert!(
        !recovered.contains_key("rc2stale"),
        "a stale beat is not fresh"
    );

    for name in ["rc2drain", "rc2stale", "rc2cool"] {
        assert!(
            v1_row(&store, name, "node", "row").degraded,
            "{name} stays degraded"
        );
    }
    let build_row = v1_row(&store, "rc2build", "node", "row");
    assert!(!build_row.degraded);
    assert_eq!(build_row.host_fault_strikes, 0);
    let undegrade_events: i64 = count_sql(&mut client, "auto-undegraded events", SQL_Q101, &[]);
    assert_eq!(undegrade_events, 2, "each recovery is an auditable event");

    // Condition B: age the cooldown node's episode past 15 min with no loss.
    client
        .execute(SQL_Q102, &[])
        .expect("age the cooldown episode");
    let answer = store.node_auto_undegrade(900_000).expect("cooldown pass");
    assert_eq!(answer["count"], 1, "{answer}");
    assert_eq!(answer["recovered"][0]["name"], "rc2cool");
    assert_eq!(answer["recovered"][0]["reason"], "cooldown");
    let cool = v1_row(&store, "rc2cool", "node", "row");
    assert!(!cool.degraded);
    assert_eq!(cool.host_fault_strikes, 0);
    let auto_count: i32 = sql_scalar(&mut client, "auto undegrade count", SQL_Q103, &[]);
    assert_eq!(auto_count, 1);

    // A recorded loss after the degradation breaks the healthy run: re-degrade
    // rc2cool with an old episode and insert a node.lost after it.
    degrade_fixture_node(&mut client, "rc2cool", &old_build, SPEC_SHA, 3_000_000)
        .expect("re-degrade");
    node_events(
        &mut client,
        &json!([{
            "name": "rc2cool", "type": "node.lost", "fields": {},
            "key": "rc2cool:lost:1"
        }]),
    );
    let answer = store.node_auto_undegrade(900_000).expect("loss-break pass");
    assert_eq!(
        answer["count"], 0,
        "a loss after degradation breaks condition B: {answer}"
    );
    assert!(v1_row(&store, "rc2cool", "node", "row").degraded);
}

/// RC3 (production task #4): the 15/60/180 s abort backoff is stamped on the
/// record and folded into `gate_abort_due_ms` so three infra aborts cannot
/// land in 63 s; the auto-resume signals read post-halt repairs; and the
/// integrator's `mission.resumed` is accepted ONLY as the bounded
/// `by='auto-recovery'` form on a still-halted mission.
#[test]
#[allow(clippy::too_many_lines)]
fn rc3_abort_backoff_due_signals_and_auto_resume_guard() {
    let (store, _schema, mut client) = rj_fixture("rc3_resume");

    // ── Backoff stamping + fold on a live mission/task ──
    let back_mission = add_mission(&store, "RC3 backoff", &json!([])).expect("mission");
    store
        .mission_configure(back_mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("configure the mission's gate");
    let back_task = gate_task(&store, back_mission, "gate aborts").expect("task");
    // A task.gated verdict only moves a task still waiting for its gate: the
    // canonical assign -> delivered -> reported prelude (aborted verdicts
    // leave the task `reported`, so the sequence of three passes the guard).
    store.task_delivered(back_task, 1).expect("delivered");
    assert!(store.task_reported(back_task, "done").expect("reported"));
    for (n, backoff_ms) in [15_000_i64, 60_000, 180_000].into_iter().enumerate() {
        store
            .integrator_record(&json!({
                "type": "task.gated", "id": back_task, "revision": 0, "verdict": "aborted",
                "backoff_ms": backoff_ms, "evidence": "exit_3", "abort_index": n + 1,
            }))
            .expect("an aborted gate record");
    }
    let fold_row = client
        .query_one(SQL_Q104, &[&back_mission])
        .expect("mission fold row");
    let aborts: i32 = fold_row.get(0);
    let due: Option<i64> = fold_row.get(1);
    assert_eq!(aborts, 3, "three consecutive aborts counted");
    let due = due.expect("the third abort stamped a due time");
    let now: i64 = sql_scalar(&mut client, "now", "select spawn_now_ms()", &[]);
    assert!(
        (175_000..=181_000).contains(&(due - now)),
        "the last backoff is 180 s out (plus elapsed): due-now={}",
        due - now
    );
    let event_due: Option<i64> = sql_scalar(&mut client, "stamped event due", SQL_Q105, &[]);
    assert_eq!(
        event_due,
        Some(due),
        "the stamped due is in the event log for refold"
    );
    // A real verdict resets the abort run and its wait.
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": back_task, "revision": 0, "verdict": "accepted"
        }))
        .expect("an accepted verdict");
    let aborts: i32 = sql_scalar(
        &mut client,
        "aborts after verdict",
        "select gate_aborts from mission_missions where id = $1",
        &[&back_mission],
    );
    let due: Option<i64> = sql_scalar(&mut client, "due after verdict", SQL_Q106, &[&back_mission]);
    assert_eq!(aborts, 0);
    assert!(due.is_none(), "a non-abort verdict clears the backoff wait");

    // ── Auto-resume signals on a halted mission with a source ──
    let source = "/data01/rc3-selfheal-source.git";
    let mission = add_mission(&store, "RC3 resume", &json!([source])).expect("mission");
    let _task = gate_task(&store, mission, "halted by aborts").expect("task");
    // One second in the past so every repair event is strictly after the anchor.
    let halt_at: i64 = sql_scalar(
        &mut client,
        "halt anchor",
        "select spawn_now_ms() - 1000",
        &[],
    );
    client
        .execute(SQL_Q107, &[&mission])
        .expect("halt the mission");
    let signals = store
        .mission_auto_resume_signals(mission, halt_at)
        .expect("signals");
    assert_eq!(signals["source"], source);
    assert_eq!(signals["source_moved"], false);
    assert_eq!(signals["node_recovered"], false);
    assert_eq!(signals["runnable_nodes"], 0);

    // A new controller/main commit lands after the halt through the real
    // owner-landing request -> outcome chain; the signals query reads the
    // resulting post-halt source.moved event.
    let from = "d".repeat(40);
    let to = "e".repeat(40);
    let request_id: i64 = sql_scalar(
        &mut client,
        "owner push request",
        SQL_Q108,
        &[&source, &from, &format!("refs/spawn-owner/{from}")],
    );
    store
        .integrator_record(&json!({
            "type": "source.moved", "source": source, "from": from, "to": to,
            "request": request_id.to_string(),
        }))
        .expect("source.moved");
    // A degraded node self-heals after the halt (the RC2 event).
    node_events(
        &mut client,
        &json!([{
            "name": "rc3node", "type": "node.auto_undegraded",
            "fields": {"reason": "cooldown"}, "key": "rc3node:auto:1"
        }]),
    );
    let signals = store
        .mission_auto_resume_signals(mission, halt_at)
        .expect("signals after repairs");
    assert_eq!(
        signals["source_moved"], true,
        "the new main is a repair signal"
    );
    assert_eq!(
        signals["node_recovered"], true,
        "the healed node is a repair signal"
    );
    // Active runnable nodes are counted for cooldown auto-resume; degraded ones are excluded.
    let _runnable_id = enroll(&store, "rc3run", 41, &json!({}));
    let signals = store
        .mission_auto_resume_signals(mission, halt_at)
        .expect("signals with runnable node");
    assert_eq!(signals["runnable_nodes"], 1);
    set_node_degraded(&mut client, "rc3run").expect("degrade rc3run");
    let signals = store
        .mission_auto_resume_signals(mission, halt_at)
        .expect("signals after degrade");
    assert_eq!(signals["runnable_nodes"], 0);

    // The guard: a human-form resume through the integrator channel is refused.
    let human = store
        .integrator_record(&json!({"type": "mission.resumed", "id": mission, "by": "human"}))
        .expect_err("the integrator may not record a human resume");
    assert!(
        human.to_string().contains("mission.resumed only as")
            && human.to_string().contains("22023"),
        "{human:?}"
    );
    // Auto-resume on a mission that is not halted is refused (a racing human
    // resume wins; the budget must not be spent on a live mission).
    let live = store
        .integrator_record(&json!({
            "type": "mission.resumed", "id": back_mission, "by": "auto-recovery",
        }))
        .expect_err("auto-resume requires a halted mission");
    assert!(live.to_string().contains("22023"), "{live:?}");

    // The bounded auto-resume is accepted and folded with budget accounting.
    let event_id = store
        .integrator_record(&json!({
            "type": "mission.resumed", "id": mission, "by": "auto-recovery",
            "reason": "abort-streak-infrastructure-recovered",
        }))
        .expect("the auto-resume record");
    assert!(event_id > 0);
    let resumed_row = client
        .query_one(SQL_Q109, &[&mission])
        .expect("resumed row");
    let halted: Option<String> = resumed_row.get(0);
    let auto_count: i32 = resumed_row.get(1);
    let last_resume: Option<i64> = resumed_row.get(2);
    assert!(halted.is_none(), "the halt is cleared");
    assert_eq!(auto_count, 1);
    assert!(last_resume.is_some(), "the resume time is stamped");

    // The reset survives a full log refold.
    client
        .execute("select spawn_control_refold()", &[])
        .expect("refold");
    let refolded = client
        .query_one(SQL_Q110, &[&mission])
        .expect("refolded row");
    let halted: Option<String> = refolded.get(0);
    let auto_count: i32 = refolded.get(1);
    assert!(halted.is_none());
    assert_eq!(auto_count, 1, "the auto-resume budget replays from the log");
}

/// RC7 (production task #8): `spawn task restart --id 8` used to be rejected
/// with 55000 for a task whose remote job was dead-lettered, while the
/// task_stalled alert told the owner to run exactly that command. The restart
/// now records the redispatch reset, folds the task back to assigned, and a
/// fresh delivery links a new canonical job; the dead job stays as history.
#[test]
fn rc7_dead_letter_restart_redispatch_descriptor_and_fresh_delivery() {
    let (store, _schema, mut client) = rj_fixture("rc7_restart");
    let node = enroll_with(&store, "rc7n", 81, &agent_spec("rc7n"));
    let mission = add_mission(&store, "RC7 restart", &json!([])).expect("a mission");
    let task = gate_task(&store, mission, "rc7 brief").expect("a task");
    let old = "agent-rc7-dead-0001";
    let mut first = agent_job(old, None);
    deliver_agent_job(&store, task, mission, &mut first);

    let answer = idle_beat(&store, &node, 1);
    let granted = grants(&answer);
    let [(granted_id, epoch)] = granted.as_slice() else {
        panic!("one grant: {answer}");
    };
    assert_eq!(granted_id.as_str(), old);
    complete(&store, &node, old, *epoch);
    let fault = store
        .remote_job_fault(old, *epoch, "wrapper_error", true, FaultNext::DeadLetter)
        .expect("the dead-letter fault");
    assert!(
        matches!(
            fault,
            FaultOutcome::Applied {
                next: FaultNext::DeadLetter,
                ..
            }
        ),
        "{fault:?}"
    );
    assert_eq!(state(&store, old).state(), RemoteJobState::DeadLetter);
    fire_dead_letter_alert(&store, old, task);

    let restarted = store
        .task_restart(task, Some("task stalled: dead remote job"))
        .expect("the dead remote task restarts");
    assert_eq!(restarted["redispatch"], true, "{restarted}");
    assert_eq!(restarted["remote"], true);
    assert_eq!(restarted["old_remote_job"], old);
    assert_eq!(restarted["reset_state"], "assigned");
    let task_state: String = sql_scalar(
        &mut client,
        "task state after restart",
        "select state from mission_tasks where id = $1",
        &[&task],
    );
    assert_eq!(task_state, "assigned");
    let restart_events: i64 = count_sql(&mut client, "task.restarted records", SQL_Q111, &[]);
    assert_eq!(restart_events, 1);

    // The fold reset replays through a refold.
    client
        .execute("select spawn_control_refold()", &[])
        .expect("refold");
    let task_state: String = sql_scalar(
        &mut client,
        "task state after refold",
        "select state from mission_tasks where id = $1",
        &[&task],
    );
    assert_eq!(task_state, "assigned");

    // The CLI's redispatch (agent_jobs::redispatch_dead_restart) then queues
    // a fresh job through the same fenced delivery; at the SQL contract level
    // a second delivery links the new canonical job.
    let new = "agent-rc7-redo-0002";
    let mut second = agent_job(new, None);
    deliver_agent_job(&store, task, mission, &mut second);
    let canonical: String = sql_scalar(
        &mut client,
        "canonical job after redelivery",
        "select spawn_task_remote_job($1)",
        &[&task],
    );
    assert_eq!(canonical, new);
    assert_eq!(state(&store, old).state(), RemoteJobState::DeadLetter);
}

/// RC10 (production alert `remote_agent_dead:agent-e645ff5b7107-7x0h7ia2`):
/// cancelling task #8 left its dead-letter alert open forever. The
/// reconciliation query selects open alerts whose task is terminal/cancelled
/// or whose canonical remote job was superseded by a restart redelivery;
/// the `alert.cleared` fold then closes them. Alerts whose task still waits
/// on exactly the dead job stay open.
#[test]
#[allow(clippy::too_many_lines)]
fn rc10_stale_dead_letter_alerts_are_selected_and_cleared() {
    // Scenario A and B use separate schemas: a queued job from A must not be
    // granted to B's node beat (the ledger grants every eligible queued job).
    let (store, _schema, mut client) = rj_fixture("rc10_alert_cancel");
    let mission = add_mission(&store, "RC10 alerts", &json!([])).expect("a mission");

    // Scenario A: the task is cancelled -> its alert is stale and clears.
    let task_a = ephemeral_task(&store, mission, "wa", "brief a").expect("task a");
    let job_a = "agent-rc10-a-0001";
    let mut ja = agent_job(job_a, None);
    deliver_agent_job(&store, task_a, mission, &mut ja);
    fire_dead_letter_alert(&store, job_a, task_a);
    assert!(
        store.stale_dead_letter_alerts().expect("query").is_empty(),
        "the alert is live while the task still names the job"
    );
    store.task_cancel(task_a).expect("cancel task a");
    let stale = store.stale_dead_letter_alerts().expect("stale query");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].key, format!("remote_agent_dead:{job_a}"));
    assert_eq!(stale[0].kind, "remote_agent_dead_letter");
    assert_eq!(stale[0].subject, format!("task #{task_a}"));
    store
        .alert_record(&json!({
            "type": "alert.cleared", "key": stale[0].key,
            "kind": stale[0].kind, "subject": stale[0].subject,
            "evidence": {"reason": "task terminal or canonical remote job superseded"},
        }))
        .expect("the reconciliation clear");
    assert!(store.stale_dead_letter_alerts().expect("query").is_empty());
    let alert_state: String = sql_scalar(
        &mut client,
        "alert state",
        "select state from spawn_alerts where key = $1",
        &[&format!("remote_agent_dead:{job_a}")],
    );
    assert_eq!(alert_state, "cleared");

    // Scenario B: RC7 restart + fresh delivery supersedes the canonical job;
    // the old alert is selected even though the task is assigned again.
    let (store_b, schema_b) = common::store("rc10_alert_redeliver");
    let mut client_b = admin(&schema_b);
    let mission_b = add_mission(&store_b, "RC10 redeliver", &json!([])).expect("a mission b");
    let node_b = enroll_with(&store_b, "rc10b", 83, &agent_spec("rc10b"));
    let task_b = ephemeral_task(&store_b, mission_b, "wb", "brief b").expect("task b");
    let old_b = "agent-rc10-b-old-0001";
    let mut jb = agent_job(old_b, None);
    deliver_agent_job(&store_b, task_b, mission_b, &mut jb);
    let answer = idle_beat(&store_b, &node_b, 1);
    let granted = grants(&answer);
    let [(gid, epoch)] = granted.as_slice() else {
        panic!("one grant: {answer}");
    };
    assert_eq!(gid.as_str(), old_b);
    complete(&store_b, &node_b, old_b, *epoch);
    let fault = store_b
        .remote_job_fault(old_b, *epoch, "wrapper_error", false, FaultNext::DeadLetter)
        .expect("dead letter");
    assert!(matches!(
        fault,
        FaultOutcome::Applied {
            next: FaultNext::DeadLetter,
            ..
        }
    ));
    fire_dead_letter_alert(&store_b, old_b, task_b);
    assert!(
        store_b
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );

    let restarted = store_b
        .task_restart(task_b, Some("restart after dead letter"))
        .expect("restart b");
    assert_eq!(restarted["redispatch"], true);
    let task_state: String = sql_scalar(
        &mut client_b,
        "task state after restart",
        "select state from mission_tasks where id = $1",
        &[&task_b],
    );
    assert_eq!(task_state, "assigned");
    let new_b = "agent-rc10-b-new-0002";
    let mut jb2 = agent_job(new_b, None);
    deliver_agent_job(&store_b, task_b, mission_b, &mut jb2);

    let stale = store_b.stale_dead_letter_alerts().expect("stale query");
    assert_eq!(stale.len(), 1, "only the superseded job's alert: {stale:?}");
    assert_eq!(stale[0].key, format!("remote_agent_dead:{old_b}"));
    store_b
        .alert_record(&json!({
            "type": "alert.cleared", "key": stale[0].key,
            "kind": stale[0].kind, "subject": stale[0].subject,
            "evidence": {"reason": "redelivered"},
        }))
        .expect("clear b");
    assert!(
        store_b
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );
}

/// RC5 (the 6.4 s `loop: slow pass … dispatch` every 20 s against a 194 ms
/// remote PG): the dispatcher's wake watermark is the CONTROL stream only.
/// The global frontier also advances on every high-frequency `node.recorded`
/// heartbeat, which used to wake the full ~33-query planning pass on an idle
/// fleet. A node event must not move `control_watermark`; a control record
/// (a mission add) must.
#[test]
fn rc5_control_watermark_ignores_node_heartbeats_but_moves_on_control() {
    let (store, _schema, mut client) = rj_fixture("rc5_watermark");
    let wm_before = store.control_watermark().expect("control watermark");
    node_events(
        &mut client,
        &json!([{
            "name": "rc5n", "type": "node.heartbeat",
            "fields": {"seq": 1}, "key": "rc5n:heartbeat:1"
        }]),
    );
    let wm_after_beat = store.control_watermark().expect("control watermark");
    assert_eq!(
        wm_after_beat, wm_before,
        "node.recorded heartbeats do not advance the dispatch watermark"
    );
    let global = store.watermark_status().expect("global watermark");
    assert!(
        global.watermark > wm_after_beat,
        "the global frontier still includes the node event for the other steps"
    );
    store
        .mission_add("RC5 control", &json!([]), "human")
        .expect("a mission records a control event");
    let wm_after_control = store.control_watermark().expect("control watermark");
    assert!(
        wm_after_control > wm_after_beat,
        "a control.recorded event advances the dispatch watermark"
    );
}

/// Append one raw event through `spawn_append_trusted` with an inline jsonb
/// literal and return its event id. The synchronous test client encodes a
/// Rust `String` parameter as text, which the `$1::jsonb` parameter typing
/// rejects (see [`node_events`]); the fixture JSON here contains no single
/// quotes, and any that did would be doubled for the SQL literal.
fn append_trusted_kind(
    client: &mut Client,
    agent: &str,
    session: &str,
    source: &str,
    kind: &Value,
) -> i64 {
    let json = kind.to_string().replace('\'', "''");
    client
        .query_one(
            &format!(
                "select out_id from spawn_append_trusted(\
                 '{agent}', '{session}', null, '{source}', null, '{json}'::jsonb)"
            ),
            &[],
        )
        .expect("append trusted event")
        .get(0)
}

/// RC6 (P0 regression behind `rsi/scenarios/059.sh` timing out at
/// `delivered`): the dispatcher's wake frontier
/// (`PostgresStore::dispatch_watermark`, `wake::DISPATCH_WATERMARK` and the
/// partial index `spawn_events_dispatch_watermark`) excludes ONLY P1
/// `node.heartbeat` samples and read-only external `agent.observed`
/// telemetry. The RC5 control-only `control_watermark` never moved on the
/// worker-turn events a local worker writes when its turn ends
/// (`observation.recorded`, `artifact.committed`, `turn.stopped`,
/// `command.finished`), so dispatch's `deliver::collect_reports` /
/// `ack::answers` never ran and the task stayed `delivered` until the
/// 150 s harness timeout. This pins both sides of the exact predicate.
#[test]
#[allow(clippy::too_many_lines)]
fn rc6_dispatch_watermark_filters_only_heartbeats_and_agent_observed() {
    let (store, schema, mut client) = rj_fixture("rc6_dispatch_wm");

    // The migration builds the backing partial index with the exact name and
    // leaves it valid (the concurrent build is part of `migrate`).
    let index_valid: bool = client
        .query_one(SQL_Q112, &[&schema.name()])
        .expect("the dispatch watermark index exists")
        .get(0);
    assert!(
        index_valid,
        "spawn_events_dispatch_watermark must be built and valid by migrate"
    );

    let wm0 = store.dispatch_watermark().expect("dispatch watermark");
    assert_eq!(wm0, 0, "a fresh schema's dispatch frontier is 0");

    // The two excluded high-frequency/read-only streams do NOT advance it.
    node_events(
        &mut client,
        &json!([{
            "name": "rc6n", "type": "node.heartbeat",
            "fields": {"seq": 1}, "key": "rc6n:heartbeat:1"
        }]),
    );
    let agent_observed_id = append_trusted_kind(
        &mut client,
        "agent_obs",
        "session_obs",
        "bridge",
        &json!({"name": "agent.observed", "detail": {"record": {"type": "external"}}}),
    );
    let wm_quiet = store.dispatch_watermark().expect("dispatch watermark");
    assert_eq!(
        wm_quiet, wm0,
        "node.heartbeat and agent.observed (id {agent_observed_id}) must not \
         advance dispatch_watermark"
    );
    // The unfiltered global frontier still includes those events for the
    // other steps (observer, residents, supervise).
    assert!(
        store.watermark().expect("global watermark") > wm_quiet,
        "the global frontier still moves on the filtered streams"
    );
    // The control-only watermark the RC5 gate used also stays put here: the
    // filtered streams are not control records either.
    assert_eq!(
        store.control_watermark().expect("control watermark"),
        0,
        "no control.recorded yet"
    );

    // Every event the dispatch Step must wake on advances the frontier, in
    // the order a delivered local worker's chain produces them after the
    // task's control assignment. Each append is its own committed statement,
    // so the frontier must name the newest matching id.
    let waking: [(&str, Value); 4] = [
        (
            "control.recorded",
            json!({"name": "control.recorded",
                   "detail": {"record": {"type": "task.assigned", "task": 1}}}),
        ),
        (
            "observation.recorded",
            json!({"name": "observation.recorded",
                   "detail": {"observation": {"summary": "c1 turn output"}}}),
        ),
        (
            "artifact.committed",
            json!({"name": "artifact.committed",
                   "detail": {"artifact": {"path": ".spawn/report.md"}}}),
        ),
        (
            "turn.stopped",
            json!({"name": "turn.stopped",
                   "detail": {"record": {"reason": "completed"}}}),
        ),
    ];
    let mut expected = wm_quiet;
    for (name, kind) in &waking {
        let (agent, session, source) = if *name == "control.recorded" {
            ("agent_control", "session_control", "control")
        } else {
            ("agent_c1", "session_c1", "observer")
        };
        let id = append_trusted_kind(&mut client, agent, session, source, kind);
        let wm = store
            .dispatch_watermark()
            .unwrap_or_else(|error| panic!("dispatch watermark after {name}: {error}"));
        assert!(
            wm > expected,
            "{name} (id {id}) must advance dispatch_watermark: {wm} > {expected}"
        );
        expected = wm;
    }

    // `command.finished` is recorded on the worker's session by the Bridge.
    let cmd_id = append_trusted_kind(
        &mut client,
        "agent_c1",
        "session_c1",
        "bridge",
        &json!({"name": "command.finished",
                "detail": {"command_id": "cmd-c1-1", "state": "finished"}}),
    );
    let wm_cmd = store.dispatch_watermark().expect("dispatch watermark");
    assert!(
        wm_cmd > expected,
        "command.finished (id {cmd_id}) must advance dispatch_watermark: {wm_cmd} > {expected}"
    );
    expected = wm_cmd;

    // Non-heartbeat node.recorded transitions (a node coming back, and a
    // remote-job transition) are control-stream facts dispatch must see.
    node_events(
        &mut client,
        &json!([
            {"name": "rc6n", "type": "node.back",
             "fields": {"seq": 2}, "key": "rc6n:back:1"},
            {"name": "rc6n", "type": "remote_job.queued",
             "fields": {"job_id": "rc6-job-1"}, "key": "rc6n:remote:1"}
        ]),
    );
    let wm_node = store.dispatch_watermark().expect("dispatch watermark");
    assert!(
        wm_node > expected,
        "non-heartbeat node.recorded (node.back / remote_job.*) must advance \
         dispatch_watermark: {wm_node} > {expected}"
    );

    // A further heartbeat after all the waking events leaves the frontier
    // exactly where the last non-heartbeat event put it: heartbeats never
    // move it backward or forward past a real event.
    node_events(
        &mut client,
        &json!([{
            "name": "rc6n", "type": "node.heartbeat",
            "fields": {"seq": 3}, "key": "rc6n:heartbeat:2"
        }]),
    );
    let wm_after_second_beat = store.dispatch_watermark().expect("dispatch watermark");
    assert_eq!(
        wm_after_second_beat, wm_node,
        "a later node.heartbeat must not advance dispatch_watermark"
    );
    // The RC5 control-only watermark has seen only the one raw
    // `control.recorded` so far: it stays far behind the dispatch frontier
    // that also carries the worker-turn events and the non-heartbeat node
    // transitions. That gap is the 059 stall — dispatch gated on the
    // control-only frontier never woke to collect the delivered report.
    let control_only = store.control_watermark().expect("control watermark");
    assert!(
        control_only < wm_after_second_beat,
        "control_watermark ({control_only}) must stay behind the dispatch \
         frontier ({wm_after_second_beat}) including the worker-turn events"
    );
    // A fresh control record after the heartbeat wakes the dispatch frontier
    // again, and the legacy control watermark keeps moving on its own stream.
    store
        .mission_add("RC6 control after heartbeat", &json!([]), "human")
        .expect("a mission records a control event");
    let wm_final = store.dispatch_watermark().expect("dispatch watermark");
    assert!(
        wm_final > wm_after_second_beat,
        "a control.recorded after heartbeats advances dispatch_watermark"
    );
    let control_final = store.control_watermark().expect("control watermark");
    assert!(
        control_final > control_only,
        "control_watermark remains intact for its control-only stream"
    );
}

// ── Stream A4 Scenario 6: gateway-restart sweep grace + queue admission ──

/// Count `node.recorded` v1 events of one fact `type` (e.g.
/// `node.restart_grace`, `node.lost`).
fn node_record_type_count(client: &mut Client, record_type: &str) -> i64 {
    count_sql(
        client,
        &format!("{record_type} record count"),
        SQL_Q113,
        &[&record_type],
    )
}

/// Age every node whose name starts with `prefix` to `age_ms` ago and (when
/// `job_id` is given) age that job's lease expiry to 1 ms ago, using the
/// server's own clock so the thresholds are exact relative to the sweep.
fn age_cohort(client: &mut Client, prefix: &str, age_ms: i64, job_id: Option<&str>) {
    client
        .batch_execute(&format!(
            "update spawn_node_state set last_beat_ms = spawn_now_ms() - {age_ms} \
             where name like '{prefix}%'"
        ))
        .expect("age the cohort heartbeats");
    if let Some(job_id) = job_id {
        client
            .batch_execute(&format!(
                "update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1 \
                 where job_id = '{job_id}'"
            ))
            .expect("age the lease expiry");
    }
}

/// A correlated majority cohort stalled inside the extra restart-grace band
/// (30 s < silent <= 90 s) is deferred: no node lost, no lease moved to
/// result_pending, no fence, and one `node.restart_grace` event + outcome
/// count. After every node reconnects the sweep is quiet; a cohort still
/// silent past the hard 90 s window takes the ordinary path (waiting then
/// lost then fenced), so genuine timeouts are not relaxed.
#[test]
fn a_correlated_gateway_restart_cohort_is_graced_then_reconnects_or_times_out() {
    let (db, _schema, mut client) = rj_fixture("rj_a4_restart_cohort");
    let job_id = "a4-cohort-job-0001";

    // Four active gate-capable nodes in c0, each with a fresh beat.
    let mut cohort_nodes: Vec<(String, String)> = Vec::new();
    for (i, seed) in (1..=4).zip([11u8, 12, 13, 14]) {
        let name = format!("a4n{i}");
        let node = enroll(&db, &name, seed, &json!({"pg": "16"}));
        beat_once(&db, &node, &boot(1), 1, &beat(&[], &[], 4, 262_144));
        cohort_nodes.push((name, node));
    }
    std::thread::sleep(std::time::Duration::from_millis(2));
    db.remote_job_enqueue(&job(
        job_id,
        &[("pg", "16")],
        &[("gate_sandbox", 1), ("tmpfs_mb", 20_480)],
    ))
    .expect("enqueue the cohort gate job");

    // a4n1 wins the grant at epoch 1.
    let (_first_name, first_node) = cohort_nodes[0].clone();
    let granted = beat_once(&db, &first_node, &boot(1), 2, &beat(&[], &[], 4, 262_144));
    assert_eq!(
        grants(&granted),
        [(job_id.to_string(), 1)],
        "a4n1 grants the job"
    );
    assert_eq!(state(&db, job_id).state(), RemoteJobState::Leased);

    // The gateway restart leaves the whole fleet ~45 s silent (past the 30 s
    // lost threshold, inside the 60 s extra band) and the one lease expired.
    age_cohort(&mut client, "a4n", 45_000, Some(job_id));

    let swept = db.node_sweep().expect("the restart-window sweep");
    assert_eq!(
        (swept.waiting, swept.fenced, swept.lost, swept.restart_grace),
        (0, 0, 0, 4),
        "the correlated cohort is deferred, not swept"
    );
    assert_eq!(
        state(&db, job_id).state(),
        RemoteJobState::Leased,
        "the deferred lease stays leased so the reconnect beat renews it"
    );
    assert_eq!(
        count_sql(&mut client, "no cohort node lost", SQL_Q114, &[]),
        0,
        "no cohort node is recorded lost during the grace band"
    );
    assert_eq!(
        node_record_type_count(&mut client, "node.restart_grace"),
        1,
        "one cohort restart-grace event is recorded"
    );
    assert_eq!(node_record_type_count(&mut client, "node.lost"), 0);

    // The gateway is back: all four nodes reconnect with fresh beats; a4n1
    // still holds the running job in its `leases`.
    let held = beat(&[(job_id.to_string(), 1)], &[], 2, 262_144);
    let reconnect = beat_once(&db, &first_node, &boot(1), 3, &held);
    assert!(
        reconnect["renewed"].as_array().is_some_and(|arr| arr
            .iter()
            .any(|r| r["job_id"] == job_id && r["lease_epoch"] == 1)),
        "the reconnect beat renews the still-held lease: {reconnect}"
    );
    for (idx, (_name, node)) in cohort_nodes.iter().enumerate().skip(1) {
        let seq = 2 + i64::try_from(idx).expect("the small cohort index fits i64");
        let answer = beat_once(&db, node, &boot(1), seq, &beat(&[], &[], 4, 262_144));
        assert_eq!(answer["ok"], true, "node {idx} reconnects: {answer}");
    }
    let quiet = db.node_sweep().expect("post-reconnect sweep");
    assert_eq!(
        (quiet.waiting, quiet.fenced, quiet.lost, quiet.restart_grace),
        (0, 0, 0, 0),
        "fresh beats clear the cohort"
    );

    // A genuine long outage past the hard band (120 s > 30 + 60) is swept
    // on the ordinary timeout: the expired lease waits, the cohort is lost.
    age_cohort(&mut client, "a4n", 120_000, Some(job_id));
    let hard = db.node_sweep().expect("hard-window sweep");
    assert_eq!(
        (hard.waiting, hard.fenced, hard.lost, hard.restart_grace),
        (1, 0, 4, 0),
        "the hard backstop moves the lease and records the cohort lost"
    );
    assert_eq!(state(&db, job_id).state(), RemoteJobState::ResultPending);

    // Once the result_pending grace (30 s) also lapses, the live lease is
    // fenced and the gate job returns to the queue (attempts 1 < max 2).
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set grace_until_ms = 1 where job_id = '{job_id}'"
        ))
        .expect("age the result grace");
    let fenced = db.node_sweep().expect("fence sweep");
    assert_eq!((fenced.waiting, fenced.fenced, fenced.lost), (0, 1, 0));
    assert_eq!(
        state(&db, job_id).state(),
        RemoteJobState::Queued,
        "the fenced gate job is requeued for another node"
    );
}

/// A single isolated stale node does NOT qualify for the correlated cohort
/// grace: it is recorded lost at the ordinary 30 s threshold even when its
/// silence is inside the extra band. Genuine per-node crash timeouts are not
/// relaxed by the restart tolerance.
#[test]
fn an_isolated_stale_node_is_lost_at_the_ordinary_threshold() {
    let (store, _schema, mut client) = rj_fixture("rj_a4_isolated");
    let iso_a = enroll(&store, "isoA", 21, &json!({"pg": "16"}));
    let iso_b = enroll(&store, "isoB", 22, &json!({"pg": "16"}));
    beat_once(&store, &iso_a, &boot(1), 1, &beat(&[], &[], 4, 262_144));
    beat_once(&store, &iso_b, &boot(1), 1, &beat(&[], &[], 4, 262_144));

    // Only isoA is 45 s silent (inside the band); isoB is fresh.
    client.batch_execute(SQL_Q115).expect("age isoA");
    let swept = store.node_sweep().expect("sweep");
    assert_eq!(
        (swept.waiting, swept.fenced, swept.lost, swept.restart_grace),
        (0, 0, 1, 0),
        "an isolated stale node uses the strict 30 s lost timeout"
    );
    assert_eq!(count_sql(&mut client, "isoA lost", SQL_Q116, &[]), 1);
    assert_eq!(count_sql(&mut client, "isoB not lost", SQL_Q117, &[]), 0);
    assert_eq!(node_record_type_count(&mut client, "node.restart_grace"), 0);
}

/// Beat-side reconciliation: a sweep that prematurely moved a still-running
/// lease to `result_pending` during the gateway outage is undone by the
/// node's reconnect beat listing the job in `leases` at the same epoch: the
/// job returns to `leased` with a fresh expiry and null grace, so the grace
/// timer cannot fence a live job (the N252 12:14 "1 fenced 35 s later"
/// defect).
#[test]
fn a_reconnecting_beat_reconciles_a_premature_result_pending_lease() {
    let (db, _schema, mut client) = rj_fixture("rj_a4_reconcile");
    let job_id = "a4-recon-job-001";
    let node = enroll(&db, "nrc", 31, &json!({"pg": "16"}));
    db.remote_job_enqueue(&job(
        job_id,
        &[("pg", "16")],
        &[("gate_sandbox", 1), ("tmpfs_mb", 20_480)],
    ))
    .expect("enqueue");
    let granted = beat_once(&db, &node, &boot(1), 1, &beat(&[], &[], 4, 262_144));
    assert_eq!(grants(&granted), [(job_id.to_string(), 1)]);

    // The sweep's premature transition (lease expired while the gateway was
    // down): result_pending with a fresh grace deadline.
    client
        .batch_execute(&format!(
            "update spawn_remote_jobs set state = 'result_pending', \
             grace_until_ms = spawn_now_ms() + 30000 where job_id = '{job_id}'"
        ))
        .expect("simulate the sweep transition");
    assert_eq!(state(&db, job_id).state(), RemoteJobState::ResultPending);

    // The node reconnects and reports the job as still held/running.
    let answer = beat_once(
        &db,
        &node,
        &boot(1),
        2,
        &beat(&[(job_id.to_string(), 1)], &[], 2, 262_144),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(
        answer["renewed"].as_array().is_some_and(|arr| arr
            .iter()
            .any(|r| r["job_id"] == job_id && r["lease_epoch"] == 1)),
        "the reconciled lease is renewed: {answer}"
    );
    let row = state(&db, job_id);
    assert_eq!(
        row.state(),
        RemoteJobState::Leased,
        "the live job is back to leased"
    );
    let grace: Option<i64> = sql_scalar(&mut client, "grace cleared", SQL_Q118, &[&job_id]);
    assert_eq!(grace, None, "the premature grace timer is cleared");
    let expiry: i64 = sql_scalar(&mut client, "lease renewed", SQL_Q119, &[&job_id]);
    assert!(expiry > 0, "the lease expiry is renewed");

    // A sweep now has nothing to fence or wait on.
    let swept = db.node_sweep().expect("sweep after reconciliation");
    assert_eq!((swept.waiting, swept.fenced, swept.lost), (0, 0, 0));
}

/// Fetch the single `spawn_remote_queue_blockers()` report for `job_id`.
fn blocker_report(store: &PostgresStore, job_id: &str) -> Value {
    let rows = store.queue_admission_blockers().expect("queue blockers");
    rows.into_iter()
        .find(|row| row["job_id"].as_str() == Some(job_id))
        .unwrap_or_else(|| panic!("a blocker report for {job_id}"))
}

/// The T10/T14 scenario: an agent job carrying a context pack is past its
/// queue deadline with zero attempts while every active node omits
/// `versions["context-pack"]="1"`; the diagnostic names exactly that closed
/// blocker instead of a generic stall.
#[test]
fn queue_blocker_names_missing_context_pack_capability() {
    let (store, _schema, mut client) = rj_fixture("rj_a4_block_ctx");
    // A Phase-2A-runtime-2 node with the jail and engine pool but NO
    // context-pack version (the live T10/T14 fleet shape).
    let node = enroll_with(&store, "oldctx", 41, &agent_spec_without_pack("oldctx"));
    assert_eq!(
        idle_beat(&store, &node, 1)["ok"],
        true,
        "the old node beats"
    );

    let mut job = agent_job("a4-ctx-job-001", None);
    // A valid runtime-2 context-pack pairing: the inputs digest is exactly
    // `sha256:` + 64 lowercase hex and one context_pack artifact names the
    // same digest with a positive size and an https URL (the enqueue
    // validator enforces the pairing).
    let ctx_digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    job.spec["inputs"]["context_digest"] = json!(ctx_digest);
    job.spec["artifact_urls"] = json!([{
        "role": "context_pack",
        "digest": ctx_digest,
        "size": 4096,
        "url": "https://example.invalid/a4-context.pack",
    }]);
    store
        .remote_job_enqueue(&job)
        .expect("enqueue the context agent job");
    expire_queue_deadline(&mut client, "a4-ctx-job-001").expect("expire the queue deadline");

    let report = blocker_report(&store, "a4-ctx-job-001");
    assert_eq!(report["attempts"], 0);
    assert_eq!(report["active_nodes"], 1);
    assert_eq!(report["runnable_nodes"], 1);
    assert_eq!(report["blocker"]["kind"], "missing_version_capability");
    assert_eq!(report["blocker"]["capability"], "context-pack");
    assert_eq!(report["blocker"]["required"], "1");
    let detail = report["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("context-pack") && detail.contains('1'),
        "the detail names context-pack=1: {detail}"
    );
}

/// The other closed blocker domains each classify cleanly: no active node,
/// all nodes drained/lost, a missing explicit hold, and a missing engine
/// capacity pool.
#[test]
fn queue_blocker_covers_no_nodes_fault_drained_missing_hold_and_capacity() {
    // No active nodes at all.
    let (db, _schema, mut client) = rj_fixture("rj_a4_block_none");
    let job = agent_job("a4-none-job-001", None);
    db.remote_job_enqueue(&job).expect("enqueue");
    expire_queue_deadline(&mut client, "a4-none-job-001").expect("expire");
    let report = blocker_report(&db, "a4-none-job-001");
    assert_eq!(report["blocker"]["kind"], "no_active_nodes");

    // The only node is drained: HostFaultOrDrained.
    let (db, _schema, mut client) = rj_fixture("rj_a4_block_drain");
    enroll_with(&db, "drn", 42, &agent_spec("drn"));
    db.remote_job_enqueue(&agent_job("a4-drn-job-001", None))
        .expect("enqueue");
    client.batch_execute(SQL_Q120).expect("drain and expire");
    let report = blocker_report(&db, "a4-drn-job-001");
    assert_eq!(report["blocker"]["kind"], "host_fault_or_drained");
    assert_eq!(report["active_nodes"], 1);
    assert_eq!(report["runnable_nodes"], 0);

    // A required custom hold no node carries: MissingHold.
    let (db, _schema, mut client) = rj_fixture("rj_a4_block_hold");
    enroll_with(&db, "holdn", 43, &agent_spec("holdn"));
    let mut job = agent_job("a4-hold-job-01", None);
    job.requires = BTreeMap::from([("registry".to_string(), "R1".to_string())]);
    db.remote_job_enqueue(&job).expect("enqueue");
    expire_queue_deadline(&mut client, "a4-hold-job-01").expect("expire");
    let report = blocker_report(&db, "a4-hold-job-01");
    assert_eq!(report["blocker"]["kind"], "missing_hold");
    assert_eq!(report["blocker"]["key"], "registry");
    assert_eq!(report["blocker"]["required"], "R1");

    // A node with every version/jail gate but no agent_claude pool:
    // InsufficientCapacity.
    let (db, _schema, mut client) = rj_fixture("rj_a4_block_cap");
    let mut no_engine = agent_spec("nocapn");
    no_engine["capacities_total"] = json!({"gate_sandbox": 12});
    enroll_with(&db, "nocapn", 44, &no_engine);
    db.remote_job_enqueue(&agent_job("a4-cap-job-001", None))
        .expect("enqueue");
    expire_queue_deadline(&mut client, "a4-cap-job-001").expect("expire");
    let report = blocker_report(&db, "a4-cap-job-001");
    assert_eq!(report["blocker"]["kind"], "insufficient_capacity");
    assert_eq!(report["blocker"]["resource"], "agent_claude");
}

/// The diagnostic only reports the silent case: a job still inside its queue
/// wait, or one that already has an attempt (was granted/requeued), is not a
/// zero-attempt admission blocker.
#[test]
fn queue_blockers_skip_fresh_and_attempted_jobs() {
    let (store, _schema, mut client) = rj_fixture("rj_a4_block_filter");
    enroll_with(&store, "freshn", 45, &agent_spec("freshn"));
    // Fresh deadline (default 30 s future): not reported.
    store
        .remote_job_enqueue(&agent_job("a4-fresh-job-01", None))
        .expect("enqueue fresh");
    // Past deadline but attempts = 1 (already leased once): not reported.
    store
        .remote_job_enqueue(&agent_job("a4-tried-job-01", None))
        .expect("enqueue tried");
    client.batch_execute(SQL_Q121).expect("age the tried job");
    let rows = store.queue_admission_blockers().expect("blockers");
    assert!(
        rows.is_empty(),
        "only expired attempts=0 queued agent jobs are reported: {rows:?}"
    );
}

/// `labels` as a job's `required_labels`.
fn labels_of(labels: &[&str]) -> Vec<String> {
    labels.iter().map(ToString::to_string).collect()
}

/// A mission's `node_labels`, a gate job's `required_labels`, bind in
/// `spawn_node_admits` before the beat's `limit 32` cut: a node missing one
/// is never leased the job nor asked to sync its holds; a node with all of
/// them leases it; a job without labels goes to any node. The enqueue keeps
/// them canonical and refuses what is not a node label.
#[test]
fn required_labels_place_gate_jobs_only_on_nodes_advertising_every_label() {
    let (store, _schema, mut client) = rj_fixture("rj_required_labels_gate");
    let gated = "gate-labels-0001";
    let mut labelled = job(gated, &[("registry", "r1")], &[("gate_sandbox", 1)]);
    labelled.required_labels = labels_of(&["linux", "data:langlogic", "linux"]);
    store.remote_job_enqueue(&labelled).expect("a labelled job");
    let stored: Value = sql_scalar(&mut client, "its labels", SQL_Q122, &[&gated]);
    assert_eq!(stored, json!(["data:langlogic", "linux"]), "canonical");
    let mut bad = job("gate-labels-bad1", &[], &[("gate_sandbox", 1)]);
    bad.required_labels = labels_of(&["Data"]);
    assert!(store.remote_job_enqueue(&bad).is_err(), "not a node label");

    let body = beat(&[], &[], 4, 262_144);
    let holds = json!({"registry": "r1"});
    let plain = enroll_label_worker(&store, "plain", 51, &json!(["linux", "x86_64"]), &holds);
    let partial = enroll_label_worker(&store, "partial", 52, &json!(["linux"]), &json!({}));
    for node in [&plain, &partial] {
        let answer = beat_once(&store, node, &boot(1), 1, &body);
        assert_eq!(grants(&answer), [], "{node} lacks a label: {answer}");
        assert_eq!(answer["need_sync"], json!({}), "{node}: {answer}");
    }
    // A job without labels is any node's.
    let anywhere = "gate-labels-any1";
    store
        .remote_job_enqueue(&job(anywhere, &[], &[("gate_sandbox", 1)]))
        .expect("an unlabelled job");
    let answer = beat_once(&store, &plain, &boot(1), 2, &body);
    assert_eq!(grants(&answer), [(anywhere.to_string(), 1)], "{answer}");

    let full = enroll_label_worker(
        &store,
        "full",
        53,
        &json!(["data:langlogic", "linux", "x86_64"]),
        &holds,
    );
    let answer = beat_once(&store, &full, &boot(1), 1, &body);
    assert_eq!(grants(&answer), [(gated.to_string(), 1)], "{answer}");
}

/// The same clause binds agent jobs, and a recovery keeps the old job's
/// labels: a pin onto a node without them is `ineligible_target`, and the
/// successor still requires them.
#[test]
fn required_labels_place_agent_jobs_and_survive_recovery() {
    let (store, _schema, mut client) = rj_fixture("rj_required_labels_agent");
    let plain = enroll_with(&store, "plain", 54, &agent_spec("plain"));
    let mut spec = agent_spec("lab");
    spec["labels"] = json!(["data:langlogic", "sandbox:namespace"]);
    let lab = enroll_with(&store, "lab", 55, &spec);
    let first = "agent-labels-0001";
    let mut agent = agent_job(first, None);
    agent.required_labels = labels_of(&["data:langlogic"]);
    store
        .remote_job_enqueue(&agent)
        .expect("a labelled agent job");

    let answer = idle_beat(&store, &plain, 1);
    assert_eq!(granted_costs(&answer), [], "{answer}");
    assert_eq!(answer["need_sync"], json!({}), "{answer}");
    assert_eq!(
        grants(&idle_beat(&store, &lab, 1)),
        [(first.to_string(), 1)]
    );
    r2_checkpoint(&store, &lab, first, 1, 1, "labels");

    let next = "agent-labels-0002";
    let refused = store
        .remote_job_recover(first, next, Some(&plain), &json!({}))
        .expect("a recovery answer");
    assert_eq!(refused["error"], "ineligible_target", "{refused}");
    assert!(store.remote_job(next).expect("read").is_none());
    let recovered = store
        .remote_job_recover(first, next, None, &json!({}))
        .expect("a recovery answer");
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(
        r2_job_json(&mut client, next)["required_labels"],
        json!(["data:langlogic"])
    );
    assert_eq!(grants(&idle_beat(&store, &plain, 2)), [], "still labelled");
}

/// An expired agent job no runnable node can take for its labels is
/// blocked on the first label no node advertises, or, when each is on some
/// node and none holds all, on all of them.
#[test]
fn queue_blocker_names_a_missing_node_label() {
    let expired = |store: &PostgresStore, schema: &str, id: &str, labels: &[&str]| {
        let mut agent = agent_job(id, None);
        agent.required_labels = labels_of(labels);
        store.remote_job_enqueue(&agent).expect("enqueue");
        expire_queue_deadline(&mut admin(schema), id).expect("expire");
        blocker_report(store, id)
    };
    let (one, schema) = store("rj_block_label");
    enroll_with(&one, "blk", 56, &agent_spec("blk"));
    let report = expired(
        &one,
        &schema,
        "a4-label-job-01",
        &["sandbox:namespace", "data:langlogic"],
    );
    assert_eq!(
        report["blocker"],
        json!({"kind": "missing_label", "label": "data:langlogic"})
    );
    assert_eq!(
        report["detail"],
        "no runnable node advertises required label data:langlogic"
    );

    let (two, schema_two) = store("rj_block_labels");
    for (name, seed, label) in [("blka", 57, "data:a"), ("blkb", 58, "data:b")] {
        let mut spec = agent_spec(name);
        spec["labels"] = json!([label, "sandbox:namespace"]);
        enroll_with(&two, name, seed, &spec);
    }
    let report = expired(&two, &schema_two, "a4-label-job-02", &["data:b", "data:a"]);
    assert_eq!(
        report["blocker"],
        json!({"kind": "missing_label", "label": "data:a,data:b"})
    );
}

/// The excluded (fault/grant_lost) node that DOES serve the requested model
/// must be ignored, so the one eligible node's engine_models mismatch is named
/// `missing_hold/engine_model` instead of the diagnostic emitting `null`.
#[test]
fn queue_blocker_excluded_nodes_and_engine_models_mismatch() {
    let (store, _schema, mut client) = rj_fixture("rj_block_excl_model");

    // Excluded node: it serves `agy-model-x` (the trap the old query counted).
    let mut serves = agent_spec("emgood");
    serves["capacities_total"] = json!({"gate_sandbox": 12, "agent_claude": 8, "agent_agy": 4});
    serves["engine_models"] = json!({"agy": ["agy-model-x"]});
    let good = enroll_with(&store, "emgood", 61, &serves);

    // Eligible node: agy capacity but an engine_models array that omits x.
    let mut mismatches = agent_spec("embad");
    mismatches["capacities_total"] = json!({"gate_sandbox": 12, "agent_claude": 8, "agent_agy": 4});
    mismatches["engine_models"] = json!({"agy": ["agy-model-other"]});
    enroll_with(&store, "embad", 62, &mismatches);

    let mut job = agent_job("a4-em-job-001", None);
    job.spec["inputs"]["engine"] = json!("agy");
    job.spec["inputs"]["model"] = json!("agy-model-x");
    job.cost = BTreeMap::from([
        ("agent_agy".to_string(), 1),
        ("tmpfs_mb".to_string(), 32_768),
    ]);
    store
        .remote_job_enqueue(&job)
        .expect("enqueue agy model job");

    let jid = "a4-em-job-001";
    client
        .execute(SQL_Q123, &[&good, &jid])
        .expect("exclude the serving node and expire the deadline");

    let report = blocker_report(&store, jid);
    assert_eq!(report["blocker"]["kind"], "missing_hold", "{report}");
    assert_eq!(report["blocker"]["key"], "engine_model");
    assert_eq!(report["blocker"]["required"], "agy/agy-model-x");
}

/// Every runnable node is in the job's `excluded_nodes` (or pinned away):
/// classify host_fault_or_drained with the exclusion detail, not `null`.
#[test]
fn queue_blocker_all_runnable_nodes_excluded_reports_host_fault() {
    let (store, _schema, mut client) = rj_fixture("rj_block_excl_all");
    let node = enroll_with(&store, "exall", 63, &agent_spec("exall"));
    let jid = "a4-exall-job-01";
    store
        .remote_job_enqueue(&agent_job(jid, None))
        .expect("enqueue");
    client
        .execute(SQL_Q123, &[&node, &jid])
        .expect("exclude the only node and expire");

    let report = blocker_report(&store, jid);
    assert_eq!(
        report["blocker"]["kind"], "host_fault_or_drained",
        "{report}"
    );
    assert_eq!(report["active_nodes"], 1);
    assert_eq!(report["runnable_nodes"], 1);
    assert!(
        report["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("excluded"),
        "the detail names exclusion: {report}"
    );
}

/// A queued job left behind by a `cancelled` mission task is an orphan and is
/// hidden from the blocker report; the same job attached to an active task
/// state (`assigned`) is still reported.
#[test]
fn queue_blocker_hides_job_of_terminal_mission_task() {
    let (store, _schema, mut client) = rj_fixture("rj_block_terminal_task");
    enroll_with(&store, "termn", 64, &agent_spec("termn"));
    let mission = add_mission(&store, "term", &json!(["/srv/term.git"])).expect("a mission");
    client
        .batch_execute(&format!(
            "insert into mission_tasks \
                (id, mission_id, kind, agent_id, session_id, brief, state, \
                 created_by, created_at_ms, updated_at_ms) \
             values (42, {mission}, 'ephemeral', 'a', 's', 'b', 'cancelled', \
                     'human', 1, 1), \
                    (43, {mission}, 'ephemeral', 'a', 's', 'b', 'assigned', \
                     'human', 1, 1)"
        ))
        .expect("terminal and active tasks");

    let cancelled = "a4-term-cancel-01";
    store
        .remote_job_enqueue(&agent_job(cancelled, None))
        .expect("the orphaned cancelled-task job");
    let mut active = agent_job("a4-term-active-01", None);
    active.task_id = Some(43);
    store
        .remote_job_enqueue(&active)
        .expect("the active-task job");
    client.batch_execute(SQL_Q124).expect("expire both");

    let rows = store.queue_admission_blockers().expect("blockers");
    assert!(
        rows.iter().all(|row| row["job_id"] != cancelled),
        "the cancelled task's orphaned job is hidden: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row["job_id"] == "a4-term-active-01"),
        "the active task's job is still reported: {rows:?}"
    );
}

/// A fully placeable expired job reports the closed `ready` blocker object,
/// never JSON `null` (the CLI relies on the tagged ADT).
#[test]
fn queue_blocker_ready_when_placeable_emits_ready_not_null() {
    let (store, _schema, mut client) = rj_fixture("rj_block_ready");
    let node = enroll_with(&store, "rdyn", 65, &agent_spec("rdyn"));
    assert_eq!(
        idle_beat(&store, &node, 1)["ok"],
        true,
        "the ready node beats"
    );
    let jid = "a4-ready-job-01";
    store
        .remote_job_enqueue(&agent_job(jid, None))
        .expect("enqueue a placeable job");
    expire_queue_deadline(&mut client, jid).expect("expire the deadline");

    let report = blocker_report(&store, jid);
    assert_eq!(report["blocker"]["kind"], "ready", "{report}");
}

/// [`agent_spec`] of a node advertising the mission label `data:langlogic`
/// alongside the namespace-sandbox label every unattended agent node needs.
fn labelled_agent_spec(name: &str) -> Value {
    let mut spec = agent_spec(name);
    spec["labels"] = json!(["data:langlogic", "sandbox:namespace"]);
    spec
}

/// Lease the sole queued job on `node` at `seq`, complete it and fault it at
/// that epoch with `evidence`, `strike` and `next`; returns the epoch and the
/// judgement. The labelled-fault tests all judge one completion this way.
fn fault_the_lease(
    store: &PostgresStore,
    node: &str,
    seq: i64,
    id: &str,
    evidence: &str,
    strike: bool,
    next: FaultNext,
) -> (i64, FaultOutcome) {
    let answer = idle_beat(store, node, seq);
    let granted = grants(&answer);
    let [(granted_id, epoch)] = granted.as_slice() else {
        panic!("one grant of {id}: {answer}");
    };
    assert_eq!(granted_id.as_str(), id, "{answer}");
    complete(store, node, id, *epoch);
    let outcome = store
        .remote_job_fault(id, *epoch, evidence, strike, next)
        .expect("the fault is judged");
    (*epoch, outcome)
}

/// Fault the leased job once at seq 1, non-strike, Queued; folds the
/// repeated `fault_the_lease(.., 1, id, evidence, false, FaultNext::Queued)`.
fn fault_queued(
    store: &PostgresStore,
    node: &str,
    id: &str,
    evidence: &str,
) -> (i64, FaultOutcome) {
    fault_the_lease(store, node, 1, id, evidence, false, FaultNext::Queued)
}

/// Queue starvation (production: an orb task stranded in `queued` with
/// `n252` excluded): the only active node advertising a job's
/// `required_labels` faults it, so the node is excluded and no node can ever
/// be leased the job again. The fault must dead-letter it at once instead of
/// stranding it in `queued` (the queue-deadline diagnostic only reads
/// `attempts = 0` requeues, and this one keeps its attempt).
#[test]
fn a_labelled_job_is_dead_lettered_when_its_only_labelled_node_faults() {
    let (store, _schema, mut client) = rj_fixture("rj_fault_label_dead");
    let node = enroll_with(&store, "llab", 71, &labelled_agent_spec("llab"));
    let id = "agent-label-fault-0001";
    let mut agent = agent_job(id, None);
    agent.required_labels = labels_of(&["data:langlogic"]);
    store
        .remote_job_enqueue(&agent)
        .expect("a labelled agent job");

    let (_, outcome) = fault_queued(&store, &node, id, "wrapper_error");
    assert_eq!(outcome.next(), Some(FaultNext::DeadLetter), "{outcome:?}");
    let row = state(&store, id);
    assert_eq!(row.state(), RemoteJobState::DeadLetter);
    assert_eq!(
        row.attempts, 1,
        "the first attempt does not exhaust max_attempts = 2"
    );
    assert_eq!(row.excluded_nodes, vec![node.clone()]);
    let raw = r2_job_json(&mut client, id);
    assert_eq!(raw["state"], json!("dead_letter"));
    assert_eq!(raw["node_id"], json!(node), "the ledger keeps its node");
}

/// The same job with a second labelled node fails over: the first fault
/// keeps it `queued` (the other node can take it) and only the second
/// fault, which leaves no eligible labelled node, dead-letters it. The
/// attempt budget is three, so the second fault still has an attempt left:
/// the dead letter is the label rule's, not attempt exhaustion.
#[test]
fn a_labelled_job_fails_over_once_and_dead_letters_when_the_last_node_faults() {
    let (store, _schema, mut client) = rj_fixture("rj_fault_label_two");
    let first = enroll_with(&store, "lfirst", 72, &labelled_agent_spec("lfirst"));
    let second = enroll_with(&store, "lsecond", 73, &labelled_agent_spec("lsecond"));
    let id = "agent-label-fault-0002";
    let mut agent = agent_job(id, None);
    agent.required_labels = labels_of(&["data:langlogic"]);
    agent.max_attempts = Some(3);
    store
        .remote_job_enqueue(&agent)
        .expect("a labelled agent job");

    let (_, outcome) = fault_queued(&store, &first, id, "wrapper_error");
    assert_eq!(outcome.next(), Some(FaultNext::Queued), "{outcome:?}");
    let row = state(&store, id);
    assert_eq!(row.state(), RemoteJobState::Queued);
    assert_eq!(row.excluded_nodes, vec![first.clone()]);

    // The second labelled node still admits it, and its fault excludes the
    // last holder of the label.
    let (_, outcome) = fault_queued(&store, &second, id, "wrapper_error");
    assert_eq!(outcome.next(), Some(FaultNext::DeadLetter), "{outcome:?}");
    let row = state(&store, id);
    assert_eq!(row.state(), RemoteJobState::DeadLetter);
    assert_eq!(row.attempts, 2, "max_attempts = 3 was not exhausted");
    let mut excluded = row.excluded_nodes.clone();
    excluded.sort();
    let mut expected = vec![first.clone(), second.clone()];
    expected.sort();
    assert_eq!(excluded, expected);
    assert_eq!(r2_job_json(&mut client, id)["state"], json!("dead_letter"));
}

/// A gate job carries `required_labels` too (`spawn_node_admits` applies
/// them to every kind): with its only labelled node excluded it goes
/// `fallback_local`, never stranded in `queued`.
#[test]
fn a_labelled_gate_job_falls_back_locally_when_its_only_labelled_node_faults() {
    let (store, _schema, mut client) = rj_fixture("rj_fault_label_gate");
    let node = enroll_label_worker(
        &store,
        "glab",
        74,
        &json!(["data:langlogic", "linux", "x86_64"]),
        &json!({}),
    );
    let id = "gate-label-fault-0001";
    let mut gate = job(id, &[], &[("gate_sandbox", 1)]);
    gate.required_labels = labels_of(&["data:langlogic"]);
    store
        .remote_job_enqueue(&gate)
        .expect("a labelled gate job");

    let answer = gate_min_beat(&store, &node, 1);
    let granted = grants(&answer);
    let [(granted_id, epoch)] = granted.as_slice() else {
        panic!("one gate grant: {answer}");
    };
    assert_eq!(granted_id.as_str(), id);
    complete(&store, &node, id, *epoch);
    let outcome = store
        .remote_job_fault(id, *epoch, "hook_failed", false, FaultNext::Queued)
        .expect("the fault is judged");
    assert_eq!(
        outcome.next(),
        Some(FaultNext::FallbackLocal),
        "{outcome:?}"
    );
    let row = state(&store, id);
    assert_eq!(row.state(), RemoteJobState::FallbackLocal);
    assert_eq!(row.excluded_nodes, vec![node.clone()]);
    assert_eq!(
        r2_job_json(&mut client, id)["node_id"],
        json!(node),
        "fallback_local keeps the finishing node"
    );
}

/// A graceful cooperative drain is not an exclusion: the draining node
/// returns after its upgrade, so the labelled job stays `queued` with the
/// node still eligible (`excluded_nodes` empty) and its attempt refunded.
#[test]
fn a_labelled_job_requeued_by_a_graceful_drain_keeps_its_node() {
    let (store, _schema, mut client) = rj_fixture("rj_fault_label_drain");
    let node = enroll_with(&store, "ldrain", 75, &labelled_agent_spec("ldrain"));
    let id = "agent-label-fault-0003";
    let mut agent = agent_job(id, None);
    agent.required_labels = labels_of(&["data:langlogic"]);
    store
        .remote_job_enqueue(&agent)
        .expect("a labelled agent job");

    let (_, outcome) = fault_queued(&store, &node, id, "agent_drained");
    assert_eq!(outcome.next(), Some(FaultNext::Queued), "{outcome:?}");
    let row = state(&store, id);
    assert_eq!(row.state(), RemoteJobState::Queued);
    assert_eq!(
        row.excluded_nodes,
        Vec::<String>::new(),
        "a drain never excludes the draining node"
    );
    assert_eq!(row.attempts, 0, "the claim's attempt is refunded");
    let raw = r2_job_json(&mut client, id);
    assert_eq!(raw["node_id"], Value::Null);
    assert_eq!(raw["drain_refunds"], json!(1));

    // The node returns active and takes the job again at the next epoch.
    let answer = idle_beat(&store, &node, 2);
    let granted = grants(&answer);
    let [(granted_id, _)] = granted.as_slice() else {
        panic!("the undrained node re-grants the job: {answer}");
    };
    assert_eq!(granted_id.as_str(), id);
}
/// #748: `home_remote_agents` projects leased/queued agent jobs with the
/// mission task's authoritative agent/session, text and resident name.
#[test]
fn active_remote_agents_carry_mission_identity_and_queue_state() {
    let (store, _schema, mut client) = rj_fixture("rj_active_work_748");
    let mut exec = |sql: &str| client.execute(sql, &[]).expect("seed");
    exec("insert into mission_missions (id, text, origin, sources, state, created_at_ms, updated_at_ms)
          values (5, 'Langlogic: live attribution', 'test', '[\"spawn\"]'::jsonb, 'active', 1, 2)");
    exec("insert into mission_residents (name, agent_id, session_id, charter, state, proposed_by, created_at_ms, updated_at_ms)
          values ('langlogic', 'agent_resident_langlogic', 'session_resident_langlogic', 'c', 'approved', 'h', 1, 2)");
    exec("insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, state, created_by, created_at_ms, updated_at_ms, objective)
          values (97, 5, 'resident', 'agent_resident_langlogic', 'agent-2f6164753acc-4b00wgps',
                  'Objective 3: Ship live agent visibility', 'delivered', 'h', 1, 2, 3)");
    exec("insert into mission_missions (id, text, origin, sources, state, created_at_ms, updated_at_ms)
          values (1, 'Green reflink: batch', 'test', '[]'::jsonb, 'active', 1, 2)");
    exec("insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, state, created_by, created_at_ms, updated_at_ms)
          values (95, 1, 'ephemeral', 'agent_worker_main_green_reflink_95', 'agent_worker_main_green_reflink_95',
                  'Goal: green reflink worker', 'assigned', 'h', 1, 2)");

    let mut resident = agent_job("agent-748-langlogic-01", None);
    resident.mission_id = Some(5);
    resident.task_id = Some(97);
    resident.spec["inputs"]["model"] = json!("claude-opus-5-5");
    store
        .remote_job_enqueue(&resident)
        .expect("enqueue resident");
    let node = enroll_with(&store, "n252", 41, &agent_spec("n252"));
    assert_eq!(granted_costs(&idle_beat(&store, &node, 1)).len(), 1);

    let mut worker = agent_job("agent-748-worker-02", None);
    worker.mission_id = Some(1);
    worker.task_id = Some(95);
    store.remote_job_enqueue(&worker).expect("enqueue worker");

    // An orphan queued job whose task was cancelled is a zombie and must be
    // hidden from Home/Fleet, not drawn as a queued thread (#748).
    exec("insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, state, created_by, created_at_ms, updated_at_ms)
          values (96, 1, 'ephemeral', 'agent_worker_zombie_94', 'agent_worker_zombie_94',
                  'stale reflink', 'cancelled', 'h', 1, 2)");
    let mut zombie = agent_job("agent-748-zombie-03", None);
    zombie.mission_id = Some(1);
    zombie.task_id = Some(96);
    store.remote_job_enqueue(&zombie).expect("enqueue zombie");

    let arr = store
        .home_remote_agents()
        .expect("read")
        .as_array()
        .cloned()
        .expect("array");
    assert_eq!(arr.len(), 2, "{arr:?}");
    let leased = arr
        .iter()
        .find(|r| r["job_id"] == json!("agent-748-langlogic-01"))
        .expect("leased");
    assert_eq!(leased["state"], "leased");
    assert_eq!(leased["agent_id"], "agent_resident_langlogic");
    assert_eq!(leased["session_id"], "agent-2f6164753acc-4b00wgps");
    assert_eq!(leased["node"], "n252");
    assert_eq!(leased["model"], "claude-opus-5-5");
    assert_eq!(leased["resident_name"], "langlogic");
    assert_eq!(leased["mission_text"], "Langlogic: live attribution");
    assert!(leased["leased_at_ms"].is_i64());
    let queued = arr
        .iter()
        .find(|r| r["job_id"] == json!("agent-748-worker-02"))
        .expect("queued");
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["agent_id"], "agent_worker_main_green_reflink_95");
    assert!(queued["node"].is_null() && queued["resident_name"].is_null());
    assert!(queued["leased_at_ms"].is_null() && queued["enqueued_at_ms"].is_i64());
    assert!(
        arr.iter()
            .all(|r| r["job_id"] != json!("agent-748-zombie-03")),
        "cancelled-task queued job must be hidden: {arr:?}"
    );
}

#[test]
fn leased_agent_supersedes_an_ended_session_and_loses_its_vouch_when_fenced() {
    let (store, _schema, mut client) = rj_fixture("rj_authority");
    let node = enroll_with(&store, "n252", 61, &agent_spec("n252"));
    let mission = add_mission(&store, "work", &json!([])).unwrap();
    client.batch_execute(&format!(
        "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
             created_by,created_at_ms,updated_at_ms)
         values (42,{mission},'resident','agent_resident_a','session_a','work','delivered','human',1,1)"
    )).unwrap();
    let job = "agent-lease-001";
    store.remote_job_enqueue(&agent_job(job, None)).unwrap();
    assert_eq!(grants(&idle_beat(&store, &node, 1)), [(job.into(), 1)]);
    let board = || store.fleet_board().unwrap();
    assert_eq!(
        board()[0]["agent_id"],
        "agent_resident_a",
        "first remote delivery"
    );
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_a','session_a','exec_old','bridge','a',
            '{"name":"execution.started","detail":{"engine":"codex"}}');
           select spawn_append_trusted('agent_resident_a','session_a','exec_old','bridge','b',
            '{"name":"execution.ended","detail":{"cause":"stopped"}}');
           select spawn_append_trusted('agent_resident_a','session_a',null,'observer','c',
            '{"name":"observation.recorded","detail":{"observation":{"state":"WAITING","judge":"rules"}}}');"#,
        )
        .unwrap();
    let rows = board();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["activity"]["turn_open"], true);
    assert!(row["judgement"].is_null() && row["ended_at_ms"].is_null());
    assert_eq!(row["engine"], "claude");
    assert_eq!(row["execution_id"], "exec_agent-lease-001");
    assert_eq!(
        row["authority"],
        json!({"driver":"remote_sandbox","node_id":node,
        "boot_id":boot(1),"lease_epoch":1})
    );
    assert_eq!(store.fleet_json().unwrap()[0]["state"], "WORKING");
    assert_eq!(
        store.fleet_health().unwrap()["by_state"],
        json!({"WORKING":1})
    );
    assert_eq!(
        store.home_remote_agents().unwrap()[0]["vouch"],
        row["vouch"]
    );
    client
        .batch_execute("update spawn_node_state set lost_recorded = true")
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    client
        .batch_execute(
            "update spawn_node_state set lost_recorded = false, boot_id = repeat('f',32)",
        )
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    assert!(!gw_result_answer(
        &store,
        &node,
        job,
        1,
        &result(0, 'c'),
        "stale boot rejected"
    ));
    client
        .batch_execute(&format!(
            "update spawn_node_state set boot_id = '{}';
         update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1",
            boot(1)
        ))
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    client
        .batch_execute(
            r#"update spawn_remote_jobs set leased_at_ms = 1;
           select spawn_append_trusted('agent_resident_a','session_a','exec_new','bridge','d',
             '{"name":"execution.started","detail":{"engine":"codex"}}');"#,
        )
        .unwrap();
    assert_eq!(board()[0]["execution_id"], "exec_new");
}

#[test]
fn sweep_cancels_invalid_work_once_and_preserves_the_admission_window() {
    let (store, _schema, mut client) = rj_fixture("rj_queue_end");
    let mission = add_mission(&store, "done", &json!([])).unwrap();
    client
        .batch_execute(&format!(
            "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
             created_by,created_at_ms,updated_at_ms)
         values (42,{mission},'ephemeral','a','s','b','reported','human',1,1);
         update mission_missions set state = 'done' where id = {mission}"
        ))
        .unwrap();
    for (id, task, parent) in [
        ("queue-task", Some(42), Some(mission)),
        ("queue-mission", None, Some(mission)),
        ("queue-window", None, None),
        ("queue-expired", None, None),
    ] {
        let mut job = agent_job(id, None);
        job.task_id = task;
        job.mission_id = parent;
        store.remote_job_enqueue(&job).unwrap();
        expire_queue_deadline(&mut client, id).unwrap();
    }
    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'queue-expired'",
            &[],
        )
        .unwrap();
    let blockers = store.queue_admission_blockers().unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0]["job_id"], "queue-window");
    let first = store.node_sweep().unwrap();
    assert_eq!(first.cancelled, 3);
    let second = store.node_sweep().unwrap();
    assert_eq!(second.cancelled, 0);
    assert_eq!(
        state(&store, "queue-window").state(),
        RemoteJobState::Queued
    );
    for (id, reason) in [
        ("queue-task", "task_terminal"),
        ("queue-mission", "mission_terminal"),
        ("queue-expired", "queue_deadline_expired"),
    ] {
        assert_eq!(state(&store, id).state(), RemoteJobState::Cancelled);
        let row = client
            .query_one(
                "select result ->> 'cancelled_reason' from spawn_remote_jobs
              where job_id = $1 and finished_at_ms is not null",
                &[&id],
            )
            .unwrap();
        assert_eq!(row.get::<_, String>(0), reason);
    }
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 3);

    // Once the final queued job ages past the 60s window and sweeps, zero
    // false queue_admission_blockers alerts remain and a repeat sweep is a no-op.
    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'queue-window'",
            &[],
        )
        .unwrap();
    assert!(store.queue_admission_blockers().unwrap().is_empty());
    assert_eq!(store.node_sweep().unwrap().cancelled, 1);
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 4);
    assert!(store.queue_admission_blockers().unwrap().is_empty());

    assert_sweep_preserves_gate_and_shadow_jobs(&store, &mut client, mission);
}

fn assert_sweep_preserves_gate_and_shadow_jobs(
    store: &PostgresStore,
    client: &mut postgres::Client,
    mission: i64,
) {
    // Gate jobs legitimately run while a task is `reported`/`accepted` (even on
    // a gated `done` mission) and must never be falsely cancelled by sweep.
    client
        .execute(
            "update mission_missions set gate = '/repo/gate' where id = $1",
            &[&mission],
        )
        .unwrap();
    let mut gate = gate_job("gate-reported-001");
    gate.task_id = Some(42);
    store.remote_job_enqueue(&gate).unwrap();
    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'gate-reported-001'",
            &[],
        )
        .unwrap();
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(
        state(store, "gate-reported-001").state(),
        RemoteJobState::Queued
    );
    // `gate_shadow` jobs on a `landed` task must also never be cancelled by sweep.
    client
        .execute(
            "update mission_tasks set state = 'landed' where id = 42",
            &[],
        )
        .unwrap();
    let mut shadow = gate_job("gate-shadow-001");
    shadow.kind = spawn_postgres::RemoteJobKind::GateShadow;
    shadow.task_id = Some(42);
    store.remote_job_enqueue(&shadow).unwrap();
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(
        state(store, "gate-shadow-001").state(),
        RemoteJobState::Queued
    );
}

fn assert_stale_remote_fencing(store: &PostgresStore, node: &str, job_id: &str) {
    assert_eq!(
        store
            .node_gw_result_preflight(node, job_id, 1, &"d".repeat(64))
            .unwrap(),
        spawn_postgres::ResultPreflight::Fenced
    );
    assert!(!gw_result_answer(
        store,
        node,
        job_id,
        1,
        &result(0, 'd'),
        "stale epoch result rejected"
    ));
    let mut stale_boot_res = result(0, 'd');
    stale_boot_res["boot_id"] = json!(boot(1));
    assert!(!gw_result_answer(
        store,
        node,
        job_id,
        3,
        &stale_boot_res,
        "stale boot result rejected"
    ));
    let cas_err = |b: &str, ep: i64| {
        store
            .node_gw_cas_auth(node, b, job_id, ep, false, |_| true)
            .unwrap()
            .answer["error"]
            .clone()
    };
    assert_eq!(cas_err(&boot(1), 3), "stale_boot");
    assert_eq!(cas_err(&boot(2), 1), "lease_fenced");
}

#[test]
fn cross_driver_local_remote_local_transitions_and_stale_fencing() {
    let (store, _schema, mut client) = rj_fixture("rj_xdriver");
    let node = enroll_with(&store, "n252", 62, &agent_spec("n252"));
    let mission = add_mission(&store, "langlogic", &json!([])).unwrap();
    client
        .batch_execute(&format!(
            "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
                 created_by,created_at_ms,updated_at_ms)
             values (77,{mission},'resident','agent_resident_langlogic',
                     'session_resident_langlogic','work','delivered','human',1,1)"
        ))
        .unwrap();

    // 1. Local Bridge execution projects herdr_local authority.
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_1','bridge','l1','{"name":"execution.started","detail":{"engine":"codex"}}');"#,
        )
        .unwrap();
    let (_lock, _) = store.recover_worker("orb").unwrap();
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_1").unwrap()])
        .unwrap();
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_local_1");
    assert_eq!(row["authority"]["driver"], "herdr_local");
    assert_eq!(row["authority"]["node_id"], "orb");

    // 2. Local ends, remote sandbox leases on n252 -> unified remote_sandbox authority.
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_1','bridge','l2','{"name":"execution.ended","detail":{"cause":"stopped"}}');"#,
        )
        .unwrap();
    let mut job = agent_job("agent-langlogic-77", None);
    job.task_id = Some(77);
    job.mission_id = Some(mission);
    store.remote_job_enqueue(&job).unwrap();
    assert_eq!(
        grants(&idle_beat(&store, &node, 1)),
        [("agent-langlogic-77".into(), 1)]
    );
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_agent-langlogic-77");
    assert_eq!(
        row["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(1),"lease_epoch":1})
    );
    assert_eq!(store.fleet_health().unwrap()["live"], 1);

    // 3. Node restart with new boot_id fences epoch 1->2 and re-grants at epoch 3 on boot(2).
    let restart_ans = beat_once(
        &store,
        &node,
        &boot(2),
        1,
        &agent_beat("idle", &[], 8, 1_000_000, 0, &[]),
    );
    assert_eq!(grants(&restart_ans), [("agent-langlogic-77".into(), 3)]);
    assert_eq!(
        store.fleet_board().unwrap()[0]["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(2),"lease_epoch":3})
    );
    assert_stale_remote_fencing(&store, &node, "agent-langlogic-77");

    // 4. Remote completes at valid (node, boot(2), epoch 3), then local starts again.
    complete(&store, &node, "agent-langlogic-77", 3);
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_2','bridge','l3','{"name":"execution.started","detail":{"engine":"claude"}}');"#,
        )
        .unwrap();
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_2").unwrap()])
        .unwrap();
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_local_2");
    assert_eq!(row["authority"]["driver"], "herdr_local");
    assert_eq!(row["authority"]["node_id"], "orb");
}

#[test]
fn reboot_surviving_result_pending_completes_after_new_boot_id() {
    let (store, _schema, _client) = rj_fixture("rj_reboot_pending");
    let node = enroll(&store, "n252", 63, &json!({}));
    store
        .remote_job_enqueue(&gate_job("job-reboot-pend"))
        .unwrap();
    assert_eq!(
        grants(&idle_beat(&store, &node, 1)),
        [("job-reboot-pend".into(), 1)]
    );
    // Reboot to boot(2) carrying the finished job in lease_results_pending.
    let ans = beat_once(
        &store,
        &node,
        &boot(2),
        1,
        &beat(&[], &[("job-reboot-pend".into(), 1)], 4, 50_000),
    );
    assert_eq!(ans["ok"], true);
    assert_eq!(
        state(&store, "job-reboot-pend").state(),
        RemoteJobState::ResultPending
    );
    let res = result(0, 'e');
    assert_eq!(
        store
            .node_gw_result_preflight(
                &node,
                "job-reboot-pend",
                1,
                res["result_sha256"].as_str().unwrap(),
            )
            .unwrap(),
        spawn_postgres::ResultPreflight::Accept
    );
    assert!(gw_result_answer(
        &store,
        &node,
        "job-reboot-pend",
        1,
        &res,
        "reboot-surviving result_pending upload must succeed"
    ));
    assert_eq!(
        state(&store, "job-reboot-pend").state(),
        RemoteJobState::Completed
    );
}
