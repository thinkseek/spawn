-- Spawn storage: event log, command queue, read views.
--
-- Times are Unix epoch milliseconds in bigint, so no client date library is
-- needed. Concurrency uses a strictly monotonic 4-tier advisory-lock hierarchy:
--   L1 (outermost): NS_LANDING_HOLD (1399957337, never acquired by init-db)
--   L0 (migration): NS_SCHEMA_MIGRATE (1399957400, bijective schema ns_key: init-db exclusive / writers shared)
--   L2 (control):   NS_MISSION (1399957402, key = spawn_mission_lock_key(id) > 0, or 0 global)
--   L2 (admission): NS_SESSION_ADMISSION (1399957404, key = hashtext(<schema>/<session>), after the control lock)
--   L3 (session):   NS_SESSION (1399957401, key = hashtext(session_id))
-- Every newly inserted event records `commit_xid = pg_current_xact_id()`, and
-- global readers advance across `(commit_xid, id)` below a fail-closed
-- schema-scoped `xid8` commit watermark, eliminating the global write lock
-- with zero missed or duplicate events. A committed idempotent repeat can be
-- read without joining the session lock queue.

-- A connection whose search_path names a schema that does not exist yet (an isolated test run) gets it created, so everything below.
do $$
declare
    v_first  text := trim(both ' "' from split_part(current_setting('search_path'), ',', 1));
    v_schema text;
    v_ns_oid bigint;
    v_ns_key integer;
begin
    v_schema := (current_schemas(false))[1];
    if v_schema is null and v_first <> '' and v_first not like '%$user%' then
        execute format('create schema if not exists %I', v_first);
        v_schema := (current_schemas(false))[1];
    end if;
    if v_schema is null then
        raise exception 'search_path has no active schema';
    end if;
    v_ns_oid := (quote_ident(v_schema)::regnamespace)::oid::bigint;
    v_ns_key := (v_ns_oid - case when v_ns_oid >= 2147483648 then 4294967296 else 0 end)::integer;
    perform pg_advisory_xact_lock(1399957400, v_ns_key);
end
$$;

-- Shared L0 migration lock helper in NS_SCHEMA_MIGRATE (1399957400).
create or replace function spawn_lock_migrate_shared() returns void language sql volatile as $$
    select pg_advisory_xact_lock_shared(1399957400, ((quote_ident(current_schema())::regnamespace)::oid::bigint
            - case when (quote_ident(current_schema())::regnamespace)::oid::bigint >= 2147483648 then 4294967296 else 0 end
        )::integer)
$$;


create or replace function spawn_now_ms() returns bigint language sql volatile as $$
    select (extract(epoch from clock_timestamp()) * 1000)::bigint
$$;

-- The restricted logins are roles, and roles belong to the whole cluster.
create or replace function spawn_login_role(p_base text) returns text language sql stable as $$
    select case when x.d ~ '^[a-z0-9_]+$' and length(p_base) + 1 + length(x.d) <= 63 then p_base || '_' || x.d
                else left(p_base || '_' || regexp_replace(lower(x.d), '[^a-z0-9_]+', '_', 'g'), 54)
                     || '_' || left(md5(x.d), 8) end
      from (select current_database()::text as d) x
$$;

-- Provision this database's four restricted logins before any tail subsystem
-- part grants to them. The parts under sql/ may be applied in alphabetical glob
-- order by external tooling (rsi/scenarios/check-schema-upgrade.sh), and every
-- one of them can grant/revoke on these roles; provisioning here keeps that
-- order-independent. Idempotent: re-applying schema.sql over itself is a no-op.
do $$
declare
    v_base text;
    v_role text;
    v_logins text[] := array['spawn_supervisor', 'spawn_reader', 'spawn_human', 'spawn_node_gateway'];
begin
    foreach v_base in array v_logins loop
        v_role := spawn_login_role(v_base);
        if not exists (select 1 from pg_roles where rolname = v_role) then
            execute format('create role %I nologin', v_role);
        end if;
        if coalesce(shobj_description((select oid from pg_roles where rolname = v_role), 'pg_authid'), '')
           !~ '^spawn login salt [0-9a-f]{64}$' then
            execute format('comment on role %I is %L', v_role,
                'spawn login salt ' || replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''));
        end if;
        if not exists (select 1 from pg_database d cross join lateral aclexplode(d.datacl) a
                        where d.datname = current_database() and a.privilege_type = 'CONNECT'
                          and a.grantee = (select oid from pg_roles where rolname = v_role)) then
            execute format('grant connect on database %I to %I', current_database(), v_role);
        end if;
        execute format('grant usage on schema %I to %I', current_schema(), v_role);
    end loop;
end
$$;

-- The principal the session's login acts as.
create or replace function spawn_principal() returns text language sql stable as $$
    select case
             when session_user::text = spawn_login_role('spawn_supervisor') then 'spawn_supervisor'
             when session_user::text = spawn_login_role('spawn_reader') then 'spawn_reader'
             when session_user::text = spawn_login_role('spawn_human') then 'human'
             when session_user::text in ('spawn_supervisor', 'spawn_reader', 'spawn_terminal') then null
             else session_user::text end
$$;

create table if not exists spawn_events (
    id              bigint generated by default as identity primary key,
    agent_id        text   not null,
    session_id      text   not null,
    execution_id    text,
    source          text   not null,
    source_event_id text,
    kind            jsonb  not null,
    session_seq     bigint not null,
    recorded_at_ms  bigint not null,
    event_name      text generated always as (kind ->> 'name') stored,
    commit_xid      xid8   not null default pg_current_xact_id());
do $$ begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_events'::regclass and attname = 'commit_xid' and not attisdropped) then
        alter table spawn_events add column commit_xid xid8 not null default '3'::xid8;
    end if;
    if exists (
        select 1 from pg_attribute a
          left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
         where a.attrelid = 'spawn_events'::regclass and a.attname = 'commit_xid' and not a.attisdropped
           and pg_get_expr(d.adbin, d.adrelid) is distinct from 'pg_current_xact_id()') then
        alter table spawn_events alter column commit_xid set default pg_current_xact_id();
    end if;
end $$;
create index if not exists spawn_events_commit_xid_id on spawn_events (commit_xid, id);
create unique index if not exists spawn_events_session_seq on spawn_events (session_id, session_seq);
create unique index if not exists spawn_events_source_key on spawn_events (session_id, source, source_event_id)
    where source_event_id is not null;
create index if not exists spawn_events_session_name on spawn_events (session_id, event_name, id);
create index if not exists spawn_events_session_name_seq on spawn_events (session_id, event_name, session_seq, id);
create statistics if not exists spawn_events_session_name_stats (dependencies, ndistinct, mcv)
    on session_id, event_name from spawn_events;

-- One outcome of each kind per judging (gate v2, design-gate-survives- restart.md D4).
create unique index if not exists spawn_events_control_judging_outcome on spawn_events ((kind #>> '{detail,record,judging}'),
                     (case kind #>> '{detail,record,type}'
                          when 'task.gated' then
                              case when kind #>> '{detail,record,verdict}' = 'stale' then 'stale' else 'verdict' end
                          when 'task.aborted' then 'stale'
                          when 'source.push_refused' then 'source.moved'
                          else kind #>> '{detail,record,type}' end))
    where session_id = 'session_control' and kind #>> '{detail,record,judging}' is not null;

-- An agent's latest checkpoint or execution start, read by the integrator and archive cost placement.
do $$ declare
    v_index oid;
begin
    select c.oid into v_index
      from pg_class c
      join pg_namespace n on n.oid = c.relnamespace
     where n.nspname = current_schema()
       and c.relkind in ('i', 'I')
       and c.relname = 'spawn_events_agent_name';
    if v_index is not null
       and exists (select 1 from pg_index ix where ix.indexrelid = v_index and ix.indpred is null) then
        drop index spawn_events_agent_name;
    end if;
end $$;
create index if not exists spawn_events_agent_name on spawn_events (agent_id, event_name, id)
    where event_name in ('artifact.committed', 'execution.started');

-- Latest execution start per session ordered by recorded_at_ms (spawn_agent_runtime).
create index if not exists spawn_events_session_started_time
    on spawn_events (session_id, recorded_at_ms desc, execution_id desc)
    where event_name = 'execution.started';

-- Latest/earliest execution start per agent ordered by recorded_at_ms (spawn_cost_archive_record).
create index if not exists spawn_events_agent_exec_started
    on spawn_events (agent_id, recorded_at_ms desc, id desc)
    where event_name = 'execution.started' and execution_id is not null;

-- Serve watermark's non-telemetry session frontier (watermark.rs SERVE_WATERMARK).
create index if not exists spawn_events_serve_session_watermark on spawn_events (id desc)
    where event_name not in ('agent.observed', 'model.usage', 'model.call', 'tool.started', 'tool.completed', 'assistant.text',
                             'thinking.text');

-- The dashboard's reads (`spawn serve`; docs/view-architecture.md §8 has the plans).
create index if not exists spawn_events_observation_time on spawn_events (session_id, recorded_at_ms)
    where event_name = 'observation.recorded';

-- A tool call's end by its `tool_use_id`.
create index if not exists spawn_events_tool_done on spawn_events (session_id, (kind -> 'detail' ->> 'tool_use_id'))
    where event_name in ('tool.completed', 'tool.failed');

-- Events of one kind in a window, across sessions.
create index if not exists spawn_events_name_time on spawn_events (event_name, recorded_at_ms);

-- The message_not_taken alert reads one session's transcript after its typing, ordered by time and event id so lines in the same.
create index if not exists spawn_events_claude_time on spawn_events (session_id, recorded_at_ms, id) where source = 'claude';

-- Execution-scoped event lookups (`agent_executions`, `spawn_watched`, `execution.started` -> `execution.ended` uniqueness guard).
create index if not exists spawn_events_session_execution_name on spawn_events (session_id, execution_id, event_name, id)
    where execution_id is not null;

-- Execution-scoped lifecycle lookups (cost coverage, cost reconciliation, execution start lookups).
drop index if exists spawn_events_execution_started;
create index if not exists spawn_events_execution_lifecycle on spawn_events (execution_id, event_name, id)
    where execution_id is not null and event_name in ('agent.observed', 'model.usage', 'execution.started', 'execution.ended');

-- Fast job start -> job end correlation for `agent_open_jobs`.
create index if not exists spawn_events_job_done on spawn_events (session_id, (kind -> 'detail' ->> 'job_id'), session_seq desc)
    where event_name in ('job.started', 'job.ended');

-- Fast hop lookup along `remote_job.recovery_enqueued` chains in `spawn_task_remote_job`.
create index if not exists spawn_events_recovery_enqueued_old_job
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'old_job_id'), id)
    where session_id = 'session_control' and event_name = 'node.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued';

-- A remote agent job's own events (AR-5C) are found by their execution through spawn_events_remote_execution.

-- Projection: one row per session, written by `spawn_append` in the same transaction as the event, so `agent_state`, `agent_status` and.
create table if not exists spawn_session_state (
    session_id           text   primary key,
    agent_id             text   not null,
    last_session_seq     bigint not null,
    last_event_id        bigint not null,
    last_event_at_ms     bigint not null,
    event_count          bigint not null,
    observation          jsonb,
    observation_seq      bigint,
    observation_event_id bigint,
    observation_at_ms    bigint,
    tool_calls           bigint not null default 0,
    executions           bigint not null default 0);
do $$
declare
    v_need_tool boolean := not exists (select 1 from pg_attribute
        where attrelid = 'spawn_session_state'::regclass and attname = 'tool_calls' and not attisdropped);
    v_need_exec boolean := not exists (select 1 from pg_attribute
        where attrelid = 'spawn_session_state'::regclass and attname = 'executions' and not attisdropped);
begin
    alter table spawn_session_state add column if not exists tool_calls bigint not null default 0;
    alter table spawn_session_state add column if not exists executions bigint not null default 0;
    if v_need_tool or v_need_exec then
        update spawn_session_state p
           set tool_calls = case when v_need_tool then coalesce(c.tool_calls, 0) else p.tool_calls end,
               executions = case when v_need_exec then coalesce(c.executions, 0) else p.executions end
          from (select session_id,
                       count(*) filter (where event_name = 'tool.started') as tool_calls,
                       count(*) filter (where event_name = 'execution.started') as executions
                  from spawn_events
                 where event_name in ('tool.started', 'execution.started')
                 group by session_id) c
         where p.session_id = c.session_id;
    end if;
end $$;

-- Control and terminal audit streams are log-only. A managed start promotes even a prefixed session and refolds its entire history.
create or replace function spawn_projects_session(p_session text) returns boolean language sql stable as $$
    select p_session <> 'session_control' and (not starts_with(p_session, 'session_term_')
        or exists (select 1 from spawn_events e where e.session_id = p_session and e.event_name = 'execution.started'))
$$;
revoke execute on function spawn_projects_session(text) from public;

-- The session belongs to the agent of its first event, so a command another agent submits into the session cannot move it out of its.
create or replace function spawn_session_fold(p_session text) returns void language plpgsql as $$
begin
    if not spawn_projects_session(p_session) then
        return;
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext(p_session));
    insert into spawn_session_state
        (session_id, agent_id, last_session_seq, last_event_id, last_event_at_ms, event_count,
         observation, observation_seq, observation_event_id, observation_at_ms, tool_calls, executions)
    select f.session_id, a.agent_id, f.last_session_seq, f.last_event_id, f.last_event_at_ms, f.event_count,
           o.observation, o.session_seq, o.id, o.recorded_at_ms, f.tool_calls, f.executions
    from (
        select e.session_id, max(e.session_seq) as last_session_seq, max(e.id) as last_event_id,
               max(e.recorded_at_ms) as last_event_at_ms, count(*) as event_count,
               count(*) filter (where e.event_name = 'tool.started') as tool_calls,
               count(*) filter (where e.event_name = 'execution.started') as executions
        from spawn_events e
        -- The control stream belongs to no agent (§10.1).
        where e.session_id = p_session and p_session <> 'session_control' group by e.session_id) f
    cross join lateral (
        select e.agent_id from spawn_events e
        where e.session_id = f.session_id order by e.session_seq limit 1) a
    left join lateral (
        select e.kind -> 'detail' -> 'observation' as observation, e.session_seq, e.id, e.recorded_at_ms
        from spawn_events e
        where e.session_id = f.session_id and e.event_name = 'observation.recorded' order by e.session_seq desc limit 1
    ) o on true
    on conflict (session_id) do update set agent_id             = excluded.agent_id,
        last_session_seq     = excluded.last_session_seq, last_event_id        = excluded.last_event_id,
        last_event_at_ms     = excluded.last_event_at_ms, event_count          = excluded.event_count,
        observation          = excluded.observation, observation_seq      = excluded.observation_seq,
        observation_event_id = excluded.observation_event_id, observation_at_ms    = excluded.observation_at_ms,
        tool_calls           = excluded.tool_calls, executions           = excluded.executions;
end $$;

-- One session per agent, one agent per session.
create table if not exists spawn_agent_sessions (
    agent_id   text primary key,
    session_id text not null unique);

-- A log from before the table: its pairs, in the order they first appear.
do $$
declare
    v_pair record;
    v_broken text := '';
    v_count integer := 0;
begin
    if exists (select 1 from spawn_agent_sessions) or not exists (select 1 from spawn_events) then
        return;
    end if;
    for v_pair in
        select e.agent_id, e.session_id from spawn_events e group by e.agent_id, e.session_id order by min(e.id)
    loop
        insert into spawn_agent_sessions (agent_id, session_id) values (v_pair.agent_id, v_pair.session_id)
        on conflict do nothing;
        if not exists (select 1 from spawn_agent_sessions s
                        where s.agent_id = v_pair.agent_id and s.session_id = v_pair.session_id) then
            v_count := v_count + 1;
            if v_count <= 20 then
                v_broken := v_broken || format(' (%s, %s)', v_pair.agent_id, v_pair.session_id);
            end if;
        end if;
    end loop;
    if v_count > 0 then
        raise warning 'the log pairs % agents and sessions against one session per agent:%; '
                      'their first pairs stand and new writes of these pairs are refused', v_count, v_broken;
    end if;
end
$$;

-- The writer. Only the owner reaches it.
create or replace function spawn_append_trusted(p_agent      text, p_session    text, p_execution  text, p_source     text,
    p_source_key text, p_kind       jsonb) returns table (out_id       bigint, out_seq      bigint, out_at       bigint,
    out_inserted boolean) language plpgsql security definer as $$
declare
    v_seq bigint;
    v_id  bigint;
    v_at  bigint;
    v_owned text;
    v_open text;
    v_open_id bigint;
    -- Only the Observer's judgement is the projected state.
    v_obs constant boolean := p_kind ->> 'name' = 'observation.recorded' and p_source = 'observer';
begin
    perform spawn_lock_migrate_shared();
    -- Keep the uncontended path free of an extra index read.
    if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) then
        if p_source_key is not null then
            select e.id, e.session_seq, e.recorded_at_ms into v_id, v_seq, v_at
                from spawn_events e
                where e.session_id = p_session and e.source = p_source and e.source_event_id = p_source_key limit 1;
            if found then
                return query select v_id, v_seq, v_at, false;
                return;
            end if;
        end if;
        perform pg_advisory_xact_lock(1399957401, hashtext(p_session));
    end if;
    if p_source_key is not null and exists (
        select 1 from spawn_events e
        where e.session_id = p_session and e.source = p_source and e.source_event_id = p_source_key) then
        return query
            select e.id, e.session_seq, e.recorded_at_ms, false
            from spawn_events e
            where e.session_id = p_session and e.source = p_source and e.source_event_id = p_source_key limit 1;
        return;
    end if;
    -- The agent's session is the one recorded for it first.
    if not exists (select 1 from spawn_agent_sessions s
                    where s.agent_id = p_agent and s.session_id = p_session) then
        insert into spawn_agent_sessions (agent_id, session_id) values (p_agent, p_session)
            on conflict do nothing;
        select s.session_id into v_owned from spawn_agent_sessions s where s.agent_id = p_agent;
        if v_owned is distinct from p_session then
            raise exception 'agent % has session %, not %', p_agent, v_owned, p_session using errcode = '42501';
        end if;
        select s.agent_id into v_owned from spawn_agent_sessions s where s.session_id = p_session;
        if v_owned is distinct from p_agent then
            raise exception 'session % belongs to agent %, not %', p_session, v_owned, p_agent using errcode = '42501';
        end if;
    end if;
    -- One active execution per session, held here and not only in a Bridge's memory.
    if p_kind ->> 'name' = 'execution.started' then
        select e.id, e.execution_id into v_open_id, v_open
          from spawn_events e
         where e.session_id = p_session and e.event_name = 'execution.started' and e.execution_id is not null order by e.id desc
         limit 1;
        if v_open is not null and not exists (
            select 1 from spawn_events x
             where x.session_id = p_session and x.event_name = 'execution.ended'
               and x.execution_id = v_open and x.source = 'bridge' and x.id > v_open_id) then
            raise exception 'session % already runs execution %', p_session, v_open using errcode = '23P01';
        end if;
    end if;
    select coalesce(max(e.session_seq), 0) + 1 into v_seq
        from spawn_events e
        where e.session_id = p_session;
    v_at := spawn_now_ms();
    insert into spawn_events
        (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms, commit_xid) values
        (p_agent, p_session, p_execution, p_source, p_source_key, p_kind, v_seq, v_at, pg_current_xact_id())
    returning spawn_events.id into v_id;
    -- Guard: step the row only when it holds exactly the previous event.
    if spawn_projects_session(p_session) then
        update spawn_session_state p set last_session_seq     = v_seq, last_event_id        = v_id,
            last_event_at_ms     = greatest(p.last_event_at_ms, v_at), event_count          = p.event_count + 1,
            observation          = case when v_obs then p_kind -> 'detail' -> 'observation' else p.observation end,
            observation_seq      = case when v_obs then v_seq else p.observation_seq end,
            observation_event_id = case when v_obs then v_id else p.observation_event_id end,
            observation_at_ms    = case when v_obs then v_at else p.observation_at_ms end,
            tool_calls           = p.tool_calls + case when p_kind ->> 'name' = 'tool.started' then 1 else 0 end,
            executions           = p.executions + case when p_kind ->> 'name' = 'execution.started' then 1 else 0 end
        where p.session_id = p_session and p.last_session_seq = v_seq - 1;
        if not found then
            perform spawn_session_fold(p_session);
        end if;
    end if;
    perform pg_notify('spawn_events', v_id::text);
    return query select v_id, v_seq, v_at, true;
end $$;

-- The entry point for every caller of the owner's login.
create or replace function spawn_append(p_agent      text, p_session    text, p_execution  text, p_source     text,
    p_source_key text, p_kind       jsonb) returns table (out_id       bigint, out_seq      bigint, out_at       bigint,
    out_inserted boolean) language plpgsql security definer as $$
begin
    if coalesce(spawn_principal() in ('spawn_supervisor', 'spawn_reader', 'human'), true) then
        raise exception '% may not write events', session_user using errcode = '42501';
    end if;
    return query
        select * from spawn_append_trusted(p_agent, p_session, p_execution, p_source, p_source_key, p_kind);
end $$;

create table if not exists spawn_commands (
    id              bigint generated by default as identity primary key,
    principal       text   not null,
    idempotency_key text   not null,
    agent_id        text   not null,
    session_id      text   not null,
    action          jsonb  not null,
    state           text   not null default 'pending',
    lease_worker    text,
    lease_attempt   integer not null default 0,
    lease_until_ms  bigint,
    succeeded       boolean,
    error           text,
    created_at_ms   bigint not null,
    finished_at_ms  bigint,
    shard_total     integer,
    shard_index     integer,
    unique (principal, idempotency_key));
do $$ begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_commands'::regclass and attname = 'shard_total' and not attisdropped) then
        alter table spawn_commands add column shard_total integer;
    end if;
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_commands'::regclass and attname = 'shard_index' and not attisdropped) then
        alter table spawn_commands add column shard_index integer;
    end if;
end $$;
do $$ declare
    v_index oid;
    v_pred  text;
begin
    -- Narrow to the current-schema index OID before calling pg_get_expr so the
    -- predicate is never deparsed for a sibling schema being concurrently dropped.
    select c.oid into v_index
      from pg_class c
      join pg_namespace n on n.oid = c.relnamespace
     where n.nspname = current_schema()
       and c.relkind in ('i', 'I')
       and c.relname = 'spawn_commands_open';
    if v_index is not null then
        select pg_get_expr(ix.indpred, ix.indrelid) into v_pred
          from pg_index ix where ix.indexrelid = v_index;
        if coalesce(v_pred, '') not like '%cancelled%' then
            drop index spawn_commands_open;
        end if;
    end if;
    select c.oid into v_index
      from pg_class c
      join pg_namespace n on n.oid = c.relnamespace
     where n.nspname = current_schema()
       and c.relkind in ('i', 'I')
       and c.relname = 'spawn_commands_open_shard';
    if v_index is not null then
        select pg_get_expr(ix.indpred, ix.indrelid) into v_pred
          from pg_index ix where ix.indexrelid = v_index;
        if coalesce(v_pred, '') not like '%cancelled%' then
            drop index spawn_commands_open_shard;
        end if;
    end if;
end $$;
create index if not exists spawn_commands_open on spawn_commands (session_id, id)
    where state not in ('finished', 'failed', 'cancelled');

-- Partial B-tree index enabling empty/idle shards to return in O(log N) without scanning open commands belonging to other shards.
create index if not exists spawn_commands_open_shard on spawn_commands (shard_total, shard_index, id)
    where state not in ('finished', 'failed', 'cancelled');

-- Active horizontal sharding topology for this schema (`total = 1` unsharded, `total > 1` partitioned).
create table if not exists spawn_shard_topology (
    singleton      boolean primary key default true check (singleton),
    shard_total    integer not null check (shard_total >= 1 and shard_total <= 65535),
    updated_at_ms  bigint  not null);

-- Live worker partition slot registrations verified against PG session advisory locks (`WORKER_LOCK_NAMESPACE = 1399957338`).
create table if not exists spawn_bridge_shards (
    worker              text    primary key,
    shard_index         integer not null check (shard_index >= 0),
    shard_total         integer not null check (shard_total >= 1 and shard_total <= 65535),
    lock_key            integer not null,
    registered_ms       bigint  not null,
    checked_ms          bigint,
    checked_pid         integer,
    checked_backend_start timestamptz,
    checked_executions  text[],
    check (shard_index < shard_total));
do $$
declare
    v_col text[];
begin
    foreach v_col slice 1 in array array[
        array['checked_ms', 'bigint'],
        array['checked_pid', 'integer'],
        array['checked_backend_start', 'timestamptz'],
        array['checked_executions', 'text[]']
    ] loop
        if not exists (select 1 from pg_attribute
                        where attrelid = 'spawn_bridge_shards'::regclass and attname = v_col[1] and not attisdropped) then
            execute format('alter table spawn_bridge_shards add column %I %s', v_col[1], v_col[2]);
        end if;
    end loop;
end $$;

-- Whether a Bridge vouches now for execution `p_execution` of session `p_session`.
drop function if exists spawn_watched_executions();
create or replace function spawn_watched(p_session text, p_execution text) returns boolean
language sql stable security definer as $$
    select exists (
             select 1
               from spawn_bridge_shards b
               join pg_stat_activity a on a.pid = b.checked_pid and a.backend_start = b.checked_backend_start
              where b.checked_ms >= spawn_now_ms() - 120000 and p_execution = any(b.checked_executions) and exists (
                  select 1 from pg_locks l
                   where l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                     and l.granted and l.pid = b.checked_pid
                     and l.database = (select d.oid from pg_database d where d.datname = current_database())
                     and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                                 then 4294967296 else 0 end)::integer = b.lock_key)) and not exists (
             select 1 from spawn_events e
              where e.session_id = p_session and e.execution_id = p_execution
                and e.event_name in ('execution.unmounting', 'execution.end_stalled'))
$$;

-- A session's latest commands, finished or not: the fleet board's task.
create index if not exists spawn_commands_session on spawn_commands (session_id, id);

-- Commands that finished failed, since a time.
create index if not exists spawn_commands_failed on spawn_commands (finished_at_ms)
    where succeeded = false;

-- A session's commands by who sent them.
create index if not exists spawn_commands_by_session on spawn_commands (session_id, principal, id);
create index if not exists spawn_commands_open_id on spawn_commands (id)
    where state not in ('finished', 'failed', 'cancelled');
create index if not exists spawn_commands_created_at_ms on spawn_commands (created_at_ms);
create index if not exists spawn_commands_finished_at_ms on spawn_commands (finished_at_ms)
    where finished_at_ms is not null;
create index if not exists spawn_commands_principal_idem_pattern on spawn_commands (principal, idempotency_key text_pattern_ops)
    where idempotency_key is not null;
create index if not exists spawn_commands_human_intent on spawn_commands (created_at_ms, id)
    where principal in ('human', 'spawn');
create index if not exists spawn_commands_session_user_task on spawn_commands (session_id, id desc)
    where principal not in ('spawn-dispatch', 'spawn-liveness')
      and coalesce(action ->> 'prompt', action ->> 'text') is not null;

-- A grant either lets a principal read an agent's views (`read`) or also submit commands for it (`all`).
create table if not exists spawn_grants (
    principal text not null,
    agent_id  text not null,
    scope     text not null default 'all',
    primary key (principal, agent_id));

-- Every start migrates in place (guarded so re-runs never take AccessExclusiveLock on spawn_grants).
do $$ begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_grants'::regclass and attname = 'scope' and not attisdropped) then
        alter table spawn_grants add column scope text not null default 'all';
    end if;
end $$;

create or replace function spawn_grant_matches(p_pattern text, p_agent text) returns boolean language sql immutable as $$
    select p_pattern = '*' or p_pattern = p_agent or (right(p_pattern, 1) = '*'
            and left(p_agent, length(p_pattern) - 1) = left(p_pattern, length(p_pattern) - 1))
$$;

create or replace function spawn_submit(p_principal text, p_key       text, p_agent     text, p_session   text,
    p_action    jsonb) returns table (out_id bigint) language plpgsql as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    -- The id is taken under the session's L3 lock (1399957401, hashtext(p_session)), held to commit.
    if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) then
        select c.id into v_id
            from spawn_commands c
            where c.principal = p_principal and c.idempotency_key = p_key;
        if v_id is not null then
            return query select v_id;
            return;
        end if;
        perform pg_advisory_xact_lock(1399957401, hashtext(p_session));
    end if;
    insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, created_at_ms) values
        (p_principal, p_key, p_agent, p_session, p_action, 'pending', spawn_now_ms())
    on conflict (principal, idempotency_key) do nothing
    returning spawn_commands.id into v_id;
    if v_id is null then
        select c.id into v_id
            from spawn_commands c
            where c.principal = p_principal and c.idempotency_key = p_key;
        return query select v_id;
        return;
    end if;
    if spawn_runtime_routed(p_session) then perform pg_notify('spawn_runtime',p_session); end if;
    perform spawn_append_trusted(p_agent, p_session, null, 'gateway', 'cmd_' || v_id || ':accepted',
        jsonb_build_object('name', 'command.accepted', 'detail', jsonb_build_object('command_id', v_id)));
    return query select v_id;
end $$;

-- #381: dead-letter commands a worker kept re-claiming without ever finishing.
create or replace function spawn_claim_dead_letter(p_max_attempts integer, p_shard_total integer default null,
                                                   p_shard_index integer default null) returns integer language plpgsql as $$
declare
    v_cmd record;
    v_row record;
    v_n   integer := 0;
    v_reason text;
    v_last_session text;
begin
    perform spawn_lock_migrate_shared();
    if p_max_attempts is null or p_max_attempts <= 0 then
        return 0;
    end if;
    for v_cmd in
        select c.id, c.session_id
          from spawn_commands c
         where c.state not in ('finished', 'failed', 'cancelled') and c.lease_attempt >= p_max_attempts
           and (c.lease_until_ms is null or c.lease_until_ms <= spawn_now_ms()) and (p_shard_total is null
                or (c.shard_total = p_shard_total and c.shard_index = p_shard_index)) and not exists (
               select 1 from spawn_events w
                where w.session_id = c.session_id and w.source = 'bridge' and w.source_event_id = 'cmd_' || c.id || ':waiting')
         order by hashtext(c.session_id), c.session_id, c.id
    loop
        if v_last_session is distinct from v_cmd.session_id then
            perform pg_advisory_xact_lock(1399957401, hashtext(v_cmd.session_id));
            v_last_session := v_cmd.session_id;
        end if;
        select c.id, c.lease_attempt, c.agent_id, c.session_id, c.principal into v_row
          from spawn_commands c
         where c.id = v_cmd.id and c.state not in ('finished', 'failed', 'cancelled')
           and c.lease_attempt >= p_max_attempts
           and (c.lease_until_ms is null or c.lease_until_ms <= spawn_now_ms())
           for update skip locked;
        if not found then continue; end if;
        v_reason := format('claim max attempts (%s) exceeded: re-claimed %s time(s) without finishing; dead-lettered',
            p_max_attempts, v_row.lease_attempt);
        update spawn_commands c set state = case when v_row.principal = 'human' then 'finished' else 'failed' end,
               succeeded = false, error = v_reason, finished_at_ms = spawn_now_ms()
         where c.id = v_row.id;
        perform spawn_append(v_row.agent_id, v_row.session_id, null, 'gateway', 'cmd_' || v_row.id || ':finished',
            jsonb_build_object('name', 'command.finished', 'detail', jsonb_build_object('command_id', v_row.id,
                                   'succeeded', false, 'error', v_reason)));
        v_n := v_n + 1;
    end loop;
    return v_n;
end $$;

-- Shared core for unsharded (`p_shard_total is null`) and sharded command claims.
create or replace function spawn_claim_core(p_worker text, p_ttl_ms bigint, p_shard_index integer, p_shard_total integer,
    p_max_attempts integer default 0) returns table (out_id bigint, out_attempt integer, out_agent text, out_session text,
    out_action jsonb, out_principal text, out_created_at_ms bigint) language plpgsql as $$
declare
    v_target_total integer := coalesce(p_shard_total, 1);
    v_active_total integer;
    v_inserted     integer;
begin
    perform spawn_lock_migrate_shared();
    select t.shard_total into v_active_total from spawn_shard_topology t where t.singleton;
    if v_active_total is null then
        perform pg_advisory_xact_lock(1399957405, hashtext(current_schema()));
        insert into spawn_shard_topology (singleton, shard_total, updated_at_ms) values (true, v_target_total, spawn_now_ms())
        on conflict (singleton) do nothing;
        get diagnostics v_inserted = row_count;
        select t.shard_total into v_active_total from spawn_shard_topology t where t.singleton for update;
        if v_inserted > 0 then
            update spawn_commands c
               set shard_total = v_target_total,
                   shard_index = case when v_target_total = 1 then 0 else spawn_fnv1a_shard_index(c.session_id, v_target_total) end
             where c.state not in ('finished', 'failed', 'cancelled')
               and (c.shard_total is distinct from v_target_total
                    or c.shard_index is distinct from case when v_target_total = 1 then 0 else spawn_fnv1a_shard_index(c.session_id, v_target_total) end);
        end if;
    else
        perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
        select t.shard_total into v_active_total from spawn_shard_topology t where t.singleton;
    end if;
    if v_active_total is distinct from v_target_total then
        raise exception 'Bridge claim shard total % conflicts with active shard topology %', v_target_total, v_active_total
            using errcode = '23P01';
    end if;
    -- #381: bound poison-command re-claims before leasing the next one.
    perform spawn_claim_dead_letter(p_max_attempts, p_shard_total, p_shard_index);
    -- One command per session at a time.
    return query
    with candidate as (
        select c.id from spawn_commands c
        where not spawn_runtime_routed(c.session_id) and c.state not in ('finished', 'failed', 'cancelled')
          and (p_shard_total is null or (c.shard_total = p_shard_total and c.shard_index = p_shard_index))
          and (c.lease_until_ms is null or c.lease_until_ms <= spawn_now_ms()) and not exists (
              select 1 from spawn_commands o
              where o.session_id = c.session_id and o.state not in ('finished', 'failed', 'cancelled') and o.id < c.id
                and not exists (
                    select 1 from spawn_events w
                    where w.session_id = o.session_id and w.source = 'bridge'
                      and w.source_event_id = 'cmd_' || o.id || ':waiting'))
        order by c.id for update skip locked limit 1)
    update spawn_commands c set lease_worker = p_worker, lease_attempt = c.lease_attempt + 1,
        lease_until_ms = spawn_now_ms() + p_ttl_ms
    from candidate where c.id = candidate.id
    returning c.id, c.lease_attempt, c.agent_id, c.session_id, c.action, c.principal, c.created_at_ms;
end $$;

-- The first version returned no principal; newer adds out_created_at_ms.
drop function if exists spawn_claim(text, bigint);
drop function if exists spawn_claim(text, bigint, integer);
create or replace function spawn_claim(p_worker text, p_ttl_ms bigint, p_max_attempts integer default 0) returns table (
    out_id            bigint, out_attempt       integer, out_agent         text, out_session       text,
    out_action        jsonb, out_principal     text, out_created_at_ms bigint) language sql as $$
    select * from spawn_claim_core(p_worker, p_ttl_ms, null, null, p_max_attempts);
$$;

-- Deterministic 64-bit unsigned FNV-1a shard index matching Rust's `spawn_core::port::BridgeShard::index_and_total` / `owns_session`.
drop function if exists spawn_fnv1a_shard_index(text, integer);
create or replace function spawn_fnv1a_shard_index(p_session text, p_total   integer
) returns integer language plpgsql immutable as $$
declare
    v_bytes   bytea;
    v_len     integer;
    v_i       integer;
    v_hi      bigint := 3421674724; -- 0xcbf29ce4
    v_lo      bigint := 2216829733; -- 0x84222325
    v_lo_prod bigint;
    v_carry   bigint;
    v_new_hi  bigint;
    v_mod     bigint;
begin
    if p_session is null or p_total is null or p_total < 1 or p_total > 65535 then
        raise exception 'invalid shard check (% for session %)', p_total, p_session using errcode = '22023';
    end if;
    v_bytes := convert_to(p_session, 'UTF8');
    v_len := octet_length(v_bytes);
    for v_i in 0 .. v_len - 1 loop
        v_lo := v_lo # get_byte(v_bytes, v_i)::bigint;
        -- 64-bit unsigned FNV-1a prime 0x0100_0000_01b3 = (1 << 40) + 435.
        v_lo_prod := v_lo * 435::bigint;
        v_carry := v_lo_prod >> 32;
        v_new_hi := (v_hi * 435::bigint + ((v_lo & 16777215::bigint) << 8) + v_carry) & 4294967295::bigint;
        v_lo := v_lo_prod & 4294967295::bigint;
        v_hi := v_new_hi;
    end loop;
    v_mod := ((v_hi % p_total::bigint) * (4294967296::bigint % p_total::bigint) + (v_lo % p_total::bigint)) % p_total::bigint;
    return v_mod::integer;
end
$$;

-- Deterministic 64-bit unsigned FNV-1a shard ownership matching Rust's `spawn_core::port::BridgeShard::owns_session` bit-for-bit across.
drop function if exists spawn_fnv1a_shard_owns(text, integer, integer);
create or replace function spawn_fnv1a_shard_owns(p_session text, p_index   integer, p_total   integer
) returns boolean language plpgsql immutable as $$
begin
    if p_session is null or p_total is null or p_index is null or p_total < 1 or p_total > 65535 or p_index < 0
       or p_index >= p_total then
        raise exception 'invalid shard check (%/% for session %)', p_index, p_total, p_session using errcode = '22023';
    end if;
    return spawn_fnv1a_shard_index(p_session, p_total) = p_index;
end
$$;

-- Tag inserted commands with the schema's active `(shard_total, shard_index)` so `spawn_commands_open_shard` indexes new commands.
create or replace function spawn_commands_tag_shard_fn() returns trigger language plpgsql as $$
declare
    v_total integer;
begin
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select t.shard_total into v_total
    from spawn_shard_topology t
    where t.singleton;
    if v_total is not null then
        new.shard_total := v_total;
        new.shard_index := case
            when v_total = 1 then 0
            else spawn_fnv1a_shard_index(new.session_id, v_total)
        end;
    end if;
    return new;
end
$$;
do $$ begin
    if not exists (select 1 from pg_trigger
                    where tgrelid = 'spawn_commands'::regclass
                      and tgname = 'spawn_commands_tag_shard'
                      and not tgisinternal) then
        create trigger spawn_commands_tag_shard before insert on spawn_commands
            for each row execute function spawn_commands_tag_shard_fn();
    end if;
end $$;

-- Register a live worker's shard assignment at Bridge startup (`recover`), rejecting mixed `shard_total` when other live workers exist.
drop function if exists spawn_register_bridge_shard(text, integer, integer, integer);
create or replace function spawn_register_bridge_shard(p_worker      text, p_shard_index integer, p_shard_total integer,
    p_lock_key    integer) returns void language plpgsql as $$
declare
    v_active_total integer;
    v_inserted     integer;
    v_live_count   integer;
    v_db_oid       oid := (select oid from pg_database where datname = current_database());
    v_now          bigint;
begin
    perform spawn_lock_migrate_shared();
    if p_worker is null or btrim(p_worker) = '' then
        raise exception 'Bridge worker name must not be empty' using errcode = '22023';
    end if;
    if p_shard_total is null or p_shard_index is null or p_shard_total < 1 or p_shard_total > 65535 or p_shard_index < 0
       or p_shard_index >= p_shard_total then
        raise exception 'invalid shard partition %/%', p_shard_index, p_shard_total using errcode = '22023';
    end if;
    perform pg_advisory_xact_lock(1399957405, hashtext(current_schema()));
    v_now := spawn_now_ms();
    -- Acquire topology row lock via singleton PK before touching spawn_bridge_shards so concurrent registrations/claims never invert row.
    insert into spawn_shard_topology (singleton, shard_total, updated_at_ms) values (true, p_shard_total, v_now)
    on conflict (singleton) do nothing;
    get diagnostics v_inserted = row_count;
    select t.shard_total into v_active_total
    from spawn_shard_topology t
    where t.singleton
    for update;
    delete from spawn_bridge_shards s
    where not exists (
        select 1
        from pg_locks l
        where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2 and l.granted
          and (l.objid::bigint - case when l.objid::bigint >= 2147483648 then 4294967296 else 0 end)::integer = s.lock_key);
    select count(*) into v_live_count
    from spawn_bridge_shards s
    where s.worker <> p_worker;
    if v_inserted > 0 then
        update spawn_commands c set shard_total = p_shard_total,
            shard_index = spawn_fnv1a_shard_index(c.session_id, p_shard_total)
        where c.state not in ('finished', 'failed', 'cancelled') and (c.shard_total is distinct from p_shard_total
               or c.shard_index is distinct from spawn_fnv1a_shard_index(c.session_id, p_shard_total));
    elsif v_active_total is distinct from p_shard_total then
        if v_live_count > 0 then
            raise exception 'Bridge shard total % conflicts with active shard topology %', p_shard_total, v_active_total
                using errcode = '23P01';
        end if;
        update spawn_shard_topology set shard_total = p_shard_total, updated_at_ms = v_now
        where singleton;
        update spawn_commands c set shard_total = p_shard_total,
            shard_index = spawn_fnv1a_shard_index(c.session_id, p_shard_total)
        where c.state not in ('finished', 'failed', 'cancelled') and (c.shard_total is distinct from p_shard_total
               or c.shard_index is distinct from spawn_fnv1a_shard_index(c.session_id, p_shard_total));
    end if;
    if p_shard_total > 1 and exists (
           select 1
           from spawn_bridge_shards s
           where s.shard_total = p_shard_total and s.shard_index = p_shard_index and s.worker <> p_worker) then
        raise exception 'Bridge shard %/% is already owned by a live worker', p_shard_index, p_shard_total
            using errcode = '23P01';
    end if;
    insert into spawn_bridge_shards (worker, shard_index, shard_total, lock_key, registered_ms)
    values (p_worker, p_shard_index, p_shard_total, p_lock_key, v_now)
    on conflict (worker) do update set shard_index = excluded.shard_index, shard_total = excluded.shard_total,
        lock_key = excluded.lock_key, registered_ms = excluded.registered_ms, checked_ms = null, checked_pid = null,
        checked_backend_start = null, checked_executions = null;
end
$$;
drop function if exists spawn_unregister_bridge_shard(text);
create or replace function spawn_unregister_bridge_shard(p_worker text) returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    delete from spawn_bridge_shards where worker = p_worker;
end
$$;

-- Live shard coverage verified against granted PostgreSQL session advisory locks.
drop function if exists spawn_shard_coverage();
create or replace function spawn_shard_coverage() returns table (out_total   integer, out_present integer[]
) language plpgsql as $$
declare
    v_total  integer;
    v_db_oid oid := (select oid from pg_database where datname = current_database());
begin
    perform spawn_lock_migrate_shared();
    select t.shard_total into v_total
    from spawn_shard_topology t
    where t.singleton;
    if v_total is null then
        return;
    end if;
    return query
    select v_total, coalesce((
                select array_agg(distinct s.shard_index order by s.shard_index)
                from spawn_bridge_shards s
                where s.shard_total = v_total and exists (
                      select 1
                      from pg_locks l
                      where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                        and l.granted and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                                    then 4294967296 else 0 end)::integer = s.lock_key)), '{}'::integer[]);
end
$$;

-- Owner-only shard-filtered claim.
drop function if exists spawn_claim_shard(text, bigint, integer, integer);
create or replace function spawn_claim_shard(p_worker      text, p_ttl_ms      bigint, p_shard_index integer,
    p_shard_total integer, p_max_attempts integer default 0) returns table (out_id            bigint, out_attempt       integer,
    out_agent         text, out_session       text, out_action        jsonb, out_principal     text, out_created_at_ms bigint
) language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner claims sharded commands' using errcode = '42501';
    end if;
    if p_shard_total is null or p_shard_index is null or p_shard_total < 1 or p_shard_total > 65535 or p_shard_index < 0
       or p_shard_index >= p_shard_total then
        raise exception 'invalid shard partition %/%', p_shard_index, p_shard_total using errcode = '22023';
    end if;
    return query select * from spawn_claim_core(p_worker, p_ttl_ms, p_shard_index, p_shard_total, p_max_attempts);
end
$$;

-- Leave a claimed command unfinished and claimable again in `p_ms`: an input that waits for its turn.
create or replace function spawn_release(p_command bigint, p_attempt integer, p_ms      bigint
) returns boolean language plpgsql as $$
declare
    v_released boolean;
begin
    perform spawn_lock_migrate_shared();
    update spawn_commands c set lease_until_ms = spawn_now_ms() + greatest(p_ms, 0)
     where c.id = p_command and c.state not in ('finished', 'failed', 'cancelled') and c.lease_attempt = p_attempt
    returning true into v_released;
    return coalesce(v_released, false);
end $$;

-- #381: renew the CURRENT claim's lease while the Bridge is still handling the command inside its tick (in-tick lease renewal), so a.
create or replace function spawn_lease_renew(p_command bigint, p_attempt integer, p_ms      bigint
) returns boolean language plpgsql as $$
declare
    v_renewed boolean;
begin
    perform spawn_lock_migrate_shared();
    update spawn_commands c set lease_until_ms = spawn_now_ms() + greatest(p_ms, 0)
     where c.id = p_command and c.state not in ('finished', 'failed', 'cancelled') and c.lease_attempt = p_attempt
    returning true into v_renewed;
    return coalesce(v_renewed, false);
end $$;

create or replace function spawn_finish(p_command   bigint, p_attempt   integer, p_succeeded boolean, p_error     text
) returns text language plpgsql as $$
declare
    v_state     text;
    v_attempt   integer;
    v_agent     text;
    v_session   text;
    v_principal text;
begin
    perform spawn_lock_migrate_shared();
    select c.session_id into v_session from spawn_commands c where c.id = p_command;
    if v_session is null then
        return 'missing';
    end if;
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    select c.state, c.lease_attempt, c.agent_id, c.session_id, c.principal
        into v_state, v_attempt, v_agent, v_session, v_principal
        from spawn_commands c
        where c.id = p_command
        for update;
    if v_state is null then
        return 'missing';
    end if;
    if v_state in ('finished', 'failed', 'cancelled') then
        return 'already';
    end if;
    if v_attempt <> p_attempt then
        return 'stale';
    end if;
    -- Non-human failed commands transition to 'failed' (#108/#109).
    update spawn_commands c set state = case
                when p_succeeded then 'finished'
                when v_principal = 'human' then 'finished'
                else 'failed'
            end, succeeded = p_succeeded, error = p_error, finished_at_ms = spawn_now_ms()
        where c.id = p_command;
    perform spawn_append(v_agent, v_session, null, 'gateway', 'cmd_' || p_command || ':finished',
        jsonb_build_object('name', 'command.finished', 'detail', jsonb_build_object('command_id', p_command,
                'succeeded', p_succeeded, 'error', p_error)));
    return 'done';
end $$;

create or replace function spawn_cancel(p_command bigint, p_attempt integer, p_reason  text) returns text language plpgsql as $$
declare
    v_state   text;
    v_attempt integer;
    v_agent   text;
    v_session text;
begin
    perform spawn_lock_migrate_shared();
    select c.session_id into v_session from spawn_commands c where c.id = p_command;
    if v_session is null then
        return 'missing';
    end if;
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    select c.state, c.lease_attempt, c.agent_id, c.session_id into v_state, v_attempt, v_agent, v_session
        from spawn_commands c
        where c.id = p_command
        for update;
    if v_state is null then
        return 'missing';
    end if;
    if v_state in ('finished', 'failed', 'cancelled') then
        return 'already';
    end if;
    if p_attempt is not null and v_attempt <> p_attempt then
        return 'stale';
    end if;
    update spawn_commands c set state = 'cancelled', succeeded = null, error = p_reason, finished_at_ms = spawn_now_ms()
        where c.id = p_command;
    perform spawn_append(v_agent, v_session, null, 'gateway', 'cmd_' || p_command || ':finished',
        jsonb_build_object('name', 'command.finished', 'detail', jsonb_build_object('command_id', p_command, 'succeeded', false,
                'error', 'cancelled: ' || coalesce(p_reason, ''))));
    return 'done';
end $$;

create or replace view agent_commands as
select c.id, c.agent_id, c.session_id, c.idempotency_key, c.action, c.created_at_ms
from spawn_commands c;

create or replace function spawn_gateway_insert() returns trigger language plpgsql security definer as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    if not exists (
        select 1 from spawn_grants g
        where g.principal = spawn_principal() and g.scope = 'all' and spawn_grant_matches(g.agent_id, new.agent_id)) then
        raise exception 'principal % has no grant for agent %', session_user, new.agent_id using errcode = '42501';
    end if;
    -- A session belongs to the agent that first used it.
    if exists (select 1 from spawn_agent_sessions s
                where s.session_id = new.session_id and s.agent_id <> new.agent_id) then
        raise exception 'session % belongs to another agent than %', new.session_id, new.agent_id using errcode = '42501';
    end if;
    if exists (select 1 from spawn_agent_sessions s
                where s.agent_id = new.agent_id and s.session_id <> new.session_id) then
        raise exception 'agent % has another session than %', new.agent_id, new.session_id using errcode = '42501';
    end if;
    select s.out_id into v_id
        from spawn_submit(spawn_principal(), new.idempotency_key, new.agent_id, new.session_id, new.action) s;
    new.id := v_id;
    select c.created_at_ms into new.created_at_ms from spawn_commands c where c.id = v_id;
    return new;
end $$;
drop trigger if exists spawn_gateway_insert on agent_commands;
create trigger spawn_gateway_insert instead of insert on agent_commands
    for each row execute function spawn_gateway_insert();

create or replace view agent_state as
select p.session_id, p.agent_id, p.observation ->> 'state'      as state, p.observation ->> 'reason'     as reason,
    (p.observation ->> 'confidence')::float8 as confidence, (p.observation ->> 'based_on_seq')::bigint as based_on_seq,
    p.observation ->> 'judge'      as judge, p.observation_seq as session_seq, p.observation_at_ms as recorded_at_ms,
    p.observation_event_id as event_id, p.observation
from spawn_session_state p
where p.observation is not null;

create or replace view agent_timeline as
select e.session_id, e.session_seq, e.id, e.agent_id, e.execution_id, e.source, e.event_name, e.kind -> 'detail' as detail,
    e.recorded_at_ms
from spawn_events e
where e.source <> 'observer';

-- Judgements are read apart from the timeline: they describe the session instead of being part of it.
create or replace view agent_judgements as
select e.session_id, e.session_seq, e.id as event_id, e.agent_id, e.kind -> 'detail' -> 'observation' ->> 'state'  as state,
    e.kind -> 'detail' -> 'observation' ->> 'reason' as reason,
    (e.kind -> 'detail' -> 'observation' ->> 'based_on_seq')::bigint as based_on_seq,
    e.kind -> 'detail' -> 'observation' as observation, e.recorded_at_ms
from spawn_events e
where e.event_name = 'observation.recorded';

create or replace view agent_tasks as
select c.id as command_id, c.agent_id, c.session_id, c.action ->> 'type' as action, c.state, c.lease_worker, c.lease_attempt,
    c.succeeded, c.error, c.created_at_ms, c.finished_at_ms, coalesce(c.action ->> 'prompt', c.action ->> 'text') as prompt,
    c.principal
from spawn_commands c;

create or replace view agent_executions as
select s.session_id, s.agent_id, s.execution_id, s.kind -> 'detail' ->> 'engine'    as engine,
    -- Always the execution's own terminal; records no longer name it.
    'spawn-' || s.execution_id         as terminal, s.kind -> 'detail' ->> 'workspace' as workspace,
    s.recorded_at_ms as started_at_ms, x.kind -> 'detail' ->> 'cause'     as cause,
    (x.kind -> 'detail' ->> 'exit_code')::integer as exit_code, x.recorded_at_ms as ended_at_ms,
    -- The execution ends only when the Bridge writes its own end event.
    exists (
        select 1 from spawn_events r
        where r.event_name = 'execution.ended' and r.session_id = s.session_id and r.execution_id = s.execution_id
          and r.source <> 'bridge') as exit_reported, x.recorded_at_ms - s.recorded_at_ms as duration_ms,
    (s.kind -> 'detail' ->> 'command_id')::bigint as command_id,
    -- Columns added after the first are appended here, never inserted.
    (x.kind -> 'detail' ->> 'signal')::integer as signal,
    -- What the Bridge saw when no runner of its own ran the execution any more; null for an exit or a stop of a running engine.
    x.kind -> 'detail' ->> 'evidence' as evidence,
    -- What the engine was launched with, no secret in it (issue #79, `LaunchSummary`).
    case when jsonb_typeof(s.kind -> 'detail' -> 'launch') = 'object' then
        nullif(jsonb_strip_nulls(jsonb_build_object('relay_url',   s.kind -> 'detail' -> 'launch' ->> 'relay_url',
            'model',       s.kind -> 'detail' -> 'launch' ->> 'model',
            'small_model', s.kind -> 'detail' -> 'launch' ->> 'small_model',
            'config_dir',  s.kind -> 'detail' -> 'launch' ->> 'config_dir')), '{}'::jsonb)
    end as launch
from spawn_events s
left join lateral (
    select e.kind, e.recorded_at_ms
    from spawn_events e
    where e.event_name = 'execution.ended' and e.session_id = s.session_id and e.execution_id = s.execution_id
      and e.source = 'bridge' order by e.id limit 1) x on true
where s.event_name = 'execution.started';

create or replace view agent_artifacts as
select e.session_id, e.agent_id, e.execution_id, e.kind -> 'detail' -> 'artifact' ->> 'project'  as project,
    e.kind -> 'detail' -> 'artifact' ->> 'branch'   as branch, e.kind -> 'detail' -> 'artifact' ->> 'commit'   as commit_id,
    e.kind -> 'detail' ->> 'reason'                 as reason, e.session_seq, e.recorded_at_ms
from spawn_events e
where e.event_name = 'artifact.committed';

create or replace view agent_relations as
select e.session_id, e.agent_id, e.kind -> 'detail' ->> 'parent_session_id' as parent_session_id, e.recorded_at_ms
from spawn_events e
where e.event_name = 'session.linked';

-- One row per (session, ancestor).
create or replace view agent_lineage as
with recursive parent as (
    select distinct on (r.session_id) r.session_id, r.agent_id, r.parent_session_id
    from agent_relations r order by r.session_id, r.recorded_at_ms desc
), chain (session_id, agent_id, ancestor_session_id, depth) as (
    select p.session_id, p.agent_id, p.parent_session_id, 1
    from parent p
    union all
    select c.session_id, c.agent_id, p.parent_session_id, c.depth + 1
    from chain c
    join parent p on p.session_id = c.ancestor_session_id
    where c.depth < 64)
select session_id, agent_id, ancestor_session_id, depth from chain;

-- Events of one command: its gateway events and every event of the execution it created.
create or replace view agent_task_events as
select coalesce((e.kind -> 'detail' ->> 'command_id')::bigint, (s.kind -> 'detail' ->> 'command_id')::bigint) as command_id,
    e.session_id, e.agent_id, e.session_seq, e.id as event_id, e.execution_id, e.event_name, e.recorded_at_ms
from spawn_events e
left join spawn_events s on s.event_name = 'execution.started' and s.session_id = e.session_id
   and s.execution_id = e.execution_id
where e.event_name in ('command.accepted', 'command.finished') or s.id is not null;

-- Tool calls started and not completed or failed, in executions the Bridge has not ended.
create or replace view agent_open_tools as
select s.session_id, s.agent_id, s.execution_id, s.kind -> 'detail' ->> 'tool_use_id' as tool_use_id,
    s.kind -> 'detail' ->> 'tool_name'   as tool_name, s.session_seq, s.recorded_at_ms as started_at_ms
from spawn_events s
where s.event_name = 'tool.started' and not exists (
      select 1 from spawn_events c
      where c.session_id = s.session_id and c.event_name in ('tool.completed', 'tool.failed')
        and c.kind -> 'detail' ->> 'tool_use_id' = s.kind -> 'detail' ->> 'tool_use_id') and not exists (
      select 1 from spawn_events x
      where x.session_id = s.session_id and x.event_name = 'execution.ended' and x.source = 'bridge'
        and x.execution_id = s.execution_id);

-- Background jobs (a Bash `run_in_background`, a Monitor, a background Agent) an execution started and that have not ended, in.
create or replace view agent_open_jobs as
select s.session_id, s.agent_id, s.execution_id, s.id as event_id, s.kind -> 'detail' ->> 'job_id' as job_id,
    s.kind -> 'detail' ->> 'kind'   as job_kind, s.session_seq, s.recorded_at_ms as started_at_ms
from spawn_events s
where s.event_name = 'job.started' and not exists (
      select 1 from spawn_events e
      where e.session_id = s.session_id and e.event_name in ('job.started', 'job.ended')
        and e.kind -> 'detail' ->> 'job_id' = s.kind -> 'detail' ->> 'job_id' and e.session_seq > s.session_seq)
  and not exists (
      select 1 from spawn_events x
      where x.session_id = s.session_id and x.event_name = 'execution.ended' and x.source = 'bridge'
        and x.execution_id = s.execution_id);

-- Position of the log per session. This is not judgement lag; see docs/view-architecture.md section 4.1.
create or replace view agent_freshness as
select p.session_id, p.agent_id, p.last_session_seq, p.last_event_id, p.last_event_at_ms, p.event_count
from spawn_session_state p;

-- The raw tables, the projection and the views stay with the owner.
revoke all on spawn_events, spawn_commands, spawn_shard_topology, spawn_bridge_shards, spawn_grants, spawn_session_state, spawn_agent_sessions
    from public;
revoke select on agent_state, agent_timeline, agent_judgements, agent_tasks,
    agent_task_events, agent_executions, agent_artifacts, agent_relations,
    agent_lineage, agent_open_tools, agent_open_jobs, agent_freshness
    from public;
grant insert on agent_commands to public;
-- No select, not even of `id` (older schemas granted it for RETURNING): that would list every command's id.
revoke select on agent_commands from public;
revoke select (id) on agent_commands from public;

-- Submit through the gateway and return the command made: a new one, or the one an earlier call of this principal with this key made.
create or replace function spawn_gateway_submit(p_agent text, p_session text, p_key text, p_action jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    insert into agent_commands (agent_id, session_id, idempotency_key, action) values (p_agent, p_session, p_key, p_action)
    returning id into v_id;
    return v_id;
end $$;
revoke execute on function spawn_append(text, text, text, text, text, jsonb) from public;
revoke execute on function spawn_append_trusted(text, text, text, text, text, jsonb) from public;
revoke execute on function spawn_session_fold(text) from public;
revoke execute on function spawn_submit(text, text, text, text, jsonb) from public;
revoke execute on function spawn_claim(text, bigint, integer) from public;
revoke execute on function spawn_claim_shard(text, bigint, integer, integer, integer) from public;
revoke execute on function spawn_lease_renew(bigint, integer, bigint) from public;
revoke execute on function spawn_claim_dead_letter(integer, integer, integer) from public;
revoke execute on function spawn_fnv1a_shard_index(text, integer) from public;
revoke execute on function spawn_fnv1a_shard_owns(text, integer, integer) from public;
revoke execute on function spawn_commands_tag_shard_fn() from public;
revoke execute on function spawn_register_bridge_shard(text, integer, integer, integer) from public;
revoke execute on function spawn_unregister_bridge_shard(text) from public;
revoke execute on function spawn_shard_coverage() from public;
revoke execute on function spawn_release(bigint, integer, bigint) from public;
revoke execute on function spawn_finish(bigint, integer, boolean, text) from public;
revoke execute on function spawn_cancel(bigint, integer, text) from public;


-- Readers nothing calls are not kept.
drop function if exists spawn_read_relations();
drop function if exists spawn_read_executions(text);
drop function if exists spawn_read_artifacts(text);
drop function if exists spawn_read_task_events(text);
drop function if exists spawn_read_lineage(text);
drop function if exists spawn_read_open_tools(text);

-- The logins from before they were per database (`spawn_supervisor`, `spawn_reader`, `spawn_terminal`, one per cluster) lose everything.
do $$
declare
    v_role text;
begin
    if exists (select 1 from pg_roles where rolname = 'spawn_terminal' and rolcanlogin) then
        alter role spawn_terminal nologin;
    end if;
    foreach v_role in array array['spawn_supervisor', 'spawn_reader', 'spawn_terminal'] loop
        if exists (select 1 from pg_roles where rolname = v_role) then
            execute format('revoke all on all tables in schema %I from %I', current_schema(), v_role);
            execute format('revoke all on all sequences in schema %I from %I', current_schema(), v_role);
            execute format('revoke all on all functions in schema %I from %I', current_schema(), v_role);
            execute format('revoke all on schema %I from %I', current_schema(), v_role);
            -- The database's row is the cluster's: written only to take one.
            if exists (select 1 from pg_database d cross join lateral aclexplode(d.datacl) a
                        where d.datname = current_database()
                          and a.grantee = (select oid from pg_roles where rolname = v_role)) then
                execute format('revoke all on database %I from %I', current_database(), v_role);
            end if;
            if exists (select 1 from pg_roles where rolname = v_role and rolcanlogin) then
                raise warning 'role % from an earlier install can still log in; it has no access '
                              'here any more (this database''s logins are %): drop it once no '
                              'other database on the cluster uses it', v_role, spawn_login_role(v_role);
            end if;
        end if;
    end loop;
end
$$;


-- A migration without the owner's password turns this database's logins off (PostgresStore::migrate).
create or replace function spawn_logins_off() returns void language plpgsql as $$
declare
    v_role text;
begin
    foreach v_role in array array[spawn_login_role('spawn_supervisor'), spawn_login_role('spawn_reader'),
                                  spawn_login_role('spawn_human')] loop
        execute format('alter role %I with nologin password null', v_role);
    end loop;
    raise warning 'the database URL has no owner password: logins %, % and % are off (no login, '
                  'no password) until a migration with the owner''s password',
                  spawn_login_role('spawn_supervisor'), spawn_login_role('spawn_reader'), spawn_login_role('spawn_human');
end $$;
revoke execute on function spawn_logins_off() from public;

insert into spawn_grants (principal, agent_id, scope) values ('spawn_supervisor', '*', 'read'),
    ('spawn_supervisor', 'agent_worker_*', 'all')
on conflict (principal, agent_id) do nothing;

-- A person's idempotency key answers with its first command only for the request that made it.
create or replace function spawn_human_replay(p_id bigint, p_key text, p_session text, p_action jsonb)
returns bigint language plpgsql as $$
begin
    if not exists (select 1 from spawn_commands c
                    where c.id = p_id and c.principal = 'human' and c.session_id = p_session and c.action = p_action) then
        raise exception 'idempotency key % was already used for another input or key: send this one with a new key',
            quote_literal(p_key) using errcode = '23505';
    end if;
    return p_id;
end $$;
revoke execute on function spawn_human_replay(bigint, text, text, jsonb) from public;

-- A person's input from the web page (`spawn serve`, `POST /api/session/<id>/input`).
create or replace function spawn_human_input(p_session text, p_key text, p_text text)
returns bigint language plpgsql security definer as $$
declare
    v_agent text;
    v_action jsonb;
    v_first bigint;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not type as a person (only the spawn_human login does)', session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'an input needs an idempotency key of 1 to 256 bytes, no control character' using errcode = '22023';
    end if;
    if coalesce(btrim(p_text, E' \t\r\n'), '') = '' then
        raise exception 'an input needs text' using errcode = '22023';
    end if;
    if octet_length(p_text) > 8192 then
        raise exception 'an input is at most 8192 bytes, not %', octet_length(p_text) using errcode = '22023';
    end if;
    if p_text ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
        raise exception 'an input holds no control character but tab and line ends' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    select s.agent_id into v_agent from spawn_agent_sessions s where s.session_id = p_session;
    if v_agent is null and spawn_runtime_routed(p_session) then
        select a.agent_id into v_agent from agent_status a where a.session_id=p_session and a.live;
    end if;
    if v_agent is null then
        return null;
    end if;
    v_action := jsonb_build_object('type', 'input', 'text', p_text);
    -- A repeated key returns its first command even if the session stopped since (objective 040), for the same session and text only.
    select c.id into v_first from spawn_commands c
     where c.principal = 'human' and c.idempotency_key = p_key;
    if v_first is not null then
        return spawn_human_replay(v_first, p_key, p_session, v_action);
    end if;
    if not exists (select 1 from agent_status a where a.session_id = p_session and a.live) then
        raise exception '% runs no execution: an input needs a running engine; resume the session',
            p_session using errcode = '55000';
    end if;
    return (select spawn_human_replay(s.out_id, p_key, p_session, v_action)
              from spawn_submit('human', p_key, v_agent, p_session, v_action) s);
end $$;


-- A person's key from the web page (`spawn serve`, `POST /api/session/<id>/key`, backlog P1).
create or replace function spawn_human_key(p_session text, p_key text, p_name text)
returns bigint language plpgsql security definer as $$
declare
    v_agent text;
    v_first bigint;
    v_action jsonb;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not press keys as a person (only the spawn_human login does)',
            session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a key needs an idempotency key of 1 to 256 bytes, no control character' using errcode = '22023';
    end if;
    if p_name is null or (p_name not in ('escape', 'up', 'down', 'left', 'right', 'enter', 'y', 'n')
                          and p_name !~ '^(digit)?[1-9]$') then
        raise exception 'key % is not one of escape, up, down, left, right, enter, y, n, digit1 to digit9',
            coalesce(quote_literal(p_name), 'null') using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    select s.agent_id into v_agent from spawn_agent_sessions s where s.session_id = p_session;
    if v_agent is null and spawn_runtime_routed(p_session) then
        select a.agent_id into v_agent from agent_status a where a.session_id=p_session and a.live;
    end if;
    if v_agent is null then
        return null;
    end if;
    select c.id into v_first from spawn_commands c
     where c.principal = 'human' and c.idempotency_key = p_key;
    v_action := jsonb_build_object('type', 'key', 'key', case when p_name ~ '^[1-9]$' then 'digit' || p_name
                                        else p_name end);
    if v_first is not null then
        return spawn_human_replay(v_first, p_key, p_session, v_action);
    end if;
    if not exists (select 1 from agent_status a where a.session_id = p_session and a.live) then
        raise exception '% runs no execution: a key needs a running engine; resume the session',
            p_session using errcode = '55000';
    end if;
    return (select spawn_human_replay(s.out_id, p_key, p_session, v_action)
              from spawn_submit('human', p_key, v_agent, p_session, v_action) s);
end $$;


-- A person's message to the supervisor from the web page's Master Control (`spawn serve`, `POST /api/master/message`, issue #91 P1a).
create or replace function spawn_human_master_message(p_key text, p_text text, p_mode text)
returns jsonb language plpgsql security definer as $$
declare
    v_session constant text := 'session_supervisor';
    v_mode text := coalesce(p_mode, 'auto');
    v_agent text;
    v_action jsonb;
    v_first bigint;
    v_first_action jsonb;
    v_first_session text;
    v_live boolean;
    v_ahead bigint;
    v_stop bigint;
    v_steer bigint;
    v_wake bigint;
    v_wake_action jsonb;
    v_tags jsonb;
    v_input bigint;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not write to the supervisor as a person (only the spawn_human login does)',
            session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 240 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a message needs an idempotency key of 1 to 240 bytes, no control character' using errcode = '22023';
    end if;
    if v_mode not in ('auto', 'steer', 'queue', 'restart') then
        raise exception 'mode % is not one of auto, steer, queue, restart', quote_literal(v_mode) using errcode = '22023';
    end if;
    if coalesce(btrim(p_text, E' \t\r\n'), '') = '' then
        raise exception 'a message needs text' using errcode = '22023';
    end if;
    if octet_length(p_text) > 8192 then
        raise exception 'a message is at most 8192 bytes, not %', octet_length(p_text) using errcode = '22023';
    end if;
    if p_text ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
        raise exception 'a message holds no control character but tab and line ends' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    -- One message at a time decides on the supervisor's state.
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    select c.id, c.action, c.session_id into v_first, v_first_action, v_first_session
      from spawn_commands c
     where c.principal = 'human' and c.idempotency_key = p_key;
    if v_first is not null then
        -- The same request again: answered from the first call's record.
        if v_first_session is distinct from v_session or v_first_action ->> 'type' is distinct from 'input'
           or v_first_action ->> 'text' is distinct from p_text
           or v_first_action -> 'tags' ->> 0 is distinct from 'master:' || v_mode then
            raise exception 'idempotency key % was already used for another input or key: send this one with a new key',
                quote_literal(p_key) using errcode = '23505';
        end if;
        select max(substring(t from '^master-stop:([0-9]+)$')::bigint),
               max(substring(t from '^master-steer:([0-9]+)$')::bigint), max(substring(t from '^master-wake:([0-9]+)$')::bigint)
          into v_stop, v_steer, v_wake
          from jsonb_array_elements_text(coalesce(v_first_action -> 'tags', '[]'::jsonb)) t;
        return jsonb_build_object('command_id', v_first, 'wake_command_id', v_wake,
                                  'stop_command_id', v_stop, 'steer_command_id', v_steer,
                                  'session_id', v_session, 'mode', v_mode, 'principal', 'human', 'woke', v_wake is not null,
                                  'replayed', true);
    end if;
    if exists (select 1 from spawn_commands c
                where c.principal = 'human'
                  and c.idempotency_key in (p_key || ':stop', p_key || ':steer', p_key || ':wake')) then
        raise exception 'idempotency key % derives keys another request already used (%:stop, :steer or :wake): send this one with a new key',
            quote_literal(p_key), p_key using errcode = '23505';
    end if;
    select s.agent_id into v_agent from spawn_agent_sessions s where s.session_id = v_session;
    v_agent := coalesce(v_agent, 'agent_supervisor');
    v_live := exists (select 1 from agent_status a where a.session_id = v_session and a.live);
    -- A stop or discard not finished yet ends the execution it runs: the message needs a wake after it.
    select max(c.id) into v_ahead from spawn_commands c
     where c.session_id = v_session and c.state not in ('finished', 'failed', 'cancelled')
       and c.action ->> 'type' in ('stop', 'discard');
    if v_ahead is not null then
        v_live := false;
    end if;
    if v_live and v_mode = 'restart' then
        select spawn_human_replay(s.out_id, p_key || ':stop', v_session, jsonb_build_object('type', 'stop')) into v_stop
          from spawn_submit('human', p_key || ':stop', v_agent, v_session, jsonb_build_object('type', 'stop')) s;
        v_ahead := v_stop;
        v_live := false;
    elsif v_live and v_mode = 'steer' then
        select spawn_human_replay(s.out_id, p_key || ':steer', v_session,
                                  jsonb_build_object('type', 'key', 'key', 'escape')) into v_steer
          from spawn_submit('human', p_key || ':steer', v_agent, v_session,
                            jsonb_build_object('type', 'key', 'key', 'escape')) s;
    end if;
    if not v_live then
        -- A start or resume in flight after every stop ahead wakes it.
        select c.id into v_wake from spawn_commands c
         where c.session_id = v_session and c.state not in ('finished', 'failed', 'cancelled')
           and c.action ->> 'type' in ('start', 'resume') and c.id > coalesce(v_ahead, 0) order by c.id desc limit 1;
        if v_wake is null then
            v_wake_action := case
                when exists (select 1 from spawn_events e
                              where e.session_id = v_session and e.event_name = 'session.native_started')
                then jsonb_build_object('type', 'resume')
                -- A cold start runs the engine, model profile and model label of the session's newest start.
                else (select jsonb_strip_nulls(jsonb_build_object('type', 'start',
                          'engine', coalesce(n.action ->> 'engine', 'claude'), 'model', n.action -> 'model',
                          'model_label', n.action -> 'model_label',
                          'prompt', 'The owner wrote to you from the dashboard (Master '
                                    'Control) while you were stopped; the message follows '
                                    'as your next input. Read it, then go on with your work.'))
                        from (select 1) one
                        left join lateral (
                            select c.action from spawn_commands c
                             where c.session_id = v_session and c.action ->> 'type' = 'start'
                             order by c.id desc limit 1) n on true)
            end;
            select spawn_human_replay(s.out_id, p_key || ':wake', v_session, v_wake_action) into v_wake
              from spawn_submit('human', p_key || ':wake', v_agent, v_session, v_wake_action) s;
        end if;
    end if;
    v_tags := jsonb_build_array('master:' || v_mode);
    if v_stop is not null then
        v_tags := v_tags || to_jsonb('master-stop:' || v_stop);
    end if;
    if v_steer is not null then
        v_tags := v_tags || to_jsonb('master-steer:' || v_steer);
    end if;
    if v_wake is not null then
        v_tags := v_tags || to_jsonb('master-wake:' || v_wake);
    end if;
    v_action := jsonb_build_object('type', 'input', 'text', p_text, 'tags', v_tags);
    select spawn_human_replay(s.out_id, p_key, v_session, v_action) into v_input
      from spawn_submit('human', p_key, v_agent, v_session, v_action) s;
    return jsonb_build_object('command_id', v_input, 'wake_command_id', v_wake,
                              'stop_command_id', v_stop, 'steer_command_id', v_steer,
                              'session_id', v_session, 'mode', v_mode, 'principal', 'human',
                              'woke', v_wake is not null, 'replayed', false);
end $$;


-- Missions, tasks and residents (docs/fleet-architecture.md §3.2).
create table if not exists mission_missions (
    id            bigint generated by default as identity primary key,
    text          text   not null,
    origin        text   not null,
    sources       jsonb  not null default '[]'::jsonb,
    state         text   not null default 'open'
                  check (state in ('open', 'active', 'done', 'dropped')),
    summary       text,
    created_at_ms bigint not null,
    updated_at_ms bigint not null,
    -- Landing (§10.3): a gate (a scenarios directory in the controller's checkout) lands the tasks' work on the source, after the.
    gate            text,
    accept          text    not null default 'review' check (accept in ('review', 'gate')),
    budget          jsonb,
    baseline        text,
    halted          text,
    scenario_floor  integer not null default 0,
    gate_rejections integer not null default 0,
    gate_aborts     integer not null default 0,
    -- The latest infrastructure `aborted` verdict's retry due time (its record time plus the abort backoff 15/60/180 s).
    gate_abort_due_ms bigint,
    -- The gate's current run of `no_room` outcomes.
    gate_room_task     bigint,
    gate_room_since_ms bigint,
    gate_room_last_ms  bigint,
    gate_room_waits    integer not null default 0,
    gate_room_escalated boolean not null default false,
    -- An objective mission (§10.4): `{"backlog": <dir>, "resident": <name>}`.
    objectives      jsonb,
    -- The gate's current run of `host_fault` outcomes (the gate failed because the host did.
    gate_host_faults integer not null default 0,
    gate_host_task   bigint,
    gate_host_due_ms bigint,
    -- The gate's current run of `host_fault` outcomes whose evidence is a base that disagreed with itself (objective 033.
    gate_base_disagrees integer not null default 0,
    -- The objective of every rejection in the current run of `gate_rejections`, or null.
    gate_rejection_objective integer,
    -- The scenario file names (`*.sh`) the gate directory held at the gating that set `scenario_floor`.
    scenario_names jsonb,
    -- The halt the mission is in (null while it is not halted).
    halt_event      bigint,
    halt_at_ms      bigint,
    halt_gone       jsonb,
    -- Bounded automatic recovery of an abort-streak halt (PR self-heal).
    auto_resume_count integer not null default 0 check (auto_resume_count >= 0),
    last_auto_resume_ms bigint,
    -- The owner's pause the mission is in (`spawn mission pause`, objective 099.
    pause_event     bigint,
    pause_at_ms     bigint,
    pause_reason    text,
    -- The mission's latest `mission.unpaused` record (event id and time), null while it is paused or was never paused.
    unpause_event   bigint,
    unpause_at_ms   bigint);

create table if not exists mission_residents (
    name          text   primary key check (name ~ '^[a-z][a-z0-9_]{0,30}$'),
    agent_id      text   not null unique,
    session_id    text   not null unique,
    charter       text   not null,
    state         text   not null default 'proposed'
                  check (state in ('proposed', 'approved', 'retired')),
    proposed_by   text   not null,
    approved_by   text,
    created_at_ms bigint not null,
    updated_at_ms bigint not null);

create table if not exists mission_tasks (
    id            bigint generated by default as identity primary key,
    mission_id    bigint not null references mission_missions (id),
    kind          text   not null check (kind in ('resident', 'ephemeral')),
    agent_id      text   not null,
    session_id    text   not null,
    brief         text   not null,
    state         text   not null default 'assigned'
                  check (state in ('assigned', 'delivered', 'reported', 'revise',
                                   'accepted', 'cancelled', 'landing', 'landed')),
    revisions     integer not null default 0,
    review_note   text,
    command_id    bigint,
    report        text,
    created_by    text   not null,
    created_at_ms bigint not null,
    updated_at_ms bigint not null,
    -- Landing: the commit the gate judged and its base, the gate's log and metric, and, for an objective task, the objective and its.
    base            text,
    candidate       text,
    gate_log        text,
    metric          text,
    objective       integer,
    scenario        text,
    delivered_at_ms bigint,
    -- The models the task's worker runs on (docs/fleet-architecture.md, "Engine models").
    model           text   not null default 'default' check (model in ('default', 'cheap')),
    -- The owner's hold this landing task last waited behind (`task.held`, the `source.held` record's event id).
    held_by         bigint,
    -- The task this one re-issues (its `task.assigned` names it).
    reissue_of      bigint,
    -- The task this one continues (its `task.assigned` names it).
    continues       bigint,
    -- The task this one takes over (its `task.assigned` names it).
    reassign_of     bigint);

-- Columns added since the first shape of these tables (guarded by pg_attribute so re-runs never take AccessExclusiveLock).
do $$
declare
    v_col text[];
begin
    foreach v_col slice 1 in array array[
        array['gate', 'text'],
        array['accept', 'text not null default ''review'' check (accept in (''review'', ''gate''))'],
        array['budget', 'jsonb'],
        array['baseline', 'text'],
        array['halted', 'text'],
        array['scenario_floor', 'integer not null default 0'],
        array['gate_rejections', 'integer not null default 0'],
        array['gate_aborts', 'integer not null default 0'],
        array['gate_abort_due_ms', 'bigint'],
        array['gate_room_task', 'bigint'],
        array['gate_room_since_ms', 'bigint'],
        array['gate_room_last_ms', 'bigint'],
        array['gate_room_waits', 'integer not null default 0'],
        array['gate_room_escalated', 'boolean not null default false'],
        array['objectives', 'jsonb'],
        array['gate_host_faults', 'integer not null default 0'],
        array['gate_host_task', 'bigint'],
        array['gate_host_due_ms', 'bigint'],
        array['gate_base_disagrees', 'integer not null default 0'],
        array['gate_rejection_objective', 'integer'],
        array['scenario_names', 'jsonb'],
        array['halt_event', 'bigint'],
        array['halt_at_ms', 'bigint'],
        array['halt_gone', 'jsonb'],
        array['auto_resume_count', 'integer not null default 0 check (auto_resume_count >= 0)'],
        array['last_auto_resume_ms', 'bigint'],
        array['pause_event', 'bigint'],
        array['pause_at_ms', 'bigint'],
        array['pause_reason', 'text'],
        array['unpause_event', 'bigint'],
        array['unpause_at_ms', 'bigint'],
        array['node_labels', 'text[] not null default ''{}''']
    ] loop
        if not exists (select 1 from pg_attribute
                        where attrelid = 'mission_missions'::regclass and attname = v_col[1] and not attisdropped) then
            execute format('alter table mission_missions add column %I %s', v_col[1], v_col[2]);
        end if;
    end loop;
end $$;
-- A mission halted before its halt was folded: its latest `mission.halted`.
update mission_missions m set halt_event = h.id, halt_at_ms = h.recorded_at_ms,
       halt_gone = case when jsonb_typeof(h.r -> 'gone') = 'array' then h.r -> 'gone' end
  from (select distinct on (e.kind -> 'detail' -> 'record' ->> 'id') e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.halted'
         order by e.kind -> 'detail' -> 'record' ->> 'id', e.id desc) h
 where m.halted is not null and m.halt_event is null and h.r ->> 'id' = m.id::text;
do $$
declare
    v_col text[];
begin
    foreach v_col slice 1 in array array[
        array['base', 'text'],
        array['candidate', 'text'],
        array['gate_log', 'text'],
        array['metric', 'text'],
        array['objective', 'integer'],
        array['scenario', 'text'],
        array['delivered_at_ms', 'bigint'],
        array['model', 'text not null default ''default'' check (model in (''default'', ''cheap''))'],
        array['held_by', 'bigint'],
        array['reissue_of', 'bigint'],
        array['continues', 'bigint'],
        array['reassign_of', 'bigint'],
        array['gate_load_sensitive_pushed', 'text'],
        array['gate_load_sensitive_scenarios', 'jsonb'],
        array['gate_parked_pushed', 'text'],
        array['pinned', 'boolean not null default false'],
        array['stolen_at_ms', 'bigint'],
        array['difficulty', 'smallint not null default 2 check (difficulty in (1, 2, 3))'],
        array['preset_id', 'text'],
        array['first_preset_id', 'text'],
        array['quality_rejections', 'integer not null default 0'],
        array['engine', 'text'],
        array['model_label', 'text'],
        array['report_contract', 'text'],
        array['placement', 'text check (placement in (''local'', ''remote''))']
    ] loop
        if not exists (select 1 from pg_attribute
                        where attrelid = 'mission_tasks'::regclass and attname = v_col[1] and not attisdropped) then
            execute format('alter table mission_tasks add column %I %s', v_col[1], v_col[2]);
        end if;
    end loop;
    if not exists (select 1 from pg_attribute
                    where attrelid = 'mission_residents'::regclass and attname = 'pool' and not attisdropped) then
        alter table mission_residents add column pool text;
    end if;
end $$;
-- A record's id as the fold reads it.
create or replace function spawn_record_id(p_value text) returns bigint language plpgsql immutable as $$
begin
    return p_value::bigint;
exception
    when invalid_text_representation or numeric_value_out_of_range then
        return null;
end
$$;
revoke execute on function spawn_record_id(text) from public;

-- Whether the task went over its budget (`task.over_budget`).
do $$
begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'mission_tasks'::regclass and attname = 'over_budget' and not attisdropped) then
        alter table mission_tasks add column over_budget boolean not null default false;
        update mission_tasks k set over_budget = true
         where exists (select 1 from spawn_events e
                        where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                          and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.over_budget'
                          -- By value, as the fold reads it: "0001" is task 1.
                          and spawn_record_id(e.kind -> 'detail' -> 'record' ->> 'id') = k.id);
    end if;
end
$$;

-- Placement column is ensured in the guarded mission_tasks migration block above.

-- Agent grading: a grade or difficulty's rank from its wire name (`l1` to `l3`), or from a bare rank (`1` to `3`) as a record might hold.
create or replace function spawn_grade_rank(p_grade text) returns smallint language sql immutable as $$
    select case p_grade when 'l1' then 1 when 'l2' then 2 when 'l3' then 3
                        when '1' then 1 when '2' then 2 when '3' then 3 end::smallint
$$;
revoke execute on function spawn_grade_rank(text) from public;

-- The first task states had no landing: a check from then is replaced, once.
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conrelid = 'mission_tasks'::regclass and conname = 'mission_tasks_state_check'
                      and pg_get_constraintdef(oid) like '%''landed''%') then
        alter table mission_tasks drop constraint if exists mission_tasks_state_check;
        alter table mission_tasks add constraint mission_tasks_state_check
            check (state in ('assigned', 'delivered', 'reported', 'revise', 'accepted', 'cancelled', 'landing', 'landed'));
    end if;
end
$$;
create index if not exists mission_tasks_agent on mission_tasks (agent_id, id);
create index if not exists mission_tasks_mission_id on mission_tasks (mission_id, id);
create index if not exists mission_tasks_state_updated on mission_tasks (state, updated_at_ms);
create index if not exists mission_tasks_session on mission_tasks (session_id)
    where session_id is not null;
create index if not exists mission_tasks_agent_created on mission_tasks (agent_id, created_at_ms desc);
create index if not exists mission_tasks_created_id on mission_tasks (created_at_ms, id);
create index if not exists mission_tasks_reissue_of on mission_tasks (reissue_of)
    where reissue_of is not null;
create index if not exists mission_tasks_reassign_of on mission_tasks (reassign_of)
    where reassign_of is not null;

-- Multi-agent coordination (`spawn_core::coord`).
create table if not exists coord_contracts (
    task     bigint  not null,
    revision integer not null check (revision >= 1),
    mission  bigint  not null,
    source   text    not null,
    digest   text    not null check (digest ~ '^sha256:[0-9a-f]{64}$'),
    contract jsonb   not null,
    event    bigint  not null,
    at_ms    bigint  not null,
    valid_digests text[] not null default array[]::text[],
    primary key (task, revision));
alter table coord_contracts add column if not exists valid_digests text[] not null default array[]::text[];
create index if not exists coord_contracts_digest on coord_contracts (digest);

-- `coord_chain_bundles`: self-authenticating verified `ChainBundle` JSON sealed at landing time so a thin control plane without local D6.
create table if not exists coord_chain_bundles (
    task         bigint primary key references mission_tasks (id) on delete cascade,
    chain_digest text   not null check (chain_digest ~ '^sha256:[0-9a-f]{64}$'),
    bundle       jsonb  not null,
    sealed_at_ms bigint not null);
alter table coord_chain_bundles add column if not exists bundle_sha256 text;
create or replace function spawn_coord_chain_bundle_sha256() returns trigger language plpgsql as $$
begin
    new.bundle_sha256 := encode(sha256(convert_to(new.bundle::text, 'UTF8')), 'hex');
    return new;
end $$;
revoke execute on function spawn_coord_chain_bundle_sha256() from public;
drop trigger if exists coord_chain_bundles_sha256 on coord_chain_bundles;
create trigger coord_chain_bundles_sha256 before insert or update on coord_chain_bundles
    for each row execute function spawn_coord_chain_bundle_sha256();
update coord_chain_bundles
   set bundle_sha256 = encode(sha256(convert_to(bundle::text, 'UTF8')), 'hex')
 where bundle_sha256 is null;

-- `coord_splits`: immutable fission split provenance (`SplitEdge`) recorded atomically when a parent task splits into 1..=4 child tasks.
create table if not exists coord_splits (
    parent_contract text primary key check (parent_contract ~ '^sha256:[0-9a-f]{64}$'),
    parent_task     bigint not null references mission_tasks (id) on delete cascade,
    mission         bigint not null,
    parent_depth    integer not null check (parent_depth >= 0),
    parent_budget   bigint not null check (parent_budget > 0),
    children        text[] not null check (cardinality(children) between 1 and 4),
    child_budgets   bigint[] not null check (cardinality(child_budgets) = cardinality(children)),
    split_edge      jsonb not null,
    at_ms           bigint not null);
drop index if exists coord_splits_mission;

-- `coord_leases`: the leases of each open task's latest contract revision, on its source.
create table if not exists coord_leases (
    source   text    not null,
    kind     text    not null check (kind in ('file', 'dir')),
    path     text    not null,
    mode     text    not null check (mode in ('exclusive', 'shared')),
    task     bigint  not null,
    revision integer not null,
    primary key (task, kind, path));
create index if not exists coord_leases_source on coord_leases (source, path);

-- `coord_decisions`: every decision of the supervisor or the owner (`decision.recorded`), by digest.
create table if not exists coord_decisions (
    digest        text   primary key check (digest ~ '^sha256:[0-9a-f]{64}$'),
    about         text   not null check (about in ('mission', 'task', 'fleet')),
    about_id      bigint,
    supersedes    text,
    superseded_by text,
    text          text   not null,
    decision      jsonb  not null,
    event         bigint not null,
    at_ms         bigint not null,
    check ((about = 'fleet') = (about_id is null)));
create index if not exists coord_decisions_in_force on coord_decisions (about, about_id)
    where superseded_by is null;

-- Whether task `p_task` is open, the one reading of it the leases use.
create or replace function spawn_coord_task_open(p_task bigint) returns boolean language sql stable as $$
    select exists (
        select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = p_task and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
                or (k.state = 'accepted' and m.gate is not null)))
$$;
revoke execute on function spawn_coord_task_open(bigint) from public;

-- Whether contract `p_next` only extends `p_prev` with shared leases, as the dispatcher's automatic extension does.
create or replace function spawn_coord_shared_extension(p_prev jsonb, p_next jsonb) returns boolean language sql immutable as $$
    select (p_prev - 'revision' - 'leases') = (p_next - 'revision' - 'leases') and (p_next -> 'leases') @> (p_prev -> 'leases')
       and jsonb_array_length(p_next -> 'leases') > jsonb_array_length(p_prev -> 'leases') and not exists (
           select 1 from jsonb_array_elements(p_next -> 'leases') as l(lease)
            where not (p_prev -> 'leases') @> jsonb_build_array(l.lease) and l.lease ->> 'mode' is distinct from 'shared')
$$;
revoke execute on function spawn_coord_shared_extension(jsonb, jsonb) from public;

-- `valid_digests` of revision `p_revision` of task `p_task`'s contract (digest `p_digest`, JSON `p_contract`), as spawn_control_apply.
create or replace function spawn_coord_valid_digests(p_task bigint, p_revision integer, p_digest text, p_contract jsonb)
returns text[] language sql stable as $$
    with recursive back (revision, digest, contract, valid, later) as (
        select p_revision, p_digest, p_contract, array[]::text[], array[]::text[]
        union all
        select p.revision, p.digest, p.contract, p.valid_digests, b.digest || b.later
          from back b
          join coord_contracts p on p.task = p_task and p.revision = b.revision - 1
         where cardinality(b.valid) = 0 and spawn_coord_shared_extension(p.contract, b.contract) is true)
    select case when cardinality(b.valid) > 0 then b.valid else array[b.digest] end || b.later
      from back b order by b.revision limit 1
$$;
revoke execute on function spawn_coord_valid_digests(bigint, integer, text, jsonb) from public;

-- The digests a drift of task `p_task` may name while revision `p_revision` is its latest.
create or replace function spawn_coord_held_digests(p_task bigint, p_revision integer) returns text[] language sql stable as $$
    select case when cardinality(c.valid_digests) > 0 then c.valid_digests
                else spawn_coord_valid_digests(c.task, c.revision, c.digest, c.contract) end
      from coord_contracts c where c.task = p_task and c.revision = p_revision
$$;
revoke execute on function spawn_coord_held_digests(bigint, integer) from public;

-- Repair every task's `valid_digests` by the fold's own forward-chain rule (the same rule spawn_coord_valid_digests applies on read).
with recursive chain (task, revision, digest, contract, expected) as (
    select c.task, c.revision, c.digest, c.contract, array[c.digest]::text[]
      from coord_contracts c
     where not exists (
               select 1 from coord_contracts p
                where p.task = c.task and p.revision = c.revision - 1)
    union all
    select n.task, n.revision, n.digest, n.contract, case when spawn_coord_shared_extension(ch.contract, n.contract) is true
                then ch.expected || n.digest
                else array[n.digest]::text[] end
      from chain ch
      join coord_contracts n on n.task = ch.task and n.revision = ch.revision + 1)
update coord_contracts c set valid_digests = ch.expected
  from chain ch
 where c.task = ch.task and c.revision = ch.revision and c.valid_digests is distinct from ch.expected;

-- Whether lease (`p_kind`, `p_root`) covers `p_path`.
create or replace function spawn_coord_lease_covers(p_kind text, p_root text, p_path text)
returns boolean language sql immutable parallel safe as $$
    select p_path = p_root or (p_kind = 'dir' and starts_with(p_path, p_root || '/'))
$$;
revoke execute on function spawn_coord_lease_covers(text, text, text) from public;

-- Whether two leases collide: one covers the other's root, and either is exclusive (shared with shared never collides).
create or replace function spawn_coord_leases_conflict(
    p_kind text, p_root text, p_mode text, p_other_kind text, p_other_root text, p_other_mode text)
returns boolean language sql immutable parallel safe as $$
    select (spawn_coord_lease_covers(p_kind, p_root, p_other_root)
            or spawn_coord_lease_covers(p_other_kind, p_other_root, p_root)) and 'exclusive' in (p_mode, p_other_mode)
$$;
revoke execute on function spawn_coord_leases_conflict(text, text, text, text, text, text)
    from public;

-- The lock of a source's leases: a control-namespace key below zero, apart from the mission keys (0 and up, spawn_mission_lock_key).
create or replace function spawn_coord_source_lock_key(p_source text) returns integer language sql immutable parallel safe as $$
    select -1 - (hashtext(p_source) & 2147483647)
$$;
revoke execute on function spawn_coord_source_lock_key(text) from public;

-- The leases mission `p_mission`'s accepted tasks take back when a gate is restored (a gate lands them again, so they are open again).
create or replace function spawn_coord_reopened_leases(p_mission bigint)
returns table (task bigint, revision integer, source text, kind text, path text, mode text) language sql stable as $$
    select c.task, c.revision, c.source, p.kind, p.root #>> '{}', min(l.lease ->> 'mode')
      from (select distinct on (x.task) x.task, x.revision, x.source, x.contract
              from coord_contracts x join mission_tasks k on k.id = x.task
             where k.mission_id = p_mission and k.state = 'accepted'
               and not exists (select 1 from coord_leases h where h.task = k.id) order by x.task, x.revision desc) c
     cross join lateral jsonb_array_elements(c.contract -> 'leases') as l(lease)
     cross join lateral jsonb_each(l.lease -> 'path') as p(kind, root)
     group by c.task, c.revision, c.source, p.kind, p.root #>> '{}'
$$;
revoke execute on function spawn_coord_reopened_leases(bigint) from public;

-- The grading catalog (docs/agent-grading.md).
create table if not exists grading_presets (
    preset_id        text    primary key check (preset_id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    engine_label     text    not null,
    model_label      text    not null,
    model_profile    text    not null check (model_profile in ('default', 'cheap')),
    cost_rank        integer not null check (cost_rank >= 0),
    state            text    not null default 'unexamined'
                     check (state in ('unexamined', 'active', 'demoted', 'disabled')),
    onboarded_grade  smallint check (onboarded_grade in (1, 2, 3)),
    calibrated_grade smallint check (calibrated_grade in (1, 2, 3)),
    locked_grade     smallint check (locked_grade in (1, 2, 3)),
    window_start_ms  bigint  not null,
    created_at_ms    bigint  not null,
    updated_at_ms    bigint  not null,
    last_event       bigint  not null);

-- Agent grading phase 2: the named execution profile a preset stands for (`opus-max`, `local-qwen`, ....
alter table grading_presets add column if not exists execution_profile text
    check (execution_profile ~ '^[a-z0-9][a-z0-9_-]{0,63}$' and execution_profile not in ('default', 'cheap'));

-- Until when routing skips the preset (`preset.cooling`): a quota-exhausted engine's account, or a person's hold.
alter table grading_presets add column if not exists cooling_until_ms bigint;

-- When true, routing skips the preset for interactive tasks (`preset.urgency_changed`); async tasks remain eligible.
alter table grading_presets add column if not exists async_only boolean not null default false;

-- Calibration's window: the tasks first assigned to a preset, at one difficulty, newest first (spawn-postgres grading.rs `OUTCOMES`).
create index if not exists mission_tasks_first_preset on mission_tasks (first_preset_id, difficulty, updated_at_ms)
    where first_preset_id is not null;

-- The owner's holds on mission sources (docs/fleet-architecture.md §10.3, "Landing.
create table if not exists mission_source_holds (
    source     text   primary key,
    hold       bigint not null,
    main       text   not null,
    by         text   not null,
    reason     text,
    held_at_ms bigint not null,
    expires_ms bigint not null);

-- The objectives retired by hand (objective 210, GitHub #65).
create table if not exists mission_retired_objectives (
    mission_id bigint  not null,
    objective  integer not null,
    by         text    not null,
    reason     text    not null,
    caller     text    not null,
    event      bigint  not null,
    at_ms      bigint  not null,
    primary key (mission_id, objective));

-- The task whose leases task `p_task` takes over with its contract.
create or replace function spawn_coord_handover_predecessor(p_task bigint) returns bigint language sql stable as $$
    select p.id
      from mission_tasks k join mission_tasks p on p.id = k.continues
     where k.id = p_task and p.mission_id = k.mission_id and k.objective is not null and p.objective = k.objective
       and p.over_budget and not spawn_coord_task_open(p.id) and not exists (select 1 from mission_retired_objectives r
                        where r.mission_id = p.mission_id and r.objective = p.objective)
$$;
revoke execute on function spawn_coord_handover_predecessor(bigint) from public;

-- A source whose main is red on a check (docs/fleet-architecture.md §10.3, "Main is red".
create table if not exists mission_source_reds (
    source             text   not null,
    scenario           text   not null,
    event              bigint not null,
    main               text   not null,
    failures           jsonb  not null,
    since_ms           bigint not null,
    red_ms             bigint not null,
    tasks              jsonb  not null default '[]'::jsonb,
    primary key (source, scenario));

-- The SOURCE-LEVEL probe ledger for the red-main condition (issue #373).
create table if not exists mission_source_red_probes (
    source             text   primary key,
    probed_ms          bigint,
    probed_candidates  jsonb  not null default '[]'::jsonb);

-- One-time, catalog-guarded in-place migration for the composite identity (PR #521 R2).
do $migrate_mission_source_reds_r2$
declare
    v_legacy_pk boolean := false;
    v_has_probed_ms boolean := false;
    v_has_probed_candidates boolean := false;
begin
    if to_regclass('mission_source_reds') is null then
        return;
    end if;
    -- Legacy identity: the primary key is exactly the single `source` column (every shape from f57186e75 through 92a768369).
    select exists (
        select 1
          from pg_constraint c
          join pg_attribute a on a.attrelid = c.conrelid and a.attnum = c.conkey[1]
         where c.conrelid = 'mission_source_reds'::regclass and c.contype = 'p' and array_length(c.conkey, 1) = 1
           and a.attname = 'source') into v_legacy_pk;
    if not v_legacy_pk then
        return;
    end if;
    select exists (
        select 1 from pg_attribute
         where attrelid = 'mission_source_reds'::regclass and attname = 'probed_ms' and not attisdropped
    ) into v_has_probed_ms;
    select exists (
        select 1 from pg_attribute
         where attrelid = 'mission_source_reds'::regclass and attname = 'probed_candidates' and not attisdropped
    ) into v_has_probed_candidates;
    -- 1) Backfill the source-level probe ledger from the fused columns.
    if v_has_probed_ms and v_has_probed_candidates then
        insert into mission_source_red_probes (source, probed_ms, probed_candidates)
        select source, probed_ms, probed_candidates
          from mission_source_reds;
    elsif v_has_probed_ms then
        insert into mission_source_red_probes (source, probed_ms, probed_candidates)
        select source, probed_ms, '[]'::jsonb
          from mission_source_reds;
    elsif v_has_probed_candidates then
        insert into mission_source_red_probes (source, probed_ms, probed_candidates)
        select source, null::bigint, probed_candidates
          from mission_source_reds;
    else
        insert into mission_source_red_probes (source, probed_ms, probed_candidates)
        select source, null::bigint, '[]'::jsonb
          from mission_source_reds;
    end if;
    -- 2) Rebuild the episode table in the canonical shape and physical order (the upgrade harness compares raw ordinal positions and the.
    execute $reds_r2_new_ddl$
        create table mission_source_reds_new (
            source    text   not null,
            scenario  text   not null,
            event     bigint not null,
            main      text   not null,
            failures  jsonb  not null,
            since_ms  bigint not null,
            red_ms    bigint not null,
            tasks     jsonb  not null default '[]'::jsonb,
            primary key (source, scenario)
        )
    $reds_r2_new_ddl$;
    -- Static copy (same lock-order-audit reason as the backfill above).
    insert into mission_source_reds_new (source, scenario, event, main, failures, since_ms, red_ms, tasks)
    select source, scenario, event, main, failures, since_ms, red_ms, tasks
      from mission_source_reds;
    execute 'drop table mission_source_reds';
    execute 'alter table mission_source_reds_new rename to mission_source_reds';
    execute 'alter index mission_source_reds_new_pkey rename to mission_source_reds_pkey';
end
$migrate_mission_source_reds_r2$;

-- Issue #523: the idempotent upgrade reconcile of red ledgers orphaned by missions that closed before the fold gained source-red cleanup.

-- What went wrong, in the record (docs/fleet-architecture.md, "Alerts"; docs/storage.md, "Alerts").
create table if not exists spawn_alerts (
    key              text    primary key,
    kind             text    not null,
    subject          text    not null,
    state            text    not null,
    notice           boolean not null default false,
    text             text,
    evidence         jsonb   not null default '{}'::jsonb,
    fired_event_id   bigint  not null,
    fired_at_ms      bigint  not null,
    cleared_event_id bigint,
    cleared_at_ms    bigint,
    cleared_evidence jsonb);
create index if not exists spawn_alerts_time on spawn_alerts (fired_at_ms);
create index if not exists spawn_alerts_open on spawn_alerts (kind, fired_at_ms, key)
    where state = 'open';
create index if not exists spawn_alerts_kind on spawn_alerts (kind, fired_at_ms, key);
create index if not exists spawn_alerts_cleared_time on spawn_alerts (cleared_at_ms)
    where cleared_at_ms is not null;
create index if not exists spawn_alerts_notice_time on spawn_alerts (fired_at_ms, fired_event_id, key)
    where state = 'notice' and notice;

-- The owner's judgement of an alert (objective 092, `spawn alert judge`).
do $$ begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_alerts'::regclass and attname = 'verdict' and not attisdropped) then
        alter table spawn_alerts add column verdict text;
    end if;
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_alerts'::regclass and attname = 'judged_at_ms' and not attisdropped) then
        alter table spawn_alerts add column judged_at_ms bigint;
    end if;
end $$;

-- When each open agent_stuck alert's session was last scored (its latest judgement carrying `stuck`).
create or replace view spawn_alert_scores as
select a.key, (select max(e.recorded_at_ms) from spawn_events e
         where e.session_id = a.subject and e.event_name = 'observation.recorded'
           and e.kind -> 'detail' -> 'observation' ? 'stuck') as scored_at_ms
from spawn_alerts a
where a.kind = 'agent_stuck' and a.state = 'open';

-- What the fleet's model calls cost (objective 041.
create table if not exists spawn_cost_messages (
    message_id         text    primary key,
    execution_id       text    not null,
    agent_id           text    not null,
    session_id         text    not null,
    task_id            bigint,
    mission_id         bigint,
    model              text    not null,
    at_ms              bigint  not null,
    input_tokens       bigint  not null,
    output_tokens      bigint  not null,
    cache_write_tokens bigint  not null,
    cache_read_tokens  bigint  not null,
    usd                numeric,
    rates              jsonb,
    -- The newest `model.usage` event folded into the row, and its time.
    event_id           bigint  not null,
    event_at_ms        bigint  not null,
    recorded_at_ms     bigint  not null);
create index if not exists spawn_cost_messages_time on spawn_cost_messages (at_ms);
create index if not exists spawn_cost_messages_mission on spawn_cost_messages (mission_id, at_ms);
create index if not exists spawn_cost_messages_event on spawn_cost_messages (event_at_ms);
-- A task's latest call (`spawn_task_models`), read per task on the board.
create index if not exists spawn_cost_messages_task on spawn_cost_messages (task_id, at_ms)
    where task_id is not null;
create index if not exists spawn_cost_messages_execution on spawn_cost_messages (execution_id, at_ms);
create index if not exists spawn_cost_messages_unpriced on spawn_cost_messages (model)
    where usd is null and rates is null;
drop index if exists spawn_events_coverage_execution;

-- One message's cost at `p_rates` (`{input, output, cache_write, cache_read}`, US dollars per million tokens).
create or replace function spawn_cost_usd(p_rates jsonb, p_input bigint, p_output bigint,
                                          p_cache_write bigint, p_cache_read bigint)
returns numeric language sql immutable as $$
    select case when jsonb_typeof(p_rates) = 'object' then
        (p_input * (p_rates ->> 'input')::numeric + p_output * (p_rates ->> 'output')::numeric
         + p_cache_write * (p_rates ->> 'cache_write')::numeric
         + p_cache_read * (p_rates ->> 'cache_read')::numeric) / 1000000 end
$$;

-- The loop seeds defaults.
create table if not exists spawn_model_prices (
    model text primary key check (model <> ''),
    rates jsonb not null check (jsonb_typeof(rates) = 'object'
        and rates ?& array['input','output','cache_write','cache_read']
        and rates - array['input','output','cache_write','cache_read'] = '{}'
        and not jsonb_path_exists(rates, '$.* ? (@.type() != "number" || @ < 0)')),
    source text not null check (source in ('builtin','override','registered')),
    updated_at_ms bigint not null);

create or replace function spawn_cost_catalog(p_prices jsonb) returns jsonb language sql stable as $$
    select p_prices || coalesce(jsonb_object_agg(model, rates), '{}')
      from spawn_model_prices
$$;

-- The price of one model name under `p_prices` (`{<model>.
create or replace function spawn_cost_price_lookup(p_prices jsonb, p_model text) returns jsonb language sql immutable as $$
    with forms(v_ord, v) as (
        values (1, p_model),
               (2, regexp_replace(p_model, '^((passthrough/)?accounts/fireworks/(models|routers)|passthrough|anthropic|openai|google|deepseek|openrouter|vertex_ai|gemini|cursor|xai)/', '')),
               (3, lower(p_model)),
               (4, regexp_replace(lower(p_model), '^((passthrough/)?accounts/fireworks/(models|routers)|passthrough|anthropic|openai|google|deepseek|openrouter|vertex_ai|gemini|cursor|xai)/', ''))),
         keys(v_ord, s_ord, k) as (
        select f.v_ord, s.s_ord, s.k from forms f cross join lateral (values
               (1, f.v),
               (2, regexp_replace(f.v, '-(low|medium|high|xhigh|max|ultrafast)$', '')),
               (3, regexp_replace(f.v, '-[0-9]{6,8}$', '')),
               (4, regexp_replace(regexp_replace(f.v, '-(low|medium|high|xhigh|max|ultrafast)$', ''), '-[0-9]{6,8}$', '')),
               (5, regexp_replace(regexp_replace(f.v, '-[0-9]{6,8}$', ''), '-(low|medium|high|xhigh|max|ultrafast)$', ''))) s(s_ord, k))
    select (select p_prices -> k from keys
             where nullif(k, '') is not null and p_prices -> k is not null order by v_ord, s_ord limit 1)
      where p_prices is not null and nullif(p_model, '') is not null
$$;

-- The transcript archive's part of the cost record (objective 048).
create table if not exists spawn_cost_archive_files (
    agent_id      text   not null,
    file          text   not null,
    length        bigint not null,
    modified_ms   bigint not null,
    counted_at_ms bigint not null,
    primary key (agent_id, file));

-- The other Claude Code sessions on this host (cost coverage, lead's scope OK 2026-11-17 16:39).
create table if not exists spawn_cost_session_messages (
    message_id         text    primary key,
    project            text    not null,
    session_id         text    not null,
    model              text    not null,
    at_ms              bigint  not null,
    input_tokens       bigint  not null,
    output_tokens      bigint  not null,
    cache_write_tokens bigint  not null,
    cache_read_tokens  bigint  not null,
    usd                numeric,
    rates              jsonb,
    recorded_at_ms     bigint  not null);
create index if not exists spawn_cost_session_messages_time on spawn_cost_session_messages (at_ms);
create index if not exists spawn_cost_session_messages_unpriced
    on spawn_cost_session_messages (model) where usd is null and rates is null;

-- Each transcript file the sessions' count read, and how far.
create table if not exists spawn_cost_session_files (
    file          text   primary key,
    inode         bigint not null,
    offset_bytes  bigint not null check (offset_bytes >= 0),
    length        bigint not null check (length >= 0),
    modified_ms   bigint not null,
    read_at_ms    bigint not null);

-- One-time backfill of rows the fleet's newer model names left unpriced (owner only; the loop calls it once at start).
create or replace function spawn_cost_backfill_unpriced(p_prices jsonb) returns bigint language plpgsql security definer as $$
declare
    v_messages bigint;
    v_node_buckets bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not backfill costs', session_user using errcode = '42501';
    end if;
    if jsonb_typeof(p_prices) is distinct from 'object' then
        raise exception 'the prices are a JSON object, not %', p_prices;
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957341);
    p_prices := spawn_cost_catalog(p_prices);
    with picks as (
        select c.ctid as ctid, spawn_cost_price_lookup(p_prices, c.model) as rates
          from spawn_cost_messages c
         where c.usd is null and c.rates is null), updated as (
        update spawn_cost_messages c set rates = p.rates, usd = spawn_cost_usd(p.rates, c.input_tokens, c.output_tokens,
                                    c.cache_write_tokens, c.cache_read_tokens)
          from picks p
         where c.ctid = p.ctid and p.rates is not null
        returning 1)
    select count(*) into v_messages from updated;
    with stale as materialized (
        select distinct m.model, r.rates
          from (select distinct model, rates, (usd is null) as missing_usd from spawn_node_usage_buckets offset 0) m
         cross join lateral (select spawn_cost_price_lookup(p_prices, m.model) as rates) r
         where r.rates is not null and (m.missing_usd or m.rates is distinct from r.rates)),
    updated as (
        update spawn_node_usage_buckets c set rates = s.rates, usd = spawn_cost_usd(s.rates, c.input_tokens, c.output_tokens,
                                    c.cache_write_tokens, c.cache_read_tokens)
          from stale s
         where c.model = s.model and (c.usd is null or c.rates is distinct from s.rates)
        returning 1)
    select count(*) into v_node_buckets from updated;
    if v_messages + v_node_buckets > 0 then
        perform pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text from pg_class c
                                         where c.oid = 'spawn_cost_messages'::regclass));
    end if;
    return v_messages + v_node_buckets;
end $$;

-- Who may call the mission functions.
create or replace function spawn_mission_caller() returns text language sql stable as $$
    select case when x.p is null or x.p in ('spawn_reader', 'human') then null
                -- The node gateway's login (spawn-node v1) calls only its four spawn_node_gw_* functions, and is nobody here.
                when x.p = spawn_login_role('spawn_node_gateway') then null
                when x.p = 'spawn_supervisor' then 'spawn_supervisor'
                else 'owner' end
      from (select spawn_principal() as p) x
$$;

-- The commit map of a history rewrite (objective 173).
create table if not exists spawn_commit_map (
    old text collate "C" primary key check (old ~ '^[0-9a-f]{40}$'),
    new text collate "C" check (new ~ '^[0-9a-f]{40}$'));
revoke all on spawn_commit_map from public;
-- Byte order, not the database's locale (objective 190).
do $$
begin
    if exists (select 1 from pg_attribute a
                where a.attrelid = 'spawn_commit_map'::regclass and a.attname in ('old', 'new')
                  and a.attcollation <> (select oid from pg_collation where collname = 'C'
                                                                        and collnamespace = 'pg_catalog'::regnamespace)) then
        alter table spawn_commit_map alter column old type text collate "C",
                                     alter column new type text collate "C";
    end if;
end
$$;

create or replace function spawn_commit_map_unchanged() returns trigger language plpgsql as $$
begin
    raise exception 'the commit map is never changed (objective 173): % refused', lower(tg_op) using errcode = '42501';
end $$;
drop trigger if exists spawn_commit_map_unchanged on spawn_commit_map;
create trigger spawn_commit_map_unchanged before update or delete or truncate on spawn_commit_map
    for each statement execute function spawn_commit_map_unchanged();
revoke execute on function spawn_commit_map_unchanged() from public;

-- A recorded commit id as the commit it is now.
do $$
begin
    execute format($f$
create or replace function spawn_commit_now(p_commit text) returns text language plpgsql stable as $b$
declare
    v_known boolean;
    v_new text;
begin
    select true, m.new into v_known, v_new from %1$I.spawn_commit_map m where m.old = lower(p_commit);
    return case when v_known then v_new else p_commit end;
end
$b$
$f$, current_schema());
    execute format($f$
create or replace function spawn_commit_now_rows(p_commit text) returns table (now text) language sql stable as $b$
    select case when count(*) = 0 then p_commit else max(m.new) end
      from %1$I.spawn_commit_map m
     where m.old = lower(p_commit)
$b$
$f$, current_schema());
end
$$;

-- Load filter-repo's commit map (owner only).
create or replace function spawn_commit_map_load(p_pairs jsonb) returns integer language plpgsql security definer as $$
declare
    v_loaded integer;
    v_given integer;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner loads the commit map' using errcode = '42501';
    end if;
    if jsonb_typeof(p_pairs) is distinct from 'array' or jsonb_array_length(p_pairs) = 0 then
        raise exception 'a commit map is a non-empty array of [old, new] pairs';
    end if;
    if exists (select 1 from jsonb_array_elements(p_pairs) p
                where jsonb_typeof(p) is distinct from 'array' or jsonb_array_length(p) <> 2
                   or jsonb_typeof(p -> 0) is distinct from 'string' or lower(p ->> 0) !~ '^[0-9a-f]{40}$'
                   or (jsonb_typeof(p -> 1) is distinct from 'null' and (jsonb_typeof(p -> 1) is distinct from 'string'
                            or lower(p ->> 1) !~ '^[0-9a-f]{40}$'))) then
        raise exception 'a commit map pair is [old, new]: old 40 hex characters, new 40 hex characters or null (a dropped commit)';
    end if;
    if (select count(distinct lower(p ->> 0)) from jsonb_array_elements(p_pairs) p) <> jsonb_array_length(p_pairs) then
        raise exception 'a commit map names each old commit once';
    end if;
    perform spawn_lock_migrate_shared();
    lock table spawn_commit_map in exclusive mode;
    v_given := jsonb_array_length(p_pairs);
    select count(*) into v_loaded from spawn_commit_map;
    if v_loaded = 0 then
        insert into spawn_commit_map (old, new)
        select lower(p ->> 0), lower(p ->> 1) from jsonb_array_elements(p_pairs) p;
        return v_given;
    end if;
    if v_loaded = v_given and not exists (select 1 from jsonb_array_elements(p_pairs) p
                        where not exists (select 1 from spawn_commit_map m
                                           where m.old = lower(p ->> 0) and m.new is not distinct from lower(p ->> 1))) then
        return v_loaded;
    end if;
    raise exception 'a different commit map is loaded (% pairs): a map is loaded once and never changed', v_loaded;
end $$;

-- Closure: whether a task may be in `p_state`, given its mission's state, whether the mission has a gate, and its resident's state.
create or replace function spawn_task_may_continue(p_state text, p_mission_state text, p_gated boolean, p_resident_state text)
returns boolean language sql immutable as $$
    select p_state in ('cancelled', 'landed') or (p_state = 'accepted' and not p_gated)
        or (p_mission_state in ('open', 'active') and p_resident_state is distinct from 'retired')
        or (p_gated and p_mission_state <> 'dropped' and p_state in ('accepted', 'landing'))
        or (p_gated and p_mission_state = 'done' and p_state in ('delivered', 'reported')
            and p_resident_state is distinct from 'retired')
$$;

-- The ONE canonical definition of whether a source still has a mission that can gate its red-main condition.
create or replace function spawn_source_has_gating_mission(p_source text) returns boolean language sql stable as $$
    select exists (
        select 1
          from mission_missions m
         where m.sources ->> 0 = p_source and m.gate is not null and (m.state in ('open', 'active') or exists (
               select 1
                 from mission_tasks k
                 left join mission_residents r on r.agent_id = k.agent_id
                where k.mission_id = m.id and k.state not in ('cancelled', 'landed')
                  and spawn_task_may_continue(k.state, m.state, true, r.state))));
$$;

-- Reap one source's red episode and probe ledger once the canonical gating predicate is false.
create or replace function spawn_reap_source_reds_if_ungated(p_source text) returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    if p_source is not null and not spawn_source_has_gating_mission(p_source) then
        delete from mission_source_reds where source = p_source;
        delete from mission_source_red_probes where source = p_source;
    end if;
end $$;

-- Resolve a task's source and reap its ledger when that source no longer has a gating mission.
create or replace function spawn_reap_source_reds_for_task(p_task bigint) returns void language plpgsql as $$
declare
    v_source text;
begin
    select m.sources ->> 0 into v_source
      from mission_tasks k
      join mission_missions m on m.id = k.mission_id
     where k.id = p_task;
    perform spawn_reap_source_reds_if_ungated(v_source);
end $$;

-- Set-based reconcile for transitions that can affect many sources at once.
create or replace function spawn_reap_ungated_source_reds() returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    delete from mission_source_reds r
     where exists (select 1 from mission_missions m
                   where m.sources ->> 0 = r.source) and not spawn_source_has_gating_mission(r.source);
    delete from mission_source_red_probes p
     where exists (select 1 from mission_missions m
                   where m.sources ->> 0 = p.source)
       and not exists (select 1 from mission_source_reds r where r.source = p.source);
end $$;

-- These lifecycle helpers are internal to the control fold (the store never calls them directly).
revoke execute on function spawn_source_has_gating_mission(text) from public;
revoke execute on function spawn_reap_source_reds_if_ungated(text) from public;
revoke execute on function spawn_reap_source_reds_for_task(bigint) from public;
revoke execute on function spawn_reap_ungated_source_reds() from public;

-- Idempotent upgrade reconcile (moved here so it can call the canonical predicate above).
delete from mission_source_reds r
 where exists (select 1 from mission_missions m
               where m.sources ->> 0 = r.source) and not spawn_source_has_gating_mission(r.source);
delete from mission_source_red_probes p
 where exists (select 1 from mission_missions m
               where m.sources ->> 0 = p.source) and not exists (select 1 from mission_source_reds r where r.source = p.source);

-- Idempotent upgrade reconcile.
do $cleanup_stale_source_reds$
begin
    delete from mission_source_reds r
     where exists (
               select 1
                 from mission_missions m
                where m.sources ->> 0 = r.source and m.gate is not null and nullif(m.baseline, '') is not null and (
                    m.state in ('open', 'active') or exists (
                      select 1
                        from mission_tasks k
                        left join mission_residents res on res.agent_id = k.agent_id
                       where k.mission_id = m.id and k.state not in ('cancelled', 'landed')
                         and spawn_task_may_continue(k.state, m.state, true, res.state)))) and not exists (
               select 1
                 from mission_missions m
                where m.sources ->> 0 = r.source and m.gate is not null and nullif(m.baseline, '') is not null and (
                    m.state in ('open', 'active') or exists (
                      select 1
                        from mission_tasks k
                        left join mission_residents res on res.agent_id = k.agent_id
                       where k.mission_id = m.id and k.state not in ('cancelled', 'landed')
                         and spawn_task_may_continue(k.state, m.state, true, res.state)))
                  and coalesce(spawn_commit_now(m.baseline), m.baseline) = coalesce(spawn_commit_now(r.main), r.main));
    delete from mission_source_red_probes p
     where exists (select 1 from mission_missions m
                    where m.sources ->> 0 = p.source) and not exists (select 1 from mission_source_reds r
                        where r.source = p.source);
end
$cleanup_stale_source_reds$;

-- Whether task `p_task` may move to `p_to` under the closure rule: its current state and `p_to` both hold.
create or replace function spawn_task_may_move(p_task bigint, p_to text) returns boolean language sql stable as $$
    select coalesce((
        select spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state)
               and spawn_task_may_continue(p_to, m.state, m.gate is not null, r.state)
          from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          left join mission_residents r on r.agent_id = k.agent_id
         where k.id = p_task), false)
$$;

-- Whether delivered task `p_task` may be reassigned.
create or replace function spawn_task_may_reassign(p_task bigint) returns boolean language sql stable security definer as $$
    select exists (select 1 from mission_tasks k
                     join mission_missions m on m.id = k.mission_id
                    where k.id = p_task and m.state in ('open', 'active')) and spawn_task_may_move(p_task, 'cancelled')
$$;

-- The control stream (docs/fleet-architecture.md §10.1).
create table if not exists mission_task_stage_facts (
    task_id bigint not null, session_seq bigint not null, event_type text not null,
    recorded_at_ms bigint not null, verdict text, reason text, metric text, candidate text,
    binding jsonb not null default '{}'::jsonb, chain jsonb not null default '{}'::jsonb,
    primary key (task_id, session_seq));
alter table mission_task_stage_facts add column if not exists chain jsonb;
create index if not exists mission_task_stage_facts_gated on mission_task_stage_facts (task_id, session_seq desc) where event_type = 'task.gated';
-- Shared gate-evidence projection: present keys only (explicit JSON null survives), absent keys omitted.
create or replace function spawn_task_stage_binding(p_type text, p_record jsonb) returns jsonb language sql immutable as $$
select case p_type
  when 'task.gated' then coalesce((select jsonb_object_agg(k, p_record -> k) filter (where p_record ? k) from unnest(array['class','inputs','env','head_inputs']) k), '{}'::jsonb)
  when 'task.stolen' then jsonb_build_object('from', p_record ->> 'from_session', 'to', p_record ->> 'to_session', 'by', p_record ->> 'by')
  else '{}'::jsonb end $$;
revoke execute on function spawn_task_stage_binding(text, jsonb) from public;
-- Shared verdict projection: gated uses verdict; reviewed maps accepted bool; other types NULL.
create or replace function spawn_task_stage_verdict(p_type text, p_record jsonb) returns text language sql immutable as $$
select case p_type when 'task.gated' then p_record ->> 'verdict'
  when 'task.reviewed' then case when (p_record ->> 'accepted')::boolean then 'accepted' else 'rejected' end end $$;
revoke execute on function spawn_task_stage_verdict(text, jsonb) from public;
-- Compact coordination-chain projection for mission_task_chain!() (zero spawn_events detoasting).
create or replace function spawn_task_stage_chain(p_type text, p_record jsonb) returns jsonb language sql immutable as $$
select case p_type
  when 'task.reported' then case when p_record ? 'handoff_digest' or p_record ? 'handoff' then
    jsonb_strip_nulls(jsonb_build_object(
      'contract', p_record -> 'handoff' ->> 'contract', 'handoff_digest', p_record ->> 'handoff_digest',
      'commit', p_record -> 'handoff' ->> 'commit', 'touched', p_record -> 'handoff' -> 'touched'))
    else '{}'::jsonb end
  when 'task.gated' then case when p_record ? 'handoff_digest' then
    jsonb_strip_nulls(jsonb_build_object(
      'handoff_digest', p_record ->> 'handoff_digest', 'verifier', p_record ->> 'verifier',
      'verifier_digest', p_record ->> 'verifier_digest',
      'signed', nullif(p_record ->> 'attestation_signature', '') is not null))
    else '{}'::jsonb end
  when 'task.reviewed' then case when p_record ? 'handoff_digest' then
    jsonb_strip_nulls(jsonb_build_object(
      'handoff_digest', p_record ->> 'handoff_digest', 'by', p_record ->> 'by',
      'signed', nullif(p_record ->> 'attestation_signature', '') is not null))
    else '{}'::jsonb end
  else '{}'::jsonb end $$;
revoke execute on function spawn_task_stage_chain(text, jsonb) from public;
-- Idempotent backfill from session_control; pure decimal ids, spawn_record_id skips overflow.
insert into mission_task_stage_facts (task_id, session_seq, event_type, recorded_at_ms, verdict, reason, metric, candidate, binding, chain)
select spawn_record_id(r ->> 'id'), e.session_seq, r ->> 'type', e.recorded_at_ms, spawn_task_stage_verdict(r ->> 'type', r),
       r ->> 'reason', r ->> 'metric', r ->> 'candidate', spawn_task_stage_binding(r ->> 'type', r), spawn_task_stage_chain(r ->> 'type', r)
  from spawn_events e cross join lateral (select e.kind -> 'detail' -> 'record' as r) rec
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and r ->> 'type' like 'task.%' and r ->> 'id' ~ '^[0-9]+$' and spawn_record_id(r ->> 'id') is not null
 on conflict (task_id, session_seq) do nothing;
-- One-shot upgrade backfill for existing rows added before `chain` existed; no-op once NOT NULL.
update mission_task_stage_facts f
   set chain = case when f.event_type in ('task.reported', 'task.gated', 'task.reviewed') then
         coalesce((select spawn_task_stage_chain(f.event_type, e.kind -> 'detail' -> 'record')
                     from spawn_events e
                    where e.session_id = 'session_control' and e.session_seq = f.session_seq),
                  '{}'::jsonb)
       else '{}'::jsonb end
 where f.chain is null;
do $$
begin
    if exists (
        select 1 from pg_attribute
         where attrelid = 'mission_task_stage_facts'::regclass and attname = 'chain'
           and not attisdropped and not attnotnull) then
        alter table mission_task_stage_facts alter column chain set default '{}'::jsonb;
        alter table mission_task_stage_facts alter column chain set not null;
    end if;
end
$$;
create or replace function spawn_is_gate_infra_reason(p_reason text, p_note text)
returns boolean language sql immutable parallel safe set search_path = '' as $$
    select exists (
        select 1 from (values (pg_catalog.ltrim(coalesce(p_reason, ''), E' \t\r\n')),
                              (pg_catalog.ltrim(coalesce(p_note, ''), E' \t\r\n'))) t(s)
         where pg_catalog.starts_with(t.s, 'verify_chain refused')
            or pg_catalog.starts_with(t.s, 'verify_chain: ')
            or pg_catalog.starts_with(t.s, 'graft quarantine rejected')
            or pg_catalog.starts_with(t.s, 'base does not build'))
$$;

drop function if exists spawn_control_apply(jsonb, bigint);
create or replace function spawn_control_apply(p_record jsonb, p_at bigint, p_event bigint) returns void language plpgsql as $$
declare
    v_type text := p_record ->> 'type';
    v_id bigint := (p_record ->> 'id')::bigint;
    v_accepted boolean;
    v_verdict text;
    v_mission bigint;
    v_accept text;
    v_source text;
    v_old_gate text;
begin
    perform spawn_lock_migrate_shared();
    -- Fold before dispatch/early-return so stale-revision gates are captured as logged; session_seq is the appended event's (missing event => no row).
    insert into mission_task_stage_facts (task_id, session_seq, event_type, recorded_at_ms, verdict, reason, metric, candidate, binding, chain)
    select v_id, e.session_seq, v_type, p_at, spawn_task_stage_verdict(v_type, p_record),
           p_record ->> 'reason', p_record ->> 'metric', p_record ->> 'candidate', spawn_task_stage_binding(v_type, p_record), spawn_task_stage_chain(v_type, p_record)
      from spawn_events e
     where e.id = p_event and v_type like 'task.%' and p_record ->> 'id' ~ '^[0-9]+$' and v_id is not null
    on conflict (task_id, session_seq) do nothing;
    case v_type
    when 'mission.added' then
        insert into mission_missions (id, text, origin, sources, created_at_ms, updated_at_ms)
        values (v_id, p_record ->> 'text', p_record ->> 'origin', coalesce(p_record -> 'sources', '[]'::jsonb), p_at, p_at);
    when 'mission.closed' then
        update mission_missions set state = p_record ->> 'state', summary = p_record ->> 'summary', updated_at_ms = p_at
         where id = v_id;
        -- Its work that the closure rule does not let go on is dropped.
        update mission_tasks k set state = 'cancelled', updated_at_ms = p_at
          from mission_missions m
         where m.id = k.mission_id and k.mission_id = v_id and not spawn_task_may_continue(k.state, m.state, m.gate is not null,
                   (select r.state from mission_residents r where r.agent_id = k.agent_id));
        -- Its closed tasks give their leases up, and so does a task over budget: no task of a closed mission continues it.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.mission_id = v_id and not spawn_coord_task_open(k.id);
        -- Issue #523 exit path A: reap the source-wide red ledger exactly when closing this mission leaves the source with no gating.
        v_source := (select m.sources ->> 0 from mission_missions m where m.id = v_id);
        perform spawn_reap_source_reds_if_ungated(v_source);
    when 'task.assigned' then
        insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief,
                                   created_by, objective, scenario, model, reissue_of,
                                   continues, reassign_of, pinned, difficulty, preset_id,
                                   first_preset_id, quality_rejections, engine, model_label,
                                   placement, created_at_ms, updated_at_ms)
        values (v_id, (p_record ->> 'mission_id')::bigint, p_record ->> 'kind',
                p_record ->> 'agent_id', p_record ->> 'session_id', p_record ->> 'brief',
                p_record ->> 'created_by', (p_record ->> 'objective')::integer,
                p_record ->> 'scenario', coalesce(p_record ->> 'model', 'default'),
                (p_record ->> 'reissue_of')::bigint, (p_record ->> 'continues')::bigint, (p_record ->> 'reassign_of')::bigint,
                coalesce((p_record ->> 'pinned')::boolean, false),
                -- Agent grading: a record from before it, or assigned without the catalog, names none of these.
                coalesce(spawn_grade_rank(p_record ->> 'difficulty'), 2), p_record ->> 'preset_id',
                coalesce(p_record ->> 'first_preset_id', p_record ->> 'preset_id'),
                coalesce((p_record ->> 'quality_rejections')::integer, 0), p_record ->> 'engine', p_record ->> 'model_label',
                p_record ->> 'placement', p_at, p_at);
        update mission_missions set state = 'active', updated_at_ms = p_at
         where id = (p_record ->> 'mission_id')::bigint and state = 'open';
    when 'mission.configured' then
        -- Read the previous gate before the fold update so the non-null -> null transition (issue #541) can run the same orphan-ledger.
        select m.gate into v_old_gate from mission_missions m where m.id = v_id;
        update mission_missions set gate = p_record ->> 'gate', accept = p_record ->> 'accept', budget = p_record -> 'budget',
                                    objectives = p_record -> 'objectives',
                                    -- A record from before node labels carries none.
                                    node_labels = case when jsonb_typeof(p_record -> 'node_labels') = 'array'
                                                       then array(select jsonb_array_elements_text(p_record -> 'node_labels'))
                                                       else '{}' end, updated_at_ms = p_at
         where id = v_id;
        -- A gate removed closes the mission's accepted tasks (nothing will land them): their leases go.
        if p_record ->> 'gate' is null then
            delete from coord_leases l using mission_tasks k
             where l.task = k.id and k.mission_id = v_id and k.state = 'accepted';
            -- Issue #541: the GATED projection counts a mission only while `m.gate is not null`, so clearing the gate drops this mission.
            if v_old_gate is not null then
                v_source := (select m.sources ->> 0 from mission_missions m where m.id = v_id);
                perform spawn_reap_source_reds_if_ungated(v_source);
            end if;
        else
            insert into coord_leases (source, kind, path, mode, task, revision)
            select r.source, r.kind, r.path, r.mode, r.task, r.revision
              from spawn_coord_reopened_leases(v_id) r
            on conflict (task, kind, path) do nothing;
        end if;
    when 'mission.halted' then
        -- The halt the mission is in: this record, and the scenarios it names gone (a halt on the scenario floor).
        update mission_missions set halted = p_record ->> 'reason', halt_event = p_event, halt_at_ms = p_at,
                                    halt_gone = case when jsonb_typeof(p_record -> 'gone') = 'array'
                                                     then p_record -> 'gone' end, updated_at_ms = p_at
         where id = v_id;
    when 'mission.resumed' then
        -- The next gate records the source's main as the new baseline, and the scenario count as the new floor.
        update mission_missions set halted = null, baseline = null, gate_rejections = 0,
                                    gate_aborts = 0, gate_abort_due_ms = null, scenario_floor = 0, scenario_names = null,
                                    halt_event = null, halt_at_ms = null, halt_gone = null, gate_room_task = null,
                                    gate_room_since_ms = null, gate_room_last_ms = null, gate_room_waits = 0,
                                    gate_room_escalated = false, gate_host_faults = 0,
                                    gate_host_task = null, gate_host_due_ms = null,
                                    gate_base_disagrees = 0, gate_rejection_objective = null,
                                    auto_resume_count = case when p_record ->> 'by' = 'auto-recovery'
                                                             then auto_resume_count + 1 else 0 end,
                                    last_auto_resume_ms = case when p_record ->> 'by' = 'auto-recovery' then p_at else null end,
                                    updated_at_ms = p_at
         where id = v_id;
    when 'mission.paused' then
        -- The owner holds the mission (`spawn_mission_pause`): the pause it is in is this record. Its halt, if any, stays as it is.
        update mission_missions set pause_event = p_event, pause_at_ms = p_at, pause_reason = p_record ->> 'reason',
                                    unpause_event = null, unpause_at_ms = null, updated_at_ms = p_at
         where id = v_id;
    when 'mission.unpaused' then
        -- The owner's resume of a paused mission: it clears the pause alone (a halt stays, for a second resume).
        update mission_missions set pause_event = null, pause_at_ms = null, pause_reason = null,
                                    unpause_event = p_event, unpause_at_ms = p_at, updated_at_ms = p_at
         where id = v_id;
    when 'source.moved' then
        -- The owner moved a source's main on purpose.
        update mission_missions set baseline = p_record ->> 'to', updated_at_ms = p_at,
                                    scenario_floor = case when p_record ? 'request' then 0
                                                          else scenario_floor end,
                                    scenario_names = case when p_record ? 'request' then null
                                                          else scenario_names end
         where sources ->> 0 = p_record ->> 'source'
           -- Both read through the commit map (objective 173): a baseline recorded before a history rewrite is the commit it is now.
           and spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'from') and halted is null
           and (p_record -> 'missions' is null
                or id in (select m::bigint
                            from jsonb_array_elements_text(p_record -> 'missions') m));
        -- The `clear` list: missions whose only halt was the integrator's reading of this very move.
        update mission_missions set halted = null, halt_event = null, halt_at_ms = null, halt_gone = null, updated_at_ms = p_at
         where jsonb_typeof(p_record -> 'clear') = 'array' and id in (select m::bigint
                        from jsonb_array_elements_text(p_record -> 'clear') m);
        -- An owner's landing also names the missions on the source with no baseline yet (new, or resumed), not halted.
        update mission_missions set baseline = p_record ->> 'to', updated_at_ms = p_at,
                                    scenario_floor = 0, scenario_names = null
         where sources ->> 0 = p_record ->> 'source' and baseline is null and halted is null
           and jsonb_typeof(p_record -> 'without_baseline') = 'array' and id in (select m::bigint
                        from jsonb_array_elements_text(p_record -> 'without_baseline') m);
        -- When a source's main moves to a new commit (`to`), any red-main ledger entry recorded against an older main commit is stale.
        if nullif(p_record ->> 'to', '') is not null then
            delete from mission_source_reds
             where source = p_record ->> 'source' and coalesce(spawn_commit_now(main), main)
                   is distinct from coalesce(spawn_commit_now(p_record ->> 'to'), p_record ->> 'to');
            delete from mission_source_red_probes p
             where p.source = p_record ->> 'source' and not exists (select 1 from mission_source_reds r
                                where r.source = p.source);
        end if;
    when 'source.held' then
        -- The owner holds landings on a source (spawn_source_hold): the source's active hold is this one.
        insert into mission_source_holds (source, hold, main, by, reason, held_at_ms, expires_ms)
        values (p_record ->> 'source', p_event, p_record ->> 'main', p_record ->> 'by',
                p_record ->> 'reason', p_at, (p_record ->> 'expires_ms')::bigint)
        on conflict (source) do update set hold = excluded.hold, main = excluded.main, by = excluded.by,
               reason = excluded.reason, held_at_ms = excluded.held_at_ms, expires_ms = excluded.expires_ms;
    when 'source.released', 'source.hold_expired' then
        -- The record that ends a hold: only the one naming the active hold.
        delete from mission_source_holds
         where source = p_record ->> 'source' and hold = (p_record ->> 'hold')::bigint;
    when 'source.main_red' then
        -- Main of a source is red on a check (the integrator, after a gate found it failing twice on the base with the same tests).
        if not (exists (select 1 from mission_missions m
                     where m.sources ->> 0 = p_record ->> 'source')
            and not spawn_source_has_gating_mission(p_record ->> 'source')) then
        insert into mission_source_reds (source, scenario, event, main, failures, since_ms, red_ms, tasks)
        values (p_record ->> 'source', p_record ->> 'scenario', p_event, p_record ->> 'main',
                p_record -> 'failures', p_at, p_at, jsonb_build_array((p_record ->> 'task')::bigint))
        on conflict (source, scenario) do update set main = excluded.main,
               failures = excluded.failures, red_ms = excluded.red_ms, tasks = mission_source_reds.tasks || excluded.tasks;
        end if;
    when 'source.main_probe' then
        -- A task candidate is judged while the source's main is red on a check, under red-unsolved diff semantics (issue #373).
        if not (exists (select 1 from mission_missions m
                     where m.sources ->> 0 = p_record ->> 'source')
            and not spawn_source_has_gating_mission(p_record ->> 'source')) then
        insert into mission_source_red_probes (source, probed_ms, probed_candidates) values (p_record ->> 'source', p_at,
                case when coalesce(p_record ->> 'candidate', '') = '' then '[]'::jsonb
                     else jsonb_build_array(p_record ->> 'candidate')
                end)
        on conflict (source) do update set probed_ms = excluded.probed_ms, probed_candidates = case
                   when coalesce(p_record ->> 'candidate', '') = '' then mission_source_red_probes.probed_candidates
                   -- Parenthesize the ->> operand.
                   when mission_source_red_probes.probed_candidates ? (p_record ->> 'candidate')
                       then mission_source_red_probes.probed_candidates
                   else mission_source_red_probes.probed_candidates || jsonb_build_array(p_record ->> 'candidate')
               end;
        end if;
    when 'source.main_green' then
        -- The red check passed on main's base (a probe's, or a later main's).
        delete from mission_source_reds
         where source = p_record ->> 'source' and scenario = p_record ->> 'scenario';
        delete from mission_source_red_probes p
         where p.source = p_record ->> 'source' and not exists (select 1 from mission_source_reds r
                            where r.source = p.source);
    when 'task.rerouted' then
        -- Agent grading's rework step-up and quota fallback (docs/agent-grading.md, `spawn_task_reroute`, `spawn_task_degrade`).
        update mission_tasks set preset_id = p_record ->> 'preset_id', model = p_record ->> 'model',
               engine = case when p_record ? 'engine' then p_record ->> 'engine' else engine end,
               model_label = case when p_record ? 'model_label' then p_record ->> 'model_label' else model_label end
         where id = v_id;
    when 'task.held' then
        -- A landing that pushed nothing: its source is held. It stays `landing`, waiting behind that hold.
        update mission_tasks set held_by = (p_record ->> 'hold')::bigint where id = v_id;
    when 'task.delivered' then
        update mission_tasks set state = 'delivered', command_id = (p_record ->> 'command_id')::bigint,
                                 delivered_at_ms = p_at, updated_at_ms = p_at
         where id = v_id;
    when 'task.gated' then
        v_verdict := p_record ->> 'verdict';
        -- A verdict names the revision of the report it judged; one on another revision (or a task gone) moves nothing.
        select k.mission_id, m.accept into v_mission, v_accept
          from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = v_id and (p_record ->> 'revision' is null or k.revisions = (p_record ->> 'revision')::integer);
        if v_mission is null then
            return;
        end if;
        update mission_tasks set state = case v_verdict
                         when 'accepted' then 'landing'
                         when 'rejected' then 'revise'
                         when 'conflict' then 'revise'
                         -- `incompatible`: the head passes the gate alone and fails only merged with main (the integrator judged both).
                         when 'incompatible' then 'revise'
                         when 'stale' then case when v_accept = 'gate' then 'reported' else 'accepted' end
                         else state end, base = coalesce(p_record ->> 'base', base),
               candidate = case when v_verdict = 'accepted' then p_record ->> 'candidate'
                                when v_verdict in ('aborted', 'no_room', 'host_fault') then candidate end,
               gate_log = coalesce(p_record ->> 'log', gate_log),
               metric = case when v_verdict = 'accepted' then p_record ->> 'metric' else metric end,
               review_note = case when v_verdict in ('rejected', 'conflict', 'incompatible') then p_record ->> 'note'
                                  else review_note end,
               revisions = revisions + case when v_verdict in ('rejected', 'conflict', 'incompatible') then 1 else 0 end,
               -- Agent grading: only a quality rejection, never a conflict, incompatible head, or landing/verifier/base-build infra refusal.
               quality_rejections = quality_rejections + case when v_verdict = 'rejected'
                   and coalesce(p_record ->> 'refusal_kind', '') <> 'landing_infra'
                   and not spawn_is_gate_infra_reason(p_record ->> 'reason', p_record ->> 'note')
                   then 1 else 0 end,
               -- The load-sensitive bound.
               gate_load_sensitive_pushed = case
                   when v_verdict in ('no_room', 'stale') then gate_load_sensitive_pushed
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                       then p_record ->> 'pushed' end, gate_load_sensitive_scenarios = case
                   when v_verdict in ('no_room', 'stale') then gate_load_sensitive_scenarios
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                        and jsonb_typeof(p_record -> 'sensitive') = 'array' then p_record -> 'sensitive' end,
               gate_parked_pushed = case
                   when v_verdict in ('no_room', 'stale') then gate_parked_pushed
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'load_sensitive_parked'
                       then p_record ->> 'pushed' end,
               -- A source-wide `main_red` observation (`host_fault` with evidence `main_red`, backoff 0) holds every gate on the source.
               updated_at_ms = case
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red' then updated_at_ms
                   else p_at end
         where id = v_id;
        -- A verdict that leaves the task closed (a stale one accepting it by review once its mission's gate is gone) takes its leases.
        if not spawn_coord_task_open(v_id) then
            delete from coord_leases where task = v_id;
        end if;
        -- A transient non-verdict (aborted, no_room, or host_fault other than main_red) never judged the candidate:
        -- release its probed commit from mission_source_red_probes so a main-green repair is not deadlocked.
        if v_verdict in ('aborted', 'no_room')
           or (v_verdict = 'host_fault' and coalesce(p_record ->> 'evidence', '') <> 'main_red') then
            update mission_source_red_probes p
               set probed_candidates = coalesce((
                   select jsonb_agg(elem)
                     from jsonb_array_elements_text(p.probed_candidates) elem
                    where elem <> coalesce(nullif(p_record ->> 'pushed', ''), p_record ->> 'candidate', '')
                      and elem <> coalesce((
                          select e.kind -> 'detail' -> 'record' ->> 'candidate'
                            from spawn_events e
                           where e.session_id = 'session_control'
                             and e.event_name = 'control.recorded'
                             and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.main_probe'
                             and (e.kind -> 'detail' -> 'record' ->> 'task')::bigint = v_id
                           order by e.id desc limit 1
                      ), '')
               ), '[]'::jsonb)
              from mission_missions m
             where m.id = v_mission and p.source = m.sources ->> 0;
        end if;
        update mission_missions set baseline = coalesce(baseline, p_record ->> 'base'),
               -- A recurring objective's own scenario that measured the candidate and found no improvement.
               gate_rejections = case when v_verdict = 'rejected' and p_record -> 'metric_only' = 'true'::jsonb
                                          then gate_rejections
                                      when v_verdict = 'rejected' then gate_rejections + 1
                                      when v_verdict = 'accepted' then 0 else gate_rejections end,
               -- The run's objective: the first rejection's task's, kept while every later one is a task of the same objective, null.
               gate_rejection_objective = case
                   when v_verdict = 'rejected' and p_record -> 'metric_only' = 'true'::jsonb then gate_rejection_objective
                   when v_verdict = 'rejected' and gate_rejections = 0
                       then (select k.objective from mission_tasks k where k.id = v_id)
                   when v_verdict = 'rejected' then case when gate_rejection_objective
                                      = (select k.objective from mission_tasks k where k.id = v_id)
                                 then gate_rejection_objective end
                   when v_verdict = 'accepted' then null
                   else gate_rejection_objective end,
               -- `no_room`: no room to judge.
               gate_aborts = case v_verdict when 'aborted' then gate_aborts + 1
                                            when 'stale' then gate_aborts
                                            when 'no_room' then gate_aborts
                                            when 'host_fault' then gate_aborts
                                            else 0 end,
               -- The abort backoff due time.
               gate_abort_due_ms = case
                   when v_verdict = 'aborted' and jsonb_typeof(p_record -> 'due_ms') = 'number'
                       then (p_record ->> 'due_ms')::bigint
                   when v_verdict in ('stale', 'no_room', 'host_fault') then gate_abort_due_ms
                   else null end,
               -- The mission's host faults in a row: a landing or a real verdict ends the run; `no_room` and `stale` leave it.
               gate_host_faults = case when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red'
                                           then gate_host_faults
                                       when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'load_sensitive_parked'
                                           then 0
                                       when v_verdict = 'host_fault' then gate_host_faults + 1
                                       when v_verdict in ('no_room', 'stale') then gate_host_faults
                                       else 0 end, gate_host_task = case when v_verdict = 'host_fault'
                                          and p_record ->> 'evidence' = 'main_red' then gate_host_task
                                     when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'load_sensitive_parked'
                                         then null
                                     when v_verdict = 'host_fault' then v_id
                                     when v_verdict in ('no_room', 'stale') then gate_host_task end,
               gate_host_due_ms = case when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red'
                                           then gate_host_due_ms
                                       when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'load_sensitive_parked'
                                           then null
                                       when v_verdict = 'host_fault' then (p_record ->> 'due_ms')::bigint
                                       when v_verdict in ('no_room', 'stale') then gate_host_due_ms end,
               -- The mission's base disagreements in a row (objective 033).
               gate_base_disagrees = case
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'base_disagrees' then gate_base_disagrees + 1
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red' then gate_base_disagrees
                   when v_verdict in ('no_room', 'stale') then gate_base_disagrees
                   else 0 end,
               -- The run is this task's: a `no_room` on another task starts a new one (no inherited backoff or age).
               gate_room_task = case v_verdict when 'no_room' then v_id
                                               when 'stale' then gate_room_task end,
               gate_room_since_ms = case when v_verdict = 'no_room' and gate_room_task = v_id
                                              then coalesce(gate_room_since_ms, p_at)
                                         when v_verdict = 'no_room' then p_at
                                         when v_verdict = 'stale' then gate_room_since_ms end,
               gate_room_last_ms = case v_verdict when 'no_room' then p_at
                                                  when 'stale' then gate_room_last_ms end,
               gate_room_waits = case when v_verdict = 'no_room' and gate_room_task = v_id then gate_room_waits + 1
                                      when v_verdict = 'no_room' then 1
                                      when v_verdict = 'stale' then gate_room_waits else 0 end,
               gate_room_escalated = case when v_verdict = 'no_room' and gate_room_task = v_id then gate_room_escalated
                                                    or coalesce((p_record ->> 'escalate')::boolean, false)
                                          when v_verdict = 'no_room' then coalesce((p_record ->> 'escalate')::boolean, false)
                                          when v_verdict = 'stale' then gate_room_escalated
                                          else false end,
               -- The floor rises only from a gating on the mission's baseline (P28, rev-e F1).
               scenario_floor = case
                   when baseline is null or spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'base')
                       then greatest(scenario_floor, coalesce((p_record ->> 'scenarios')::integer, 0))
                   else scenario_floor end,
               -- The names of the gating that set the floor: the latest at it (one at the floor with other names replaces them).
               scenario_names = case
                   when (baseline is null or spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'base'))
                        and p_record ? 'scenarios' and (p_record ->> 'scenarios')::integer >= scenario_floor
                        and (p_record ->> 'scenarios')::integer > 0
                       then case when jsonb_typeof(p_record -> 'scenario_names') = 'array' then p_record -> 'scenario_names' end
                   else scenario_names end, updated_at_ms = p_at
         where id = v_mission;
        -- A gate verdict can move the last continuing task of a done mission out of the gating set (e.g.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.landed' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- A task that ends leaves the load-sensitive bound (rev-e F2): no board line, no release, for a task no gate judges again.
        update mission_tasks set state = 'landed', gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null, updated_at_ms = p_at
         where id = v_id;
        -- A landing ends its mission's run of host faults, and its run of bases that disagreed with themselves.
        update mission_missions set gate_host_faults = 0, gate_host_task = null,
                                    gate_host_due_ms = null, gate_base_disagrees = 0
         where id = (select mission_id from mission_tasks where id = v_id);
        -- Every mission on the same source sees the same main.
        update mission_missions m set baseline = p_record ->> 'to', updated_at_ms = p_at
          from mission_missions own join mission_tasks k on k.mission_id = own.id
         where k.id = v_id and (m.id = own.id or (p_record -> 'missions' is null
                    and m.baseline is not null and m.sources ->> 0 = own.sources ->> 0) or m.id in (select x::bigint
                              from jsonb_array_elements_text(p_record -> 'missions') x));
        -- The landed task is no longer continuing; reap if its source has no gating mission left.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.aborted' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- Over budget: the work is dropped, and it counts toward the abort halt.
        update mission_tasks set state = 'cancelled', held_by = null, review_note = p_record ->> 'reason',
                                 gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null, updated_at_ms = p_at
         where id = v_id;
        update mission_missions set gate_aborts = gate_aborts + 1, updated_at_ms = p_at
         where id = (select mission_id from mission_tasks where id = v_id);
    when 'task.over_budget' then
        -- Over budget: the task is bigger than its budget, not a failed gate.
        update mission_tasks set state = 'cancelled', review_note = p_record ->> 'reason', gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null,
                                 over_budget = true, updated_at_ms = p_at
         where id = v_id;
        -- Its leases wait for its continuation; a task of no objective has none (spawn_coord_handover_predecessor), so its leases go.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.id = v_id and k.objective is null;
    when 'task.reported' then
        update mission_tasks set state = 'reported', report = p_record ->> 'report',
                                 report_contract = p_record -> 'handoff' ->> 'contract', updated_at_ms = p_at
         where id = v_id;
    when 'task.reviewed' then
        v_accepted := (p_record ->> 'accepted')::boolean;
        -- A review names the revision of the report it judged.
        update mission_tasks set state = case when v_accepted then 'accepted' else 'revise' end,
               review_note = case when v_accepted then review_note else p_record ->> 'note' end,
               revisions = revisions + case when v_accepted then 0 else 1 end, quality_rejections = quality_rejections
                                    + case when v_accepted
                                             or (p_record ->> 'quality')::boolean is false
                                             or ((p_record ->> 'quality') is null
                                                 and p_record ->> 'by' = 'remote-report-refused')
                                           then 0 else 1 end,
               updated_at_ms = p_at
         where id = v_id and (p_record ->> 'revision' is null or revisions = (p_record ->> 'revision')::integer);
        -- Accepted with no gate to land it, the task is closed: its leases go.
        delete from coord_leases where task = v_id and not spawn_coord_task_open(v_id);
        -- A human accept/reject verdict can move the task to accepted/revise and thus out of the done-mission continuing set.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.released' then
        -- A person releases a task the load-sensitive bound parked (`spawn task release`).
        update mission_tasks set gate_load_sensitive_pushed = null, gate_load_sensitive_scenarios = null,
                                 gate_parked_pushed = null, updated_at_ms = p_at
         where id = v_id;
    when 'task.cancelled' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- `by` names who cancelled (spawn_task_cancel_by), read by the scorecard, not by the fold.
        update mission_tasks set state = 'cancelled', held_by = null, gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null, updated_at_ms = p_at
         where id = v_id;
        -- A cancel of a task of the objective every rejection of the mission's run was ends that run, whoever cancels it.
        update mission_missions m set gate_rejections = 0, gate_rejection_objective = null, updated_at_ms = p_at
          from mission_tasks k
         where k.id = v_id and m.id = k.mission_id and m.gate_rejection_objective = k.objective;
    when 'task.stolen' then
        -- A queued task moved, unstarted, to an idle resident of its pool (objective 239, spawn_task_steal): its worker is the taker now.
        update mission_tasks set session_id = p_record ->> 'to_session',
                                 agent_id = p_record ->> 'to_agent', stolen_at_ms = p_at, updated_at_ms = p_at
         where id = v_id;
    when 'resident.proposed' then
        insert into mission_residents (name, agent_id, session_id, charter, proposed_by, pool, created_at_ms, updated_at_ms)
        values (p_record ->> 'name', 'agent_resident_' || (p_record ->> 'name'),
                'session_resident_' || (p_record ->> 'name'), p_record ->> 'charter',
                p_record ->> 'proposed_by', p_record ->> 'pool', p_at, p_at)
        on conflict (name) do update set charter = excluded.charter, pool = excluded.pool, updated_at_ms = p_at;
    when 'resident.approved' then
        update mission_residents set state = 'approved', approved_by = 'human', updated_at_ms = p_at
         where name = p_record ->> 'name';
    when 'resident.retired' then
        update mission_residents set state = 'retired', updated_at_ms = p_at
         where name = p_record ->> 'name';
        -- Its work that the closure rule does not let go on is dropped.
        update mission_tasks k set state = 'cancelled', updated_at_ms = p_at
          from mission_missions m, mission_residents r
         where m.id = k.mission_id and r.agent_id = k.agent_id and r.name = p_record ->> 'name'
           and not spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state);
        -- Its closed tasks give their leases up.
        delete from coord_leases l using mission_tasks k, mission_residents r
         where l.task = k.id and r.agent_id = k.agent_id and r.name = p_record ->> 'name' and not spawn_coord_task_open(k.id);
        -- Retiring a resident can end the continuing-task predicate for sources across its tasks; run the set-based reconcile.
        perform spawn_reap_ungated_source_reds();
    when 'alert.fired' then
        -- An alert's one occurrence (spawn loop, crate alerts/record.rs).
        if exists (select 1 from spawn_alerts where key = p_record ->> 'key') then
            raise exception 'alert % was already fired', p_record ->> 'key';
        end if;
        insert into spawn_alerts (key, kind, subject, state, notice, text, evidence, fired_event_id, fired_at_ms)
        values (p_record ->> 'key', p_record ->> 'kind', p_record ->> 'subject',
                case when coalesce((p_record ->> 'notice')::boolean, false) then 'notice' else 'open' end,
                coalesce((p_record ->> 'notice')::boolean, false),
                p_record ->> 'text', coalesce(p_record -> 'evidence', '{}'::jsonb), p_event, p_at);
    when 'alert.judged' then
        -- The owner's verdict on an alert (`spawn alert judge`, objective 092).
        if p_record ->> 'verdict' is null or p_record ->> 'verdict' not in ('right', 'false', 'stale', 'duplicate') then
            raise exception 'an alert verdict is right, false, stale or duplicate: %', p_record;
        end if;
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and not notice and verdict is null) then
            raise exception 'alert % cannot be judged: no such alert, a notice, or judged already', p_record ->> 'key';
        end if;
        if p_record ->> 'verdict' = 'right' then
            update spawn_alerts set verdict = 'right', judged_at_ms = p_at
             where key = p_record ->> 'key';
        else
            update spawn_alerts set verdict = p_record ->> 'verdict', judged_at_ms = p_at, state = 'cleared',
                   cleared_event_id = coalesce(cleared_event_id, p_event), cleared_at_ms = coalesce(cleared_at_ms, p_at),
                   cleared_evidence = coalesce(cleared_evidence, jsonb_build_object('judged', p_record ->> 'verdict'))
             where key = p_record ->> 'key';
        end if;
    when 'alert.updated' then
        -- An open alert's text and evidence as its condition is now (objective 219.
        update spawn_alerts set text = p_record ->> 'text', evidence = coalesce(p_record -> 'evidence', '{}'::jsonb)
         where key = p_record ->> 'key' and state = 'open' and not notice
           and kind = p_record ->> 'kind' and subject = p_record ->> 'subject';
    when 'alert.cleared' then
        -- What cleared an alert, once: the row must be open (a notice never clears, and a cleared alert is cleared at most once).
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and state = 'open') then
            raise exception 'alert % is not open: nothing to clear', p_record ->> 'key';
        end if;
        update spawn_alerts set state = 'cleared', cleared_event_id = p_event, cleared_at_ms = p_at,
               cleared_evidence = coalesce(p_record -> 'evidence', '{}'::jsonb)
         where key = p_record ->> 'key';
    when 'task.restarted' then
        -- A delivered task's worker is given a fresh execution of its own native session (spawn_task_restart).
        if coalesce((p_record ->> 'redispatch')::boolean, false) then
            -- This record's legacy shape names the task `task` (not `id`), unlike the other task.* records; the fold's v_id is null here.
            update mission_tasks set state = case when coalesce((p_record ->> 'revisions')::integer, 0) > 0
                                then 'revise' else 'assigned' end, updated_at_ms = p_at
             where id = (p_record ->> 'task')::bigint;
        end if;
    when 'objective.solved' then
        -- The objective's scenario passes at a base commit main already holds, so no task of it can change anything.
        if v_id is not null and p_record ->> 'objective' ~ '^[0-9]{1,6}$' then
            delete from coord_leases l using mission_tasks k
             where l.task = k.id and k.mission_id = v_id and k.objective = (p_record ->> 'objective')::integer
               and not spawn_coord_task_open(k.id);
        end if;
    when 'objective.retired' then
        -- An objective retired by hand (spawn_objective_retire, objective 210): closed whatever its kind. The first record wins.
        insert into mission_retired_objectives (mission_id, objective, by, reason, caller, event, at_ms)
        values (v_id, (p_record ->> 'objective')::integer, p_record ->> 'by',
                p_record ->> 'reason', p_record ->> 'caller', p_event, p_at)
        on conflict (mission_id, objective) do nothing;
        -- No task of it is continued: the leases its closed tasks kept (over budget) go.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.mission_id = v_id and k.objective = (p_record ->> 'objective')::integer
           and not spawn_coord_task_open(k.id);
    when 'task.contracted' then
        -- A task's contract (spawn_task_contract): every revision is kept, and the task holds the latest one's leases while it is open.
        insert into coord_contracts (task, revision, mission, source, digest, contract, valid_digests, event, at_ms)
        values (v_id, (p_record ->> 'revision')::integer, (p_record -> 'contract' ->> 'mission')::bigint,
                p_record -> 'contract' ->> 'source', p_record ->> 'digest', p_record -> 'contract',
                spawn_coord_valid_digests(v_id, (p_record ->> 'revision')::integer,
                                          p_record ->> 'digest', p_record -> 'contract'), p_event, p_at)
        on conflict (task, revision) do nothing;
        delete from coord_leases
         where task = v_id or task = spawn_coord_handover_predecessor(v_id);
        insert into coord_leases (source, kind, path, mode, task, revision)
        -- `exclusive` sorts first: a path leased both ways is held exclusive.
        select p_record -> 'contract' ->> 'source', p.kind, p.root #>> '{}',
               min(l.lease ->> 'mode'), v_id, (p_record ->> 'revision')::integer
          from jsonb_array_elements(p_record -> 'contract' -> 'leases') as l(lease)
         cross join lateral jsonb_each(l.lease -> 'path') as p(kind, root)
         where spawn_coord_task_open(v_id) group by p.kind, p.root #>> '{}';
    when 'decision.recorded' then
        -- A decision of the supervisor or the owner (spawn_decision_record), in force until one supersedes it.
        insert into coord_decisions (digest, about, about_id, supersedes, text, decision, event, at_ms)
        values (p_record ->> 'digest', p_record -> 'decision' -> 'about' ->> 'type',
                (p_record -> 'decision' -> 'about' ->> 'id')::bigint, p_record -> 'decision' -> 'supersedes' ->> 'digest',
                p_record -> 'decision' ->> 'text', p_record -> 'decision', p_event, p_at)
        on conflict (digest) do nothing;
        update coord_decisions set superseded_by = p_record ->> 'digest'
         where digest = p_record -> 'decision' -> 'supersedes' ->> 'digest' and superseded_by is null;
    when 'legacy.imported' then
        -- A row from before the control stream, as it was.
        case p_record ->> 'table'
        when 'mission_missions' then
            -- Columns added after the import take their defaults.
            insert into mission_missions
            select * from jsonb_populate_record(null::mission_missions,
                jsonb_build_object('accept', 'review', 'scenario_floor', 0,
                                   'gate_rejections', 0, 'gate_aborts', 0, 'gate_room_waits', 0,
                                   'gate_room_escalated', false, 'gate_host_faults', 0) || (p_record -> 'row'));
        when 'mission_residents' then
            insert into mission_residents
            select * from jsonb_populate_record(null::mission_residents, p_record -> 'row');
        when 'mission_tasks' then
            insert into mission_tasks
            select * from jsonb_populate_record(null::mission_tasks,
                jsonb_build_object('model', 'default', 'pinned', false, 'difficulty', 2,
                                   'quality_rejections', 0, 'over_budget', false) || (p_record -> 'row'));
        else
            raise exception 'legacy record of unknown table %', p_record ->> 'table';
        end case;
    when 'follow_up.set' then
        -- A follow-up reminder the owner or the supervisor set.
        insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status)
        values (v_id, p_record ->> 'session_id', p_record ->> 'key', (p_record ->> 'due_ms')::bigint, p_record ->> 'note',
                p_record ->> 'set_by', p_at, 'open');
    when 'follow_up.cancelled' then
        -- Monotone close: only an open row moves to cancelled.
        update spawn_follow_ups set status = 'cancelled', closed_at_ms = p_at
         where id = v_id and status = 'open';
    when 'follow_up.told' then
        -- Monotone close with the command that delivered the reminder.
        update spawn_follow_ups set status = 'told', closed_at_ms = p_at, told_command_id = (p_record ->> 'command_id')::bigint
         where id = v_id and status = 'open';
    -- Audit-only control records read directly from the log, folded into no projection table.
    -- `task.pr_opened` records the upstream GitHub PR opened by the integrator; the PR is
    -- re-discovered from `gh pr list`/the log, and no task column projects it today.
    when 'host.disk', 'host.envelope', 'admission.waiting', 'admission.admitted',
         'host.storage', 'host.core_lines', 'host.storage_bytes', 'host.judge', 'host.gc',
         'host.messages_marked', 'host.loop_started', 'self_heal.triggered', 'deploy.finished', 'objective.verified',
         'backup.dumped', 'backup.bundled', 'backup.verified', 'backup.stored', 'backup.drilled.transcripts',
         'backup.drilled.missions', 'backup.drilled.controllers', 'backup.drilled.sync', 'execution.interrupted',
         'execution.cleared', 'task.report_unfinished', 'task.fork_failed', 'task.shadow_gated', 'task.drifted',
         'task.pr_opened',
         'source.push_requested', 'source.push_refused', 'source.push_no_verdict',
         'integrator.draining', 'integrator.drained', 'integrator.drain_expired', 'integrator.started' then
        null;
    else
        raise exception 'unknown control record %', v_type;
    end case;
    if v_type in ('task.aborted', 'task.over_budget', 'task.cancelled') then
        -- A task that leaves the gate ends its run of `no_room`, and may leave its source ungated.
        update mission_missions set gate_room_task = null, gate_room_since_ms = null, gate_room_last_ms = null,
                                    gate_room_waits = 0, gate_room_escalated = false, updated_at_ms = p_at
         where gate_room_task = v_id;
        perform spawn_reap_source_reds_for_task(v_id);
    end if;
end $$;

-- Maps a mission id to a strictly positive int4 key in NS_MISSION (1399957402), reserving key 0 exclusively for global / cross-mission.
create or replace function spawn_mission_lock_key(p_mission bigint) returns integer language sql immutable parallel safe as $$
    select case
             when p_mission is null or p_mission <= 0 then 0
             when p_mission <= 2147483647 then p_mission::integer
             else ((hashtext(p_mission::text) & 2147483647) | 1)
           end
$$;
revoke execute on function spawn_mission_lock_key(bigint) from public;

-- A resident's native session, branch and sealed history all outlive its current assignment.
create or replace function spawn_check_resident_mission(p_agent text, p_mission bigint)
returns void language plpgsql strict as $$
begin
    if not starts_with(p_agent, 'agent_resident_') then return; end if;
    if exists (select 1 from mission_tasks
                where agent_id = p_agent and mission_id <> p_mission) or exists (select 1 from mission_missions
                   where 'agent_resident_' || (objectives ->> 'resident') = p_agent and id <> p_mission) then
        raise exception 'resident % belongs to another mission; use a dedicated resident', p_agent;
    end if;
end $$;
revoke execute on function spawn_check_resident_mission(text, bigint) from public;

-- Append one record to the control stream and fold it into the tables.
create or replace function spawn_control_record(p_record jsonb) returns bigint language plpgsql as $$
declare
    v_id bigint;
    v_at bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select a.out_id, a.out_at into v_id, v_at
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', null,
                                jsonb_build_object('name', 'control.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    -- The control append now holds session_control through commit.
    if p_record ->> 'type' = 'task.assigned' and p_record ->> 'kind' = 'resident' then
        perform spawn_check_resident_mission(p_record ->> 'agent_id', (p_record ->> 'mission_id')::bigint);
    elsif p_record ->> 'type' = 'mission.configured' then
        perform spawn_check_resident_mission('agent_resident_' || (p_record #>> '{objectives,resident}'),
                                             (p_record ->> 'id')::bigint);
    elsif p_record ->> 'type' = 'task.stolen' then
        perform spawn_check_resident_mission(p_record ->> 'to_agent',
            (select mission_id from mission_tasks where id = (p_record ->> 'id')::bigint));
    end if;
    -- A host fault is judged again `backoff_ms` after its own record.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'host_fault'
       and jsonb_typeof(p_record -> 'backoff_ms') = 'number' then
        p_record := p_record || jsonb_build_object('due_ms', v_at + (p_record ->> 'backoff_ms')::numeric::bigint);
        update spawn_events set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    -- Infrastructure `aborted` (gate setup refused, exit 3 / CannotJudge's abort row) gets the same server-stamped due time from its.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'aborted'
       and jsonb_typeof(p_record -> 'backoff_ms') = 'number' then
        p_record := p_record || jsonb_build_object('due_ms', v_at + (p_record ->> 'backoff_ms')::numeric::bigint);
        update spawn_events set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    -- An owner's hold expires `bound_s` after its own record, the same way.
    if p_record ->> 'type' = 'source.held' and jsonb_typeof(p_record -> 'bound_s') = 'number' then
        p_record := p_record || jsonb_build_object('expires_ms', v_at + (p_record ->> 'bound_s')::numeric::bigint * 1000);
        update spawn_events set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    perform spawn_control_apply(p_record, v_at, v_id);
    -- Live write path only (never refold): fence leased/queued remote jobs of a terminal task.
    if p_record ->> 'type' in ('task.aborted', 'task.over_budget', 'task.cancelled') and p_record ->> 'id' ~ '^[0-9]+$' then
        update spawn_remote_jobs j set state = 'cancelled', finished_at_ms = v_at, lease_epoch = j.lease_epoch + 1,
               node_id = null, boot_id = null, lease_expires_ms = null, grace_until_ms = null, grant_seq = null,
               runtime_phase = case when j.runtime_phase is not null then 'done' else null end,
               result = coalesce(j.result, '{}'::jsonb) || jsonb_build_object('cancelled_reason', 'task_terminal')
         where j.task_id = (p_record ->> 'id')::bigint and j.kind = 'agent' and j.state in ('queued', 'leased', 'result_pending')
           and not exists (select 1 from spawn_remote_return_locks l where l.task_id = j.task_id);
    end if;
    return v_id;
end $$;

-- Rebuild the tables from the log. Ids come from the records, so the identity sequences stay ahead of every row.
create or replace function spawn_control_refold() returns void language plpgsql as $$
declare
    v_event record;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    delete from mission_task_stage_facts;
    delete from mission_source_holds;
    delete from mission_retired_objectives;
    delete from mission_source_reds;
    delete from mission_source_red_probes;
    delete from spawn_alerts;
    delete from coord_leases;
    delete from coord_chain_bundles;
    delete from coord_splits;
    delete from coord_contracts;
    delete from coord_decisions;
    delete from mission_tasks;
    delete from mission_residents;
    delete from mission_missions;
    delete from spawn_follow_ups;
    for v_event in
        select e.id, e.kind -> 'detail' -> 'record' as record, e.recorded_at_ms
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded' order by e.session_seq
    loop
        perform spawn_control_apply(v_event.record, v_event.recorded_at_ms, v_event.id);
    end loop;
end $$;

-- Whether `p_source` is a mission source Spawn hands to git: an absolute path, an https:// or ssh:// URL, or ssh's `user@host:path`.
create or replace function spawn_source_allowed(p_source text) returns boolean language sql immutable as $$
    select p_source is not null and length(p_source) <= 4096 and (p_source ~ '^/[^[:cntrl:]]*$'
            or p_source ~ '^(https|ssh)://[^-/[:space:][:cntrl:]][^[:space:][:cntrl:]]*$'
            or p_source ~ '^[A-Za-z0-9_][A-Za-z0-9._-]*@[A-Za-z0-9][A-Za-z0-9.-]*:[^-:[:space:][:cntrl:]][^[:space:][:cntrl:]]*$')
$$;

create or replace function spawn_mission_add(p_text text, p_sources jsonb, p_origin text)
returns bigint language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_id bigint;
    v_source jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not add missions', session_user using errcode = '42501';
    end if;
    if coalesce(trim(p_text), '') = '' then
        raise exception 'a mission needs text';
    end if;
    if jsonb_typeof(coalesce(p_sources, '[]'::jsonb)) <> 'array' then
        raise exception 'a mission''s sources are a list' using errcode = '22023';
    end if;
    -- Every source is one git runs as the owner: a checked shape, and from the supervisor only one a human already gave a mission.
    for v_source in select value from jsonb_array_elements(coalesce(p_sources, '[]'::jsonb)) loop
        if jsonb_typeof(v_source) <> 'string' or not spawn_source_allowed(v_source #>> '{}') then
            raise exception 'a source is an absolute path or an https:// or ssh:// URL, not %',
                v_source using errcode = '22023';
        end if;
        if v_caller = 'spawn_supervisor' and not exists (
            select 1 from mission_missions
             where origin <> 'spawn_supervisor' and sources @> jsonb_build_array(v_source)) then
            raise exception 'the supervisor names only a source a human gave a mission, not %',
                v_source using errcode = '42501';
        end if;
    end loop;
    v_id := nextval(pg_get_serial_sequence('mission_missions', 'id'));
    -- An atomic add + configure takes this mission lock again. Acquire it before the control append, never L2 after L3.
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_id));
    perform spawn_control_record(jsonb_build_object('type', 'mission.added', 'id', v_id, 'text', p_text,
        'origin', case when v_caller = 'spawn_supervisor' then 'spawn_supervisor'
                       else coalesce(p_origin, 'human') end, 'sources', coalesce(p_sources, '[]'::jsonb)));
    return v_id;
end $$;

-- Who cancels, as a `task.cancelled` record names it (`by`).
create or replace function spawn_task_cancel_by() returns text language sql stable as $$
    select case spawn_mission_caller() when 'spawn_supervisor' then 'spawn_supervisor'
                                       else 'human' end
$$;

-- A close or a retirement cancels, in its fold, the work the closure rule does not let go on.
create or replace function spawn_task_record_cancelled(p_open bigint[]) returns void language plpgsql as $$
declare
    v_task bigint;
begin
    for v_task in
        select id from mission_tasks where id = any(p_open) and state = 'cancelled' order by id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task, 'by', spawn_task_cancel_by()));
    end loop;
end $$;

create or replace function spawn_mission_close(p_mission bigint, p_state text, p_summary text)
returns void language plpgsql security definer as $$
declare
    v_open bigint[];
begin
    -- A drop waits for a landing push in flight (spawn_landing_hold), so the push cannot land work of a mission dropped meanwhile.
    if p_state = 'dropped' then
        perform pg_advisory_xact_lock(1399957337);
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not close missions', session_user using errcode = '42501';
    end if;
    if p_state not in ('done', 'dropped') then
        raise exception 'a mission closes as done or dropped';
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and state in ('open', 'active')) then
        raise exception 'mission % is not open', p_mission;
    end if;
    -- A task the close cancels (a drop's, an ungated completion's delivered task) whose node's return is being published.
    if exists (select 1 from mission_tasks k
                 join mission_missions m on m.id = k.mission_id
                 join spawn_remote_return_locks l on l.task_id = k.id
                where k.mission_id = p_mission and not spawn_task_may_continue(k.state, p_state, m.gate is not null,
                          (select r.state from mission_residents r where r.agent_id = k.agent_id))) then
        raise exception 'mission % has a task publishing a completed remote return; retry once publication settles',
            p_mission using errcode = '55000';
    end if;
    select coalesce(array_agg(id), '{}') into v_open
      from mission_tasks where mission_id = p_mission and state <> 'cancelled';
    perform spawn_control_record(jsonb_build_object(
        'type', 'mission.closed', 'id', p_mission, 'state', p_state, 'summary', p_summary));
    perform spawn_task_record_cancelled(v_open);
end $$;

-- Assign one task. A resident must be approved.
drop function if exists spawn_task_assign(bigint, text, text, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb, text, text);
-- `p_pin` (objective 239, `--pin`): the task stays with its worker, never stolen; the record names `pinned` true, and nothing otherwise.
create or replace function spawn_task_assign(p_mission bigint, p_kind text, p_worker text,
                                             p_brief text, p_model text default 'default', p_again boolean default false,
                                             p_pin boolean default false, p_difficulty integer default 2,
                                             p_preset text default null, p_classification jsonb default null,
                                             p_engine text default null, p_model_label text default null,
                                             p_placement text default null)
returns bigint language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_id bigint;
    v_agent text;
    v_session text;
    v_label text;
    v_duplicate bigint;
    v_duplicate_state text;
    v_preset grading_presets%rowtype;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if v_caller is null then
        raise exception '% may not assign tasks', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and state in ('open', 'active')) then
        raise exception 'mission % is not open', p_mission;
    end if;
    if coalesce(trim(p_brief), '') = '' then
        raise exception 'a task needs a brief';
    end if;
    if p_model is null or p_model not in ('default', 'cheap') then
        raise exception 'a task runs on the default or cheap model profile, not %', p_model;
    end if;
    if p_difficulty is null or p_difficulty not in (1, 2, 3) then
        raise exception 'a task''s difficulty is 1, 2 or 3 (l1, l2 or l3), not %', p_difficulty;
    end if;
    if p_classification is not null and (jsonb_typeof(p_classification) <> 'object'
            or spawn_grade_wire(p_classification -> 'difficulty') is null
            or jsonb_typeof(p_classification -> 'signals') is distinct from 'array') then
        raise exception 'a classification is an object naming its difficulty and signals, not %', p_classification;
    end if;
    if p_engine is not null and (p_engine !~ '^[a-z][a-z0-9_-]*$') then
        raise exception 'an engine is a registered lowercase driver name, not %', p_engine;
    end if;
    if p_model_label is not null and coalesce(trim(p_model_label), '') = '' then
        raise exception 'a model label cannot be blank';
    end if;
    if p_model_label is not null and p_engine = 'claude' then
        raise exception 'claude takes no direct --model-label (%)', p_model_label;
    end if;
    if p_placement is not null and p_placement not in ('local', 'remote') then
        raise exception 'a task''s placement is local or remote, not %', p_placement;
    end if;
    if p_placement is not null and p_kind is distinct from 'ephemeral' then
        raise exception 'a resident runs where its mission places it: --placement is for an ephemeral task';
    end if;
    if p_placement = 'remote' and (select m.sources ->> 0 from mission_missions m where m.id = p_mission) is null then
        raise exception 'mission % has no source: a remote task starts from its source''s main', p_mission;
    end if;
    if p_preset is not null then
        select * into v_preset from grading_presets where preset_id = p_preset;
        if v_preset.preset_id is null then
            raise exception 'preset % is not in the grading catalog', p_preset;
        end if;
        if v_preset.state not in ('active', 'demoted') then
            raise exception 'preset % is %: only an active or demoted preset is routed', p_preset, v_preset.state;
        end if;
        if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_difficulty then
            raise exception 'preset % is graded %, below the l% task it is assigned', p_preset,
                coalesce('l' || coalesce(v_preset.locked_grade, v_preset.calibrated_grade), 'nothing'), p_difficulty;
        end if;
        if v_preset.model_profile <> p_model then
            raise exception 'preset % runs on the % model profile, not %', p_preset, v_preset.model_profile, p_model;
        end if;
    end if;
    if p_kind = 'resident' then
        select agent_id, session_id into v_agent, v_session
          from mission_residents where name = p_worker and state = 'approved';
        if v_agent is null then
            raise exception 'resident % is not approved', p_worker;
        end if;
        v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    elsif p_kind = 'ephemeral' then
        v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
        v_label := left(regexp_replace(lower(coalesce(p_worker, 'task')), '[^a-z0-9]+', '_', 'g'), 20);
        v_label := trim(both '_' from v_label);
        if v_label = '' then v_label := 'task'; end if;
        v_agent := format('agent_worker_%s_%s', v_label, v_id);
        v_session := format('session_worker_%s_%s', v_label, v_id);
    else
        raise exception 'a task is resident or ephemeral, not %', p_kind;
    end if;
    select k.id, k.state into v_duplicate, v_duplicate_state
      from mission_tasks k
      join mission_missions m on m.id = k.mission_id
     where k.mission_id = p_mission and btrim(k.brief, E' \t\r\n') = btrim(p_brief, E' \t\r\n')
       and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
            or (k.state = 'accepted' and m.gate is not null)) order by k.id limit 1;
    if v_duplicate is not null and v_caller = 'spawn_supervisor' and p_again is not true then
        raise exception 'task % of mission % has the same brief and is %: a duplicate is not assigned (cancel it first, or assign again on purpose with --again)',
            v_duplicate, p_mission, v_duplicate_state;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', p_mission, 'kind', p_kind,
        'agent_id', v_agent, 'session_id', v_session, 'brief', p_brief, 'model', p_model,
        'created_by', case when v_caller = 'owner' then 'human' else v_caller end) || case when v_duplicate is not null
                then jsonb_build_object('duplicate_of', v_duplicate) else '{}'::jsonb end
        || case when p_pin then jsonb_build_object('pinned', true) else '{}'::jsonb end
        || case when p_preset is not null or p_difficulty <> 2 then jsonb_strip_nulls(jsonb_build_object(
                         'difficulty', 'l' || p_difficulty, 'preset_id', p_preset, 'tier_role', case coalesce(
                             case when v_preset.preset_id is not null and v_preset.state in ('active', 'demoted')
                                  then coalesce(v_preset.locked_grade, v_preset.calibrated_grade) end, p_difficulty)
                             when 1 then 'mechanical-offload'
                             when 2 then 'mainline'
                             when 3 then 'top-decision' end))
                else '{}'::jsonb end || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end || case when p_classification is not null
                then jsonb_build_object('classification', p_classification)
                else '{}'::jsonb end || case when p_engine is not null or p_model_label is not null
                then jsonb_strip_nulls(jsonb_build_object('engine', p_engine, 'model_label', nullif(trim(p_model_label), '')))
                else '{}'::jsonb end || case when p_placement is not null
                then jsonb_build_object('placement', p_placement) else '{}'::jsonb end);
    return v_id;
end $$;

-- The dispatcher's bookkeeping, owner only: a task's delivery command was submitted; a delivered task's report arrived.
create or replace function spawn_task_delivered(p_task bigint, p_command bigint)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_session text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id, session_id into v_lock_mission, v_session
      from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || coalesce(v_session, '')));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record deliveries', session_user using errcode = '42501';
    end if;
    -- A task of a closed mission, or of a retired resident, is not delivered (the closure rule).
    if not exists (select 1 from mission_tasks where id = p_task and state in ('assigned', 'revise'))
       or not spawn_task_may_move(p_task, 'delivered') then
        return false;
    end if;
    if exists (select 1 from mission_tasks sibling
                where sibling.session_id = v_session and sibling.id <> p_task and sibling.state = 'delivered') then
        return false;
    end if;
    -- A delivery planned before a move (objective 239, task.stolen) is never recorded for the old worker.
    if exists (select 1 from spawn_commands c join mission_tasks k on k.id = p_task
                where c.id = p_command and k.stolen_at_ms is not null and c.session_id is distinct from k.session_id) then
        return false;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'task.delivered', 'id', p_task, 'command_id', p_command));
    return true;
end $$;

-- Whether a delivery of task `p_task` to its session on this host is under way or done (AR-5C).
create or replace function spawn_task_local_delivery_claimed(p_task bigint) returns boolean language sql stable as $$
    select exists (
        select 1 from spawn_commands c join mission_tasks k on k.id = p_task
         where c.principal = 'spawn-dispatch'
           and c.idempotency_key ~>=~ ('deliver-' || p_task || '-' || k.revisions)
           and c.idempotency_key ~<~ ('deliver-' || p_task || '-' || k.revisions || '.')
           and c.idempotency_key ~ ('^deliver-' || p_task || '-' || k.revisions || '(-retry-[0-9]+)?(-moved-[0-9]+)?$')
           and ((c.state not in ('failed', 'cancelled') and c.succeeded is distinct from false) or (c.state <> 'cancelled'
                    and strpos(coalesce(c.error, ''), 'may have been typed and the log cannot tell; it is not typed again')
                        > 0)))
$$;

-- The latest work agent `p_agent` had returned from a node and recorded here (AR-5C).
create or replace function spawn_agent_remote_return_gen(p_agent text) returns bigint language sql stable as $$
    select coalesce((select max(e.id) from spawn_events e
                      where e.agent_id = p_agent and e.event_name = 'artifact.committed'
                        and e.kind -> 'detail' ->> 'reason' = 'node_returned'), 0)
$$;

-- Where agent `p_agent`'s sealed handoffs stand in the control log.
create or replace function spawn_agent_handoff_gen(p_agent text) returns bigint language sql stable as $$
    select coalesce((select max(e.session_seq)
                       from mission_tasks k
                       join spawn_events e on e.session_id = 'session_control' and e.event_name = 'control.recorded'
                        and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
                        and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                        and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object'
                      where k.agent_id = p_agent), 0)
$$;

-- A delivery's command, submitted by the dispatcher (AR-5C), owner only.
drop function if exists spawn_task_delivery_submit(bigint, text, text, text, text, jsonb);
create or replace function spawn_task_delivery_submit(p_task bigint, p_principal text, p_key text, p_agent text,
                                                      p_session text, p_action jsonb, p_expected_remote_gen bigint default null)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not deliver tasks', session_user using errcode = '42501';
    end if;
    -- Quarantine sessions already shared before this rule was introduced.
    perform spawn_check_resident_mission(p_agent, v_lock_mission);
    if exists (select 1 from mission_tasks k
                where k.session_id = p_session and k.id <> p_task and k.state = 'delivered')
       or exists (select 1 from mission_tasks k
                   where k.session_id = p_session and k.id <> p_task and k.state in ('assigned', 'revise')
                     and spawn_task_local_delivery_claimed(k.id)) or exists (select 1 from mission_tasks k
                   where k.id = p_task and k.state = 'revise' and spawn_task_is_remote_delivery(k.id))
       -- Placed on a node by its assigner: only the integrator delivers it.
       or exists (select 1 from mission_tasks k where k.id = p_task and k.placement = 'remote')
       or exists (select 1 from spawn_remote_return_locks l
                    join mission_tasks k on k.id = l.task_id
                   where k.agent_id = p_agent) or (p_expected_remote_gen is not null
           and spawn_agent_remote_return_gen(p_agent) <> p_expected_remote_gen) then
        return null;
    end if;
    if not exists (select 1 from mission_tasks k
                    where k.id = p_task and k.state in ('assigned', 'revise')
                      and k.agent_id = p_agent and k.session_id = p_session
                      and p_key ~ ('^deliver-' || p_task || '-' || k.revisions || '(-retry-[0-9]+)?(-moved-[0-9]+)?$')) then
        return null;
    end if;
    select s.out_id into v_id from spawn_submit(p_principal, p_key, p_agent, p_session, p_action) s;
    return v_id;
end $$;

-- A command the dispatcher or the recovery sends a session of this host that delivers no task.
create or replace function spawn_session_local_submit(p_principal text, p_key text, p_agent text, p_session text,
                                                      p_action jsonb) returns bigint language plpgsql security definer as $$
declare
    v_type text := coalesce(p_action ->> 'type', '');
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not send commands to sessions', session_user using errcode = '42501';
    end if;
    if (v_type not in ('stop', 'discard') or (v_type = 'stop' and p_key like 'pause-%'))
       and exists (select 1 from mission_tasks k
                    where k.session_id = p_session and k.state = 'delivered' and spawn_task_is_remote_delivery(k.id)) then
        return null;
    end if;
    select s.out_id into v_id from spawn_submit(p_principal, p_key, p_agent, p_session, p_action) s;
    return v_id;
end $$;

-- The agent job task `p_task`'s latest `task.delivered` names (AR-5C), carried along the recoveries of that delivery, or null when it.
create or replace function spawn_task_remote_job(p_task bigint) returns text language plpgsql stable as $$
declare
    v_job text;
    v_next text;
    v_fan bigint;
    v_seen text[];
    v_delivery bigint;
begin
    select e.kind -> 'detail' -> 'record' ->> 'remote_job', e.id into v_job, v_delivery
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
       and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text order by e.id desc limit 1;
    if v_job is null then
        return null;
    end if;
    v_seen := array[v_job];
    for v_hop in 1..65 loop
        -- One hop's successors: the live rows of this task's agent jobs that name this job as the one they recovered, and the hops the.
        select count(distinct cand.next_job_id), min(cand.next_job_id) into v_fan, v_next
          from (
              select j.job_id as next_job_id
                from spawn_remote_jobs j
               where (j.spec ->> 'recovered_from_job_id') = v_job and j.task_id = p_task and j.kind = 'agent'
              union
              select r.new_job_id
                from (
                    select e.kind -> 'detail' -> 'record' ->> 'new_job_id' as new_job_id
                      from spawn_events e
                     where e.session_id = 'session_control' and e.event_name = 'node.recorded'
                       and e.kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued'
                       and e.kind -> 'detail' -> 'record' ->> 'old_job_id' = v_job and e.id > v_delivery
                       and ((e.kind -> 'detail' -> 'record' ->> 'task_id') is null
                            or (e.kind -> 'detail' -> 'record' ->> 'task_id') = p_task::text)
                       and ((e.kind -> 'detail' -> 'record' ->> 'delivery_event_id') is null
                            or (e.kind -> 'detail' -> 'record' ->> 'delivery_event_id') = v_delivery::text)) r
               where r.new_job_id is not null
                 -- The ledger has the last word on a job it still holds.
                 and not exists (select 1 from spawn_remote_jobs j
                                  where j.job_id = r.new_job_id and (j.task_id is distinct from p_task
                                         or j.kind is distinct from 'agent' or (j.spec ->> 'recovered_from_job_id')
                                            is distinct from v_job))) cand;
        if v_fan > 1 then
            return null;
        end if;
        if v_next is null then
            return v_job;
        end if;
        if v_next = any(v_seen) or v_hop = 65 then
            return null;
        end if;
        v_seen := array_append(v_seen, v_next);
        v_job := v_next;
    end loop;
    return null;
end $$;

-- Whether task `p_task`'s latest delivery went to a node (AR-5C).
create or replace function spawn_task_is_remote_delivery(p_task bigint) returns boolean language sql stable as $$
    select coalesce((select (e.kind -> 'detail' -> 'record' ->> 'remote_job') is not null
           from spawn_events e
          where e.session_id = 'session_control' and e.event_name = 'control.recorded'
            and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
            and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text order by e.id desc limit 1), false)
$$;

-- Whether remote job `p_job` (of `p_kind`, in `p_state`, for task `p_task`) is a dead-lettered agent job its task still waits on.
create or replace function spawn_remote_job_dead_unalerted(p_job text, p_kind text, p_state text, p_task bigint
) returns boolean language sql stable as $$
    select coalesce(p_kind = 'agent' and p_state = 'dead_letter' and p_task is not null
                    and not exists (select 1 from spawn_alerts a
                                     where a.key = 'remote_agent_dead:' || p_job) and exists (select 1 from mission_tasks k
                                 where k.id = p_task and k.state = 'delivered' and spawn_task_remote_job(k.id) = p_job), false)
$$;

-- A task delivered to a remote agent (AR-5C, `spawn task remote`), owner only, atomic.
drop function if exists spawn_task_delivered_remote(bigint, jsonb);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint, text);
-- #483: the 8-arg overload gained `p_auto` (the atomic mission pause/halt re-check for automatic re-dispatch).
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint, text, bigint);
create or replace function spawn_task_delivered_remote(p_task bigint, p_revisions integer, p_agent text, p_session text,
                                                       p_job jsonb, p_expected_remote_gen bigint default null,
                                                       p_expected_contract_digest text default null,
                                                       p_expected_handoff_seq bigint default null, p_auto boolean default false)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_latest_contract_digest text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record deliveries', session_user using errcode = '42501';
    end if;
    -- Quarantine sessions already shared before this rule was introduced.
    perform spawn_check_resident_mission(p_agent, v_lock_mission);
    if not exists (select 1 from mission_tasks
                    where id = p_task and state in ('assigned', 'revise') and revisions = p_revisions and agent_id = p_agent
                      and session_id = p_session) or not spawn_task_may_move(p_task, 'delivered')
       or exists (select 1 from mission_tasks k
                   where k.session_id = p_session and k.state in ('assigned', 'revise')
                     and spawn_task_local_delivery_claimed(k.id)) or exists (select 1 from spawn_commands c
                   where c.session_id = p_session and c.state not in ('finished', 'failed', 'cancelled'))
       or exists (select 1 from mission_tasks sibling
                   where sibling.session_id = p_session and sibling.id <> p_task and sibling.state = 'delivered')
       or exists (select 1 from spawn_remote_return_locks l
                    join mission_tasks k on k.id = l.task_id
                   where k.agent_id = p_agent) or (p_expected_remote_gen is not null
           and spawn_agent_remote_return_gen(p_agent) <> p_expected_remote_gen)
       -- The resident memory this job carries is still the agent's latest.
       or (p_expected_handoff_seq is not null and spawn_agent_handoff_gen(p_agent) <> p_expected_handoff_seq)
       -- #483: an AUTOMATIC re-dispatch (the unattended revise pass) must not queue a fresh job while its mission is paused or halted.
       or (p_auto and not exists (
               select 1 from mission_missions m
                where m.id = v_lock_mission and m.state in ('open', 'active') and m.pause_event is null
                  and m.halted is null)) then
        return false;
    end if;
    -- The contract the delivery packed is still the task's latest (a contract is written under the mission's lock held here).
    select c.digest into v_latest_contract_digest from coord_contracts c
     where c.task = p_task order by c.revision desc limit 1;
    if p_expected_contract_digest is not null
       and v_latest_contract_digest is distinct from nullif(p_expected_contract_digest, '') then
        return false;
    end if;
    if p_job ->> 'kind' is distinct from 'agent' or (p_job ->> 'task_id')::bigint is distinct from p_task then
        raise exception 'a remote delivery queues an agent job for its own task' using errcode = '22023';
    end if;
    -- A contracted task goes to a node with its context (Phase 2A).
    if v_latest_contract_digest is not null then
        if p_job #>> '{spec,inputs,context_digest}' is null then
            raise exception 'task % has a contract: its remote job must carry its context pack (inputs.context_digest)',
                p_task using errcode = '22023';
        end if;
        if p_expected_contract_digest is null then
            raise exception 'task % has a contract: its remote delivery must name its contract digest (p_expected_contract_digest)',
                p_task using errcode = '22023';
        end if;
    end if;
    perform spawn_remote_job_enqueue(p_job);
    perform spawn_control_record(jsonb_build_object('type', 'task.delivered', 'id', p_task, 'remote_job', p_job ->> 'job_id'));
    return true;
end $$;

-- Record a report. `p_commit` names the agent's checkpoint the report's turn ended with.
drop function if exists spawn_task_reported(bigint, text, text);
create or replace function spawn_task_reported(p_task bigint, p_report text, p_commit text, p_handoff jsonb default null,
                                               p_handoff_digest text default null)
returns boolean language plpgsql security definer as $$
begin
    return spawn_task_report_record(p_task, p_report, p_commit, p_handoff, p_handoff_digest, null);
end $$;

-- The mission's lock every delivery and report of task `p_task` takes, and the owner-only rule of a report.
create or replace function spawn_task_report_lock(p_task bigint) returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record reports', session_user using errcode = '42501';
    end if;
end $$;

-- The publications of nodes' returns under way (AR-5C collection), one per task.
create table if not exists spawn_remote_return_locks (
    task_id bigint primary key,
    job_id text not null,
    lease_epoch bigint not null,
    head text not null,
    reserved_at_ms bigint not null,
    writer_id text not null,
    fence_token text not null,
    deadline_ms bigint not null,
    state text not null default 'publishing',
    constraint spawn_remote_return_locks_state_check
        check (state in ('publishing', 'uncertain')));
revoke all on spawn_remote_return_locks from public;
-- A table an earlier version made is brought up to date here, once.
do $$
declare
    v_table regclass := format('%I.spawn_remote_return_locks', current_schema())::regclass;
    v_check text;
    v_upgrading boolean := false;
begin
    if not exists (select 1 from pg_attribute a
                    where a.attrelid = v_table and a.attname = 'state' and a.attnum > 0 and not a.attisdropped) then
        alter table spawn_remote_return_locks add column state text not null default 'uncertain';
        alter table spawn_remote_return_locks alter column state set default 'publishing';
        v_upgrading := true;
    end if;
    for v_check in
        select c.conname from pg_constraint c
         where c.conrelid = v_table and c.contype = 'c' and pg_get_constraintdef(c.oid) like '%uncertain_remote%'
    loop
        execute format('alter table spawn_remote_return_locks drop constraint %I', v_check);
        v_upgrading := true;
    end loop;
    if not exists (select 1 from pg_constraint c
                    where c.conrelid = v_table and c.conname = 'spawn_remote_return_locks_state_check') then
        v_upgrading := true;
    end if;
    if v_upgrading then
        update spawn_remote_return_locks set state = 'uncertain';
    end if;
    if not exists (select 1 from pg_constraint c
                    where c.conrelid = v_table and c.conname = 'spawn_remote_return_locks_state_check') then
        alter table spawn_remote_return_locks add constraint spawn_remote_return_locks_state_check
            check (state in ('publishing', 'uncertain'));
    end if;
end $$;

-- Whether job `p_job`'s return stored at `p_lease_epoch` may still be published for task `p_task`.
create or replace function spawn_task_remote_return_current(p_task bigint, p_job text, p_lease_epoch bigint)
returns boolean language plpgsql stable as $$
begin
    return p_job is not null and exists (select 1 from spawn_remote_jobs j
                    where j.job_id = p_job and j.kind = 'agent' and j.task_id = p_task
                      and j.state = 'completed' and j.lease_epoch = p_lease_epoch
                      and j.result ->> 'lease_epoch' = j.lease_epoch::text)
       and exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'delivered')
       and spawn_task_remote_job(p_task) is not distinct from p_job and spawn_task_may_move(p_task, 'reported');
end $$;

-- Reserve the publication of job `p_job`'s return (`p_head`, stored at `p_lease_epoch`) for task `p_task` as writer `p_writer` with its.
drop function if exists spawn_task_remote_return_reserve(bigint, text, bigint, text);
create or replace function spawn_task_remote_return_reserve(p_task bigint, p_job text, p_lease_epoch bigint, p_head text,
                                                            p_writer text, p_fence text, p_hold_ms bigint)
returns text language plpgsql security definer as $$
declare
    v_held spawn_remote_return_locks%rowtype;
    v_now bigint;
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    if coalesce(p_writer, '') = '' or coalesce(p_fence, '') = '' or p_hold_ms is null or p_hold_ms < 90000 then
        raise exception 'a reservation names its writer and fence and holds at least 90 s' using errcode = '22023';
    end if;
    v_now := spawn_now_ms();
    perform 1 from spawn_remote_jobs j where j.job_id = p_job for share;
    select * into v_held from spawn_remote_return_locks where task_id = p_task for update;
    if found and v_held.fence_token <> p_fence and v_held.deadline_ms > v_now then
        return 'busy';
    end if;
    if not spawn_task_remote_return_current(p_task, p_job, p_lease_epoch) then
        delete from spawn_remote_return_locks l
         where l.task_id = p_task and l.state = 'publishing' and ((l.fence_token = p_fence and l.job_id = p_job
                 and l.lease_epoch = p_lease_epoch) or (l.deadline_ms <= v_now and not (exists (select 1 from mission_tasks k
                                      where k.id = p_task and k.state = 'delivered')
                             and spawn_task_remote_job(p_task) is not distinct from l.job_id)));
        return 'stale';
    end if;
    if v_held.task_id is null then
        insert into spawn_remote_return_locks (task_id, job_id, lease_epoch, head, reserved_at_ms,
                                               writer_id, fence_token, deadline_ms)
        values (p_task, p_job, p_lease_epoch, p_head, v_now, p_writer, p_fence, v_now + p_hold_ms);
        return 'publishing';
    end if;
    if v_held.state = 'uncertain' and (v_held.job_id <> p_job or v_held.head <> p_head) then
        return 'busy';
    end if;
    if v_held.fence_token = p_fence then
        update spawn_remote_return_locks set job_id = p_job, lease_epoch = p_lease_epoch, head = p_head,
               deadline_ms = v_now + p_hold_ms
         where task_id = p_task;
        return v_held.state;
    end if;
    update spawn_remote_return_locks set job_id = p_job, lease_epoch = p_lease_epoch, head = p_head, reserved_at_ms = v_now,
           writer_id = p_writer, fence_token = p_fence, deadline_ms = v_now + p_hold_ms
     where task_id = p_task;
    return v_held.state;
end $$;

-- Mark task `p_task`'s publication reservation of job `p_job` at `p_lease_epoch`, held by writer fence `p_fence`, `uncertain`.
create or replace function spawn_task_remote_return_uncertain(p_task bigint, p_job text, p_lease_epoch bigint, p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    update spawn_remote_return_locks set state = 'uncertain'
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch and fence_token = p_fence;
    return found;
end $$;

-- Whether task `p_task` holds writer fence `p_fence`'s publication reservation of job `p_job` at `p_lease_epoch` for `p_head`.
drop function if exists spawn_task_remote_return_held(bigint, text, bigint, text);
create or replace function spawn_task_remote_return_held(p_task bigint, p_job text, p_lease_epoch bigint, p_head text,
                                                         p_fence text) returns boolean language plpgsql security definer as $$
declare
    v_session text;
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    select session_id into v_session from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || coalesce(v_session, '')));
    perform 1 from spawn_remote_jobs j where j.job_id = p_job for share;
    return exists (select 1 from spawn_remote_return_locks
                    where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch and head = p_head
                      and fence_token = p_fence) and spawn_task_remote_return_current(p_task, p_job, p_lease_epoch);
end $$;

-- Release task `p_task`'s `publishing` reservation of job `p_job` at `p_lease_epoch` held by writer fence `p_fence`, owner only, under.
drop function if exists spawn_task_remote_return_release(bigint, text, bigint);
create or replace function spawn_task_remote_return_release(p_task bigint, p_job text, p_lease_epoch bigint, p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    delete from spawn_remote_return_locks
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch
       and fence_token = p_fence and state = 'publishing';
    return found;
end $$;

-- Release task `p_task`'s reservation of job `p_job` at `p_lease_epoch` held by writer fence `p_fence`, whatever its state, owner only.
create or replace function spawn_task_remote_return_settled(p_task bigint, p_job text, p_lease_epoch bigint, p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    delete from spawn_remote_return_locks
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch and fence_token = p_fence;
    return found;
end $$;

-- The publication reservation task `p_task` holds, owner only, under the mission's lock.
drop function if exists spawn_task_remote_return_reservation(bigint);
create or replace function spawn_task_remote_return_reservation(p_task bigint)
returns table (job_id text, lease_epoch bigint, head text, state text, expired boolean) language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    return query
        select l.job_id, l.lease_epoch, l.head, l.state, l.deadline_ms <= spawn_now_ms()
          from spawn_remote_return_locks l where l.task_id = p_task;
end $$;

-- The report of task `p_task` checked and recorded, as spawn_task_reported says, under the mission's lock (spawn_task_report_lock), only.
drop function if exists spawn_task_report_record(bigint, text, text, jsonb, text);
create or replace function spawn_task_report_record(p_task bigint, p_report text, p_commit text,
                                                    p_handoff jsonb, p_handoff_digest text, p_expected_remote_job text)
returns boolean language plpgsql security definer as $$
declare
    v_canonical text;
    v_latest text;
begin
    perform spawn_task_report_lock(p_task);
    -- A local report names no remote job, so it is refused for any task a node holds — including one whose recovery chain reads as.
    if p_expected_remote_job is null then
        if spawn_task_is_remote_delivery(p_task) then
            return false;
        end if;
    elsif spawn_task_remote_job(p_task) is distinct from p_expected_remote_job then
        return false;
    end if;
    if (p_handoff is null) <> (p_handoff_digest is null) then
        raise exception 'a handoff and its digest are recorded together' using errcode = '22023';
    end if;
    if p_handoff is not null and (p_handoff_digest !~ '^sha256:[0-9a-f]{64}$'
            or p_handoff ->> 'task' is distinct from p_task::text or p_handoff ->> 'summary' is distinct from p_report
            or p_handoff ->> 'commit' is distinct from p_commit) then
        raise exception 'the handoff is not task %''s report: its task, summary and commit are the report''s, its digest a sha256',
            p_task using errcode = '22023';
    end if;
    -- Compare and record, under the mission's lock that every contract revision takes too.
    select c.digest into v_latest
      from coord_contracts c where c.task = p_task order by c.revision desc limit 1;
    if p_handoff is null and v_latest is not null then
        raise exception 'task % has contract %: its report is a handoff sealed under it, never prose',
            p_task, v_latest using errcode = '22023';
    end if;
    if p_handoff is not null then
        v_canonical := spawn_coord_canonical_handoff(p_handoff);
        if substr(v_canonical, length(E'spawn-context-v1\n') + 1)::jsonb <> p_handoff
           or p_handoff_digest <> 'sha256:' || encode(sha256(convert_to(v_canonical, 'UTF8')), 'hex') then
            raise exception 'the handoff of task % is not the sealed packet its digest % names',
                p_task, p_handoff_digest using errcode = '22023';
        end if;
        -- A handoff sealed under a contract the task has since revised is not taken.
        if v_latest is not null and p_handoff ->> 'contract' is distinct from v_latest then
            raise exception 'the handoff of task % was sealed under contract %, not its latest %',
                p_task, p_handoff ->> 'contract', v_latest using errcode = '22023';
        end if;
    end if;
    -- A report of work the closure rule dropped is not taken.
    if not exists (select 1 from mission_tasks where id = p_task and state = 'delivered')
       or not spawn_task_may_move(p_task, 'reported') then
        return false;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.reported', 'id', p_task, 'report', p_report, 'commit', p_commit) || case when p_handoff is not null
                then jsonb_build_object('handoff', p_handoff, 'handoff_digest', p_handoff_digest)
                else '{}'::jsonb end);
    return true;
end $$;

create or replace function spawn_task_reported(p_task bigint, p_report text)
returns boolean language plpgsql security definer as $$
begin
    return spawn_task_reported(p_task, p_report, null);
end $$;

-- A remote agent's report of task `p_task` (AR-5C collection), owner only.
drop function if exists spawn_task_reported_remote(bigint, text, text, text);
create or replace function spawn_task_reported_remote(p_task bigint, p_job text, p_report text, p_commit text,
                                                      p_handoff jsonb default null, p_handoff_digest text default null)
returns boolean language plpgsql security definer as $$
begin
    if p_job is null then
        return false;
    end if;
    return spawn_task_report_record(p_task, p_report, p_commit, p_handoff, p_handoff_digest, p_job);
end $$;

-- Owner-only auto-bounce for an unattended remote task whose report was refused for good (`22023` or `42501`).
drop function if exists spawn_task_remote_report_refused(bigint, text, text, integer);
drop function if exists spawn_task_remote_report_refused(bigint, text, text, integer, boolean);
create or replace function spawn_task_remote_report_refused(p_task bigint, p_job text, p_reason text, p_max_revisions integer,
    p_quality boolean default true, p_refusal_kind text default 'draft_only'
) returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks%rowtype;
    v_attended_on text;
    v_note text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record remote report refusals', session_user using errcode = '42501';
    end if;
    if p_refusal_kind not in ('draft_only', 'classifier_trip', 'empty_report', 'unrelated_head', 'empty_report_unrelated_head') then
        raise exception 'refusal kind % is not supported', p_refusal_kind using errcode = '22023';
    end if;
    select * into v_task from mission_tasks where id = p_task;
    if v_task.id is null then
        return jsonb_build_object('outcome', 'terminal', 'state', 'missing');
    end if;
    if v_task.state in ('cancelled', 'accepted', 'landed') then
        return jsonb_build_object('outcome', 'terminal', 'state', v_task.state);
    end if;
    if v_task.state <> 'delivered' or p_job is null or spawn_task_remote_job(p_task) is distinct from p_job then
        return jsonb_build_object('outcome', 'not_current', 'state', v_task.state);
    end if;
    select j.attended_on into v_attended_on
      from spawn_remote_jobs j
     where j.job_id = p_job;
    if v_attended_on is not null then
        return jsonb_build_object('outcome', 'attended', 'revisions', v_task.revisions);
    end if;
    if v_task.revisions >= greatest(coalesce(p_max_revisions, 0), 0) then
        return jsonb_build_object('outcome', 'cap_exhausted', 'revisions', v_task.revisions);
    end if;
    if not spawn_task_may_move(p_task, 'revise') then
        return jsonb_build_object('outcome', 'cannot_revise', 'revisions', v_task.revisions);
    end if;
    v_note := coalesce(nullif(btrim(coalesce(p_reason, '')), ''), 'remote report refused');
    perform spawn_control_record(jsonb_build_object('type', 'task.reviewed', 'id', p_task, 'accepted', false, 'note', v_note,
        'revision', v_task.revisions, 'by', 'remote-report-refused', 'remote_job', p_job) || case when p_quality is false
              then jsonb_build_object('quality', false, 'refusal_kind', p_refusal_kind)
              else jsonb_build_object('quality', true) end);
    return jsonb_build_object('outcome', 'bounced', 'revisions', v_task.revisions + 1);
end $$;

-- Append one record to the control stream under an idempotency key (the event's source key) and fold it.
create or replace function spawn_control_record_keyed(p_record jsonb, p_key text) returns bigint language plpgsql as $$
declare
    v_id bigint;
    v_at bigint;
    v_inserted boolean;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select a.out_id, a.out_at, a.out_inserted into v_id, v_at, v_inserted
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', p_key,
                                jsonb_build_object('name', 'control.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    if v_inserted then
        perform spawn_control_apply(p_record, v_at, v_id);
    end if;
    return v_id;
end $$;

-- The JSON of a coordination record's canonical spawn-context-v1 text (the magic line, then the JSON), refused (22023) when it is not.
create or replace function spawn_coord_record_json(p_text text, p_what text) returns jsonb language plpgsql immutable as $$
declare
    v_magic constant text := E'spawn-context-v1\n';
begin
    if p_text is null or not starts_with(p_text, v_magic) then
        raise exception 'a % is spawn-context-v1 text', p_what using errcode = '22023';
    end if;
    if octet_length(convert_to(p_text, 'UTF8')) > 65536 then
        raise exception 'a % is at most 65536 bytes of spawn-context-v1 text', p_what using errcode = '22023';
    end if;
    return substr(p_text, length(v_magic) + 1)::jsonb;
exception when invalid_text_representation or untranslatable_character or numeric_value_out_of_range then
    raise exception 'a % is spawn-context-v1 text: its JSON does not parse', p_what using errcode = '22023';
end $$;
revoke execute on function spawn_coord_record_json(text, text) from public;

-- The canonical spawn-context-v1 encoding of coordination records, at the SQL boundary (`spawn_core::coord::Canonical`).
create or replace function spawn_coord_refuse(p_what text, p_why text) returns void language plpgsql immutable as $$
begin
    raise exception '% refused: %', p_what, p_why using errcode = '22023';
end $$;

-- `p` is an object with exactly the fields `p_fields`.
create or replace function spawn_coord_fields(p jsonb, p_what text, p_fields text[])
returns void language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'object' then
        perform spawn_coord_refuse(p_what, 'not an object');
    end if;
    if (select array_agg(k order by k) from jsonb_object_keys(p) k)
       is distinct from (select array_agg(k order by k) from unnest(p_fields) k) then
        perform spawn_coord_refuse(p_what, 'its fields are exactly ' || array_to_string(p_fields, ', '));
    end if;
end $$;

-- `p`, a list (of at least one item when `p_nonempty`).
create or replace function spawn_coord_list(p jsonb, p_what text, p_nonempty boolean)
returns void language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'array' then
        perform spawn_coord_refuse(p_what, 'not a list');
    end if;
    if p_nonempty and jsonb_array_length(p) = 0 then
        perform spawn_coord_refuse(p_what, 'empty where at least one item is required');
    end if;
end $$;

-- The `"type"` tag of the enum value `p`.
create or replace function spawn_coord_tag(p jsonb, p_what text) returns text language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'object' or jsonb_typeof(p -> 'type') is distinct from 'string' then
        perform spawn_coord_refuse(p_what, 'not an object tagged with its "type"');
    end if;
    return p ->> 'type';
end $$;

-- `Text<N>`: 1 to `p_cap` bytes, no control character but newline and tab.
create or replace function spawn_coord_text(p jsonb, p_what text, p_cap integer) returns text language plpgsql immutable as $$
declare
    v text;
begin
    if jsonb_typeof(p) is distinct from 'string' then
        perform spawn_coord_refuse(p_what, 'not a string');
    end if;
    v := p #>> '{}';
    if v = '' or octet_length(convert_to(v, 'UTF8')) > p_cap then
        perform spawn_coord_refuse(p_what, format('1 to %s bytes', p_cap));
    end if;
    if v ~ '[\x01-\x08\x0b-\x1f\x7f-\x9f]' then
        perform spawn_coord_refuse(p_what, 'a control character other than newline or tab');
    end if;
    return to_json(v)::text;
end $$;

-- An integer from `p_min` to `p_max` (an i64, a u32), written as serde writes it.
create or replace function spawn_coord_int(p jsonb, p_what text, p_min numeric, p_max numeric)
returns text language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'number' or p::text !~ '^(0|-?[1-9][0-9]*)$' then
        perform spawn_coord_refuse(p_what, 'not an integer');
    end if;
    if p::text::numeric < p_min or p::text::numeric > p_max then
        perform spawn_coord_refuse(p_what, format('not from %s to %s', p_min, p_max));
    end if;
    return p::text;
end $$;

create or replace function spawn_coord_i64(p jsonb, p_what text) returns text language sql immutable as $$
    select spawn_coord_int(p, p_what, -9223372036854775808, 9223372036854775807)
$$;

create or replace function spawn_coord_bool(p jsonb, p_what text) returns text language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'boolean' then
        perform spawn_coord_refuse(p_what, 'not a boolean');
    end if;
    return p::text;
end $$;

-- `Sha256`: `sha256:` and 64 lowercase hex digits.
create or replace function spawn_coord_sha(p jsonb, p_what text) returns text language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'string' or p #>> '{}' !~ '^sha256:[0-9a-f]{64}$' then
        perform spawn_coord_refuse(p_what, 'not sha256: and 64 lowercase hex digits');
    end if;
    return p::text;
end $$;

-- `CommitId`: 1 to 256 bytes, no control character.
create or replace function spawn_coord_commit(p jsonb, p_what text) returns text language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'string' or p #>> '{}' = '' or octet_length(convert_to(p #>> '{}', 'UTF8')) > 256
       or p #>> '{}' ~ '[\x01-\x1f\x7f-\x9f]' then
        perform spawn_coord_refuse(p_what, 'not a commit of 1 to 256 bytes without a control character');
    end if;
    return p::text;
end $$;

-- `RepoPath`, as `RepoPath::new` reads one.
create or replace function spawn_coord_path(p jsonb, p_what text) returns text language plpgsql immutable as $$
declare
    v text;
    v_name text;
begin
    if jsonb_typeof(p) is distinct from 'string' then
        perform spawn_coord_refuse(p_what, 'not a string');
    end if;
    v := p #>> '{}';
    if octet_length(convert_to(v, 'UTF8')) > 4096 or v ~ '[\x01-\x1f\x7f-\x9f]' then
        perform spawn_coord_refuse(p_what, 'over 4096 bytes, or a control character');
    end if;
    if v = '' then
        perform spawn_coord_refuse(p_what, 'empty');
    end if;
    foreach v_name in array string_to_array(v, '/') loop
        if v_name in ('', '.', '..') or translate(rtrim(v_name, '. '), 'GIT', 'git') = '.git' then
            perform spawn_coord_refuse(p_what, format('the name %s', to_json(v_name)));
        end if;
    end loop;
    return v;
end $$;

-- A set of paths (`BTreeSet<RepoPath>`): sorted bytewise, each once.
create or replace function spawn_coord_paths(p jsonb, p_what text, p_nonempty boolean)
returns text language plpgsql immutable as $$
declare
    v text;
begin
    perform spawn_coord_list(p, p_what, p_nonempty);
    select '[' || coalesce(string_agg(to_json(x.path)::text, ',' order by x.path collate "C"), '') || ']' into v
      from (select distinct spawn_coord_path(e, p_what) as path from jsonb_array_elements(p) e) x;
    return v;
end $$;

-- A lease (`FileLockLease`): its sort key (`File` before `Dir`, then the path bytewise, then `exclusive` before `shared`) and its JSON.
create or replace function spawn_coord_lease(p jsonb, out kind_rank integer, out root text, out mode text, out body text)
language plpgsql immutable as $$
declare
    v_kind text;
begin
    perform spawn_coord_fields(p, 'a lease', array['path', 'mode']);
    if jsonb_typeof(p -> 'path') = 'object' then
        select k into v_kind from jsonb_object_keys(p -> 'path') k
         where (select count(*) from jsonb_object_keys(p -> 'path')) = 1;
    end if;
    if v_kind is null or v_kind not in ('file', 'dir') then
        perform spawn_coord_refuse('a lease', 'its path is {"file": ...} or {"dir": ...}');
    end if;
    if p -> 'mode' not in ('"exclusive"'::jsonb, '"shared"'::jsonb) then
        perform spawn_coord_refuse('a lease', 'held exclusive or shared');
    end if;
    kind_rank := case v_kind when 'file' then 0 else 1 end;
    root := spawn_coord_path(p -> 'path' -> v_kind, 'a lease''s path');
    mode := p ->> 'mode';
    body := format('{"path":{"%s":%s},"mode":"%s"}', v_kind, to_json(root), mode);
end $$;

-- An invariant: its sort key (variant order, then the list's digest) and its JSON.
create or replace function spawn_coord_invariant(p jsonb, out rank integer, out list text, out body text)
language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an invariant');
begin
    rank := array_position(array['protected_paths_untouched', 'registry_covers_files',
                                 'base_tests_kept', 'no_build_time_code', 'leases_respected'], v_type) - 1;
    if rank is null then
        perform spawn_coord_refuse('an invariant', format('no invariant is %s', to_json(v_type)));
    elsif rank = 0 then
        perform spawn_coord_fields(p, 'an invariant', array['type', 'list']);
        list := spawn_coord_sha(p -> 'list', 'an invariant''s list');
        body := format('{"type":"%s","list":%s}', v_type, list);
    else
        perform spawn_coord_fields(p, 'an invariant', array['type']);
        list := '';
        body := format('{"type":"%s"}', v_type);
    end if;
end $$;

-- An acceptance: a scenario, check or test by name, or a review.
create or replace function spawn_coord_acceptance(p jsonb) returns text language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an acceptance');
begin
    if v_type in ('scenario', 'check', 'test') then
        perform spawn_coord_fields(p, 'an acceptance', array['type', 'name']);
        return format('{"type":"%s","name":%s}', v_type, spawn_coord_text(p -> 'name', 'an acceptance''s name', 200));
    elsif v_type = 'review' then
        perform spawn_coord_fields(p, 'an acceptance', array['type']);
        return '{"type":"review"}';
    end if;
    perform spawn_coord_refuse('an acceptance', format('no acceptance is %s', to_json(v_type)));
    return null;
end $$;

-- The magic line, then `p_json`: a record, refused over 64 KiB (`RECORD_CAP`).
create or replace function spawn_coord_record(p_json text) returns text language plpgsql immutable as $$
declare
    v text := E'spawn-context-v1\n' || p_json;
begin
    if octet_length(convert_to(v, 'UTF8')) > 65536 then
        perform spawn_coord_refuse('a spawn-context-v1 record', 'over 65536 bytes');
    end if;
    return v;
end $$;

-- Canonical JSON for an optional `IntentSpec` on `TaskContract`.
create or replace function spawn_coord_intent(p jsonb) returns text language plpgsql immutable as $$
declare
    v_f text[] := array['id', 'must_hold', 'must_not', 'witnesses'];
    v_mh text; v_mn text; v_ws text := ''; v_tc text := '';
    w jsonb; o jsonb; t jsonb; ok text; ob text; wp text; tk text; ex text;
begin
    if p ? 'tightness_checks' then v_f := array_append(v_f, 'tightness_checks'); end if;
    perform spawn_coord_fields(p, 'an intent', v_f);
    perform spawn_coord_list(p -> 'must_hold', 'an intent''s must_hold', true);
    perform spawn_coord_list(p -> 'must_not', 'an intent''s must_not', true);
    perform spawn_coord_list(p -> 'witnesses', 'an intent''s witnesses', true);
    select string_agg(spawn_coord_text(e, 'an intent''s must_hold', 400), ',' order by n) into v_mh from jsonb_array_elements(p -> 'must_hold') with ordinality as x(e, n);
    select string_agg(spawn_coord_text(e, 'an intent''s must_not', 400), ',' order by n) into v_mn from jsonb_array_elements(p -> 'must_not') with ordinality as x(e, n);
    for w in select e from jsonb_array_elements(p -> 'witnesses') with ordinality as x(e, n) order by n loop
        wp := w ->> 'polarity';
        if wp not in ('positive', 'counterexample') then perform spawn_coord_refuse('a witness', 'polarity must be positive or counterexample'); end if;
        perform spawn_coord_fields(w, 'a witness', case when w ? 'oracle' then array['polarity', 'id', 'claim', 'oracle'] else array['polarity', 'id', 'claim'] end);
        ob := '';
        if w ? 'oracle' then
            o := w -> 'oracle'; ok := o ->> 'kind';
            if ok in ('check', 'test', 'scenario') then
                perform spawn_coord_fields(o, 'a witness oracle', array['kind', 'name']);
                ob := format(',"oracle":{"kind":"%s","name":%s}', ok, spawn_coord_text(o -> 'name', 'a witness oracle', 200));
            elsif ok = 'conservation' then
                perform spawn_coord_fields(o, 'a witness oracle', array['kind', 'metric', 'max_violation']);
                ob := format(',"oracle":{"kind":"conservation","metric":%s,"max_violation":%s}', spawn_coord_text(o -> 'metric', 'a witness oracle', 120), spawn_coord_int(o -> 'max_violation', 'a witness oracle', 0, 18446744073709551615));
            else perform spawn_coord_refuse('a witness oracle', 'unknown oracle kind'); end if;
        end if;
        v_ws := v_ws || case when v_ws = '' then '' else ',' end || format('{"polarity":"%s","id":%s,"claim":%s%s}', wp, spawn_coord_text(w -> 'id', 'a witness id', 64), spawn_coord_text(w -> 'claim', 'a witness claim', 400), ob);
    end loop;
    if p ? 'tightness_checks' then
        perform spawn_coord_list(p -> 'tightness_checks', 'an intent''s tightness_checks', false);
        for t in select e from jsonb_array_elements(p -> 'tightness_checks') with ordinality as x(e, n) order by n loop
            perform spawn_coord_fields(t, 'a tightness check', case when t ? 'surviving_exploits' then array['kind', 'author_id', 'reviewer_id', 'surviving_exploits'] else array['kind', 'author_id', 'reviewer_id'] end);
            perform spawn_coord_fields(t -> 'kind', 'a tightness check kind', array['kind']);
            tk := t -> 'kind' ->> 'kind';
            if tk not in ('adversarial_spec_gaming', 'blind_round_trip') then perform spawn_coord_refuse('a tightness check', 'unknown kind'); end if;
            ex := '';
            if t ? 'surviving_exploits' then
                perform spawn_coord_list(t -> 'surviving_exploits', 'surviving_exploits', false);
                select string_agg(spawn_coord_text(e, 'a surviving exploit', 64), ',' order by n) into ex from jsonb_array_elements(t -> 'surviving_exploits') with ordinality as x(e, n);
                if ex is not null then ex := ',"surviving_exploits":[' || ex || ']'; else ex := ''; end if;
            end if;
            v_tc := v_tc || case when v_tc = '' then '' else ',' end || format('{"kind":{"kind":"%s"},"author_id":%s,"reviewer_id":%s%s}', tk, spawn_coord_text(t -> 'author_id', 'author_id', 120), spawn_coord_text(t -> 'reviewer_id', 'reviewer_id', 120), ex);
        end loop;
        if v_tc <> '' then v_tc := ',"tightness_checks":[' || v_tc || ']'; end if;
    end if;
    return format('{"id":%s,"must_hold":[%s],"must_not":[%s],"witnesses":[%s]%s}', spawn_coord_text(p -> 'id', 'an intent''s id', 120), v_mh, v_mn, v_ws, v_tc);
end $$;

-- The canonical text of the contract `p` (`TaskContract`).
create or replace function spawn_coord_canonical_contract(p jsonb) returns text language plpgsql immutable as $$
declare
    v_non_goals text;
    v_leases text;
    v_invariants text;
    v_acceptance text;
    v_fields text[] := array['task', 'revision', 'mission', 'source', 'base', 'goal', 'non_goals', 'leases', 'invariants', 'acceptance', 'context'];
    v_split_from text := '';
    v_intent text := '';
    v_parent_budget text;
    v_allocated_budget text;
begin
    if p ? 'split_from' then
        v_fields := array_append(v_fields, 'split_from');
        perform spawn_coord_fields(p -> 'split_from', 'a contract''s split_from',
            array['parent_contract', 'parent_depth', 'parent_budget', 'allocated_budget']);
        v_parent_budget := spawn_coord_int(p -> 'split_from' -> 'parent_budget', 'a contract''s split_from parent_budget', 1, 18446744073709551615);
        v_allocated_budget := spawn_coord_int(p -> 'split_from' -> 'allocated_budget', 'a contract''s split_from allocated_budget', 1, 18446744073709551615);
        if v_allocated_budget::numeric > v_parent_budget::numeric then
            perform spawn_coord_refuse('a contract''s split_from', 'allocated_budget over parent_budget');
        end if;
        v_split_from := format(
            ',"split_from":{"parent_contract":%s,"parent_depth":%s,"parent_budget":%s,"allocated_budget":%s}',
            spawn_coord_sha(p -> 'split_from' -> 'parent_contract', 'a contract''s split_from parent_contract'),
            spawn_coord_int(p -> 'split_from' -> 'parent_depth', 'a contract''s split_from parent_depth', 0, 255),
            v_parent_budget,
            v_allocated_budget);
    end if;
    if p ? 'intent' then
        v_fields := array_append(v_fields, 'intent');
        v_intent := ',"intent":' || spawn_coord_intent(p -> 'intent');
    end if;
    perform spawn_coord_fields(p, 'a contract', v_fields);
    perform spawn_coord_fields(p -> 'base', 'a contract''s base', array['commit', 'snapshot']);
    perform spawn_coord_fields(p -> 'context', 'a contract''s context', array['bundle', 'through_event']);
    perform spawn_coord_list(p -> 'non_goals', 'a contract''s non-goals', false);
    perform spawn_coord_list(p -> 'leases', 'a contract''s leases', false);
    perform spawn_coord_list(p -> 'invariants', 'a contract''s invariants', false);
    perform spawn_coord_list(p -> 'acceptance', 'a contract''s acceptance', true);
    select string_agg(spawn_coord_text(e, 'a non-goal', 200), ',' order by n)
      into v_non_goals from jsonb_array_elements(p -> 'non_goals') with ordinality as x(e, n);
    select string_agg(l.body, ',' order by l.kind_rank, l.root collate "C", l.mode) into v_leases
      from (select distinct s.kind_rank, s.root, s.mode, s.body
              from jsonb_array_elements(p -> 'leases') e
             cross join lateral spawn_coord_lease(e) s) l;
    select string_agg(i.body, ',' order by i.rank, i.list collate "C") into v_invariants
      from (select distinct s.rank, s.list, s.body
              from jsonb_array_elements(p -> 'invariants') e
             cross join lateral spawn_coord_invariant(e) s) i;
    select string_agg(spawn_coord_acceptance(e), ',' order by n)
      into v_acceptance from jsonb_array_elements(p -> 'acceptance') with ordinality as x(e, n);
    return spawn_coord_record(format('{"task":%s,"revision":%s,"mission":%s,"source":%s,"base":{"commit":%s,"snapshot":%s},'
        '"goal":%s,"non_goals":[%s],"leases":[%s],"invariants":[%s],"acceptance":[%s],'
        '"context":{"bundle":%s,"through_event":%s}%s%s}', spawn_coord_i64(p -> 'task', 'a contract''s task'),
        spawn_coord_int(p -> 'revision', 'a contract''s revision', 0, 4294967295),
        spawn_coord_i64(p -> 'mission', 'a contract''s mission'), spawn_coord_text(p -> 'source', 'a contract''s source', 200),
        spawn_coord_commit(p -> 'base' -> 'commit', 'a contract''s base commit'),
        spawn_coord_sha(p -> 'base' -> 'snapshot', 'a contract''s base snapshot'),
        spawn_coord_text(p -> 'goal', 'a contract''s goal', 4096), v_non_goals, v_leases, v_invariants, v_acceptance,
        spawn_coord_sha(p -> 'context' -> 'bundle', 'a contract''s bundle'),
        spawn_coord_i64(p -> 'context' -> 'through_event', 'a contract''s through_event'), v_split_from, v_intent));
end $$;

-- The canonical text of the decision `p` (`DecisionRecord`).
create or replace function spawn_coord_canonical_decision(p jsonb) returns text language plpgsql immutable as $$
declare
    v_about text;
    v_supersedes text;
    v_tag text;
begin
    perform spawn_coord_fields(p, 'a decision', array['about', 'text', 'supersedes']);
    v_tag := spawn_coord_tag(p -> 'about', 'a decision''s subject');
    if v_tag in ('mission', 'task') then
        perform spawn_coord_fields(p -> 'about', 'a decision''s subject', array['type', 'id']);
        v_about := format('{"type":"%s","id":%s}', v_tag, spawn_coord_i64(p -> 'about' -> 'id', 'a decision''s subject'));
    elsif v_tag = 'fleet' then
        perform spawn_coord_fields(p -> 'about', 'a decision''s subject', array['type']);
        v_about := '{"type":"fleet"}';
    else
        perform spawn_coord_refuse('a decision''s subject', 'a mission, a task or the fleet');
    end if;
    v_tag := spawn_coord_tag(p -> 'supersedes', 'what a decision supersedes');
    if v_tag = 'nothing' then
        perform spawn_coord_fields(p -> 'supersedes', 'what a decision supersedes', array['type']);
        v_supersedes := '{"type":"nothing"}';
    elsif v_tag = 'decision' then
        perform spawn_coord_fields(p -> 'supersedes', 'what a decision supersedes', array['type', 'digest']);
        v_supersedes := format('{"type":"decision","digest":%s}', spawn_coord_sha(p -> 'supersedes' -> 'digest',
                                               'a superseded decision'));
    else
        perform spawn_coord_refuse('what a decision supersedes', 'nothing or a decision');
    end if;
    return spawn_coord_record(format('{"about":%s,"text":%s,"supersedes":%s}', v_about,
                                     spawn_coord_text(p -> 'text', 'a decision''s text', 2048), v_supersedes));
end $$;

-- A blocker: a decision, leased paths, a task, or the environment.
create or replace function spawn_coord_blocker(p jsonb) returns text language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'a blocker');
begin
    if v_type in ('decision', 'environment') then
        perform spawn_coord_fields(p, 'a blocker', array['type', case v_type when 'decision' then 'question' else 'what' end]);
        return format('{"type":"%1$s","%2$s":%3$s}', v_type, case v_type when 'decision' then 'question' else 'what' end,
                      spawn_coord_text(p -> case v_type when 'decision' then 'question' else 'what' end,
                                       'a blocker''s text', 512));
    elsif v_type = 'lease' then
        perform spawn_coord_fields(p, 'a blocker', array['type', 'paths']);
        return format('{"type":"lease","paths":%s}', spawn_coord_paths(p -> 'paths', 'a blocker''s paths', true));
    elsif v_type = 'dependency' then
        perform spawn_coord_fields(p, 'a blocker', array['type', 'task']);
        return format('{"type":"dependency","task":%s}', spawn_coord_i64(p -> 'task', 'a blocker''s task'));
    end if;
    perform spawn_coord_refuse('a blocker', format('no blocker is %s', to_json(v_type)));
    return null;
end $$;

-- A list of blockers, in order (of at least one when `p_nonempty`).
create or replace function spawn_coord_blockers(p jsonb, p_what text, p_nonempty boolean)
returns text language plpgsql immutable as $$
declare
    v text;
begin
    perform spawn_coord_list(p, p_what, p_nonempty);
    select string_agg(spawn_coord_blocker(e), ',' order by n) into v from jsonb_array_elements(p) with ordinality as x(e, n);
    return '[' || coalesce(v, '') || ']';
end $$;

-- How a turn ended: done, blocked on its blockers, or failed.
create or replace function spawn_coord_outcome(p jsonb) returns text language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an outcome');
    v_failure text;
begin
    if v_type = 'done' then
        perform spawn_coord_fields(p, 'an outcome', array['type']);
        return '{"type":"done"}';
    elsif v_type = 'blocked' then
        perform spawn_coord_fields(p, 'an outcome', array['type', 'on']);
        return format('{"type":"blocked","on":%s}', spawn_coord_blockers(p -> 'on', 'what an outcome is blocked on', true));
    elsif v_type = 'failed' then
        perform spawn_coord_fields(p, 'an outcome', array['type', 'failure']);
        v_type := spawn_coord_tag(p -> 'failure', 'a failure');
        if v_type = 'budget' then
            perform spawn_coord_fields(p -> 'failure', 'a failure', array['type']);
            v_failure := '{"type":"budget"}';
        elsif v_type = 'infeasible' then
            perform spawn_coord_fields(p -> 'failure', 'a failure', array['type', 'why']);
            v_failure := format('{"type":"infeasible","why":%s}',
                                spawn_coord_text(p -> 'failure' -> 'why', 'a failure''s why', 1024));
        elsif v_type = 'engine' then
            perform spawn_coord_fields(p -> 'failure', 'a failure', array['type', 'error']);
            v_failure := format('{"type":"engine","error":%s}',
                                spawn_coord_text(p -> 'failure' -> 'error', 'a failure''s error', 512));
        else
            perform spawn_coord_refuse('a failure', format('no failure is %s', to_json(v_type)));
        end if;
        return format('{"type":"failed","failure":%s}', v_failure);
    end if;
    perform spawn_coord_refuse('an outcome', format('no outcome is %s', to_json(v_type)));
    return null;
end $$;

-- A sealed fact: a claim and its evidence (a blob, or a test or check run on a commit).
create or replace function spawn_coord_fact(p jsonb) returns text language plpgsql immutable as $$
declare
    v_type text;
    v_evidence text;
begin
    perform spawn_coord_fields(p, 'a fact', array['claim', 'evidence']);
    v_type := spawn_coord_tag(p -> 'evidence', 'a fact''s evidence');
    if v_type = 'blob' then
        perform spawn_coord_fields(p -> 'evidence', 'a fact''s evidence', array['type', 'path', 'blob']);
        v_evidence := format('{"type":"blob","path":%s,"blob":%s}',
            to_json(spawn_coord_path(p -> 'evidence' -> 'path', 'a fact''s evidence path')),
            spawn_coord_sha(p -> 'evidence' -> 'blob', 'a fact''s evidence blob'));
    elsif v_type in ('test', 'check') then
        perform spawn_coord_fields(p -> 'evidence', 'a fact''s evidence', array['type', 'name', 'commit', 'passed']);
        v_evidence := format('{"type":"%s","name":%s,"commit":%s,"passed":%s}', v_type,
            spawn_coord_text(p -> 'evidence' -> 'name', 'a fact''s evidence name', 200),
            spawn_coord_commit(p -> 'evidence' -> 'commit', 'a fact''s evidence commit'),
            spawn_coord_bool(p -> 'evidence' -> 'passed', 'a fact''s evidence result'));
    else
        perform spawn_coord_refuse('a fact''s evidence', format('no evidence is %s', to_json(v_type)));
    end if;
    return format('{"claim":%s,"evidence":%s}', spawn_coord_text(p -> 'claim', 'a fact''s claim', 300), v_evidence);
end $$;

-- A produced file and its blob digest.
create or replace function spawn_coord_artifact(p jsonb) returns text language plpgsql immutable as $$
begin
    perform spawn_coord_fields(p, 'an artifact', array['path', 'blob']);
    return format('{"path":%s,"blob":%s}', to_json(spawn_coord_path(p -> 'path', 'an artifact''s path')),
                  spawn_coord_sha(p -> 'blob', 'an artifact''s blob'));
end $$;

-- The canonical text of the sealed handoff `p` (`HandoffPacket`).
create or replace function spawn_coord_canonical_handoff(p jsonb) returns text language plpgsql immutable as $$
declare
    v_facts text;
    v_artifacts text;
begin
    perform spawn_coord_fields(p, 'a handoff', array['task', 'contract', 'commit', 'outcome', 'summary', 'facts', 'artifacts',
              'touched', 'open']);
    perform spawn_coord_list(p -> 'facts', 'a handoff''s facts', false);
    perform spawn_coord_list(p -> 'artifacts', 'a handoff''s artifacts', false);
    select string_agg(spawn_coord_fact(e), ',' order by n)
      into v_facts from jsonb_array_elements(p -> 'facts') with ordinality as x(e, n);
    select string_agg(spawn_coord_artifact(e), ',' order by n)
      into v_artifacts from jsonb_array_elements(p -> 'artifacts') with ordinality as x(e, n);
    return spawn_coord_record(format('{"task":%s,"contract":%s,"commit":%s,"outcome":%s,"summary":%s,"facts":[%s],'
        '"artifacts":[%s],"touched":%s,"open":%s}', spawn_coord_i64(p -> 'task', 'a handoff''s task'),
        spawn_coord_sha(p -> 'contract', 'a handoff''s contract'), spawn_coord_commit(p -> 'commit', 'a handoff''s commit'),
        spawn_coord_outcome(p -> 'outcome'), spawn_coord_text(p -> 'summary', 'a handoff''s summary', 2048),
        v_facts, v_artifacts, spawn_coord_paths(p -> 'touched', 'a handoff''s touched paths', false),
        spawn_coord_blockers(p -> 'open', 'what a handoff leaves open', false)));
end $$;
revoke execute on function spawn_coord_refuse(text, text), spawn_coord_fields(jsonb, text, text[]),
    spawn_coord_list(jsonb, text, boolean), spawn_coord_tag(jsonb, text),
    spawn_coord_text(jsonb, text, integer), spawn_coord_int(jsonb, text, numeric, numeric),
    spawn_coord_i64(jsonb, text), spawn_coord_bool(jsonb, text), spawn_coord_sha(jsonb, text),
    spawn_coord_commit(jsonb, text), spawn_coord_path(jsonb, text),
    spawn_coord_paths(jsonb, text, boolean), spawn_coord_lease(jsonb),
    spawn_coord_invariant(jsonb), spawn_coord_acceptance(jsonb), spawn_coord_intent(jsonb), spawn_coord_record(text),
    spawn_coord_canonical_contract(jsonb), spawn_coord_canonical_decision(jsonb),
    spawn_coord_blocker(jsonb), spawn_coord_blockers(jsonb, text, boolean),
    spawn_coord_outcome(jsonb), spawn_coord_fact(jsonb), spawn_coord_artifact(jsonb),
    spawn_coord_canonical_handoff(jsonb) from public;

-- The repository task `p_task`'s worker mounts, by the workspace router's rule (`AGENT_SOURCE`).
create or replace function spawn_coord_task_repo(p_task bigint) returns text language sql stable as $$
    select coalesce((select m.sources ->> 0
                       from mission_tasks k join mission_missions m on m.id = k.mission_id
                      where k.agent_id = t.agent_id and not exists (select 1 from spawn_events e
                                         where e.agent_id = t.agent_id and e.event_name = 'execution.started'
                                           and e.recorded_at_ms < coalesce(k.stolen_at_ms, k.created_at_ms))
                      order by coalesce(k.stolen_at_ms, k.created_at_ms), k.id limit 1), 'default')
      from mission_tasks t where t.id = p_task
$$;
revoke execute on function spawn_coord_task_repo(bigint) from public;

-- Record a task's contract (`task.contracted`). The wrapper enforces the
-- caller; `spawn_task_contract_as` is the same write for an owner-security
-- function already handling a trusted action (task reassign carries the
-- predecessor's contract onto the successor in one transaction).
create or replace function spawn_task_contract(p_contract text) returns bigint language plpgsql security definer as $$
begin
    if spawn_mission_caller() is null then
        raise exception '% may not write contracts', session_user using errcode = '42501';
    end if;
    return spawn_task_contract_as(p_contract);
end $$;

create or replace function spawn_task_contract_as(p_contract text) returns bigint language plpgsql security definer as $$
declare
    v_contract jsonb;
    v_digest text;
    v_task bigint;
    v_revision bigint;
    v_mission bigint;
    v_source text;
    v_lock_mission bigint;
    v_existing record;
    v_next integer;
    v_predecessor bigint;
    v_holders text;
    v_repo text;
    v_state text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    v_contract := spawn_coord_record_json(p_contract, 'contract');
    if spawn_coord_canonical_contract(v_contract) collate "C" <> p_contract collate "C" then
        raise exception 'a contract is its canonical spawn-context-v1 text: fields in order, sets sorted, no whitespace'
            using errcode = '22023';
    end if;
    v_digest := 'sha256:' || encode(sha256(convert_to(p_contract, 'UTF8')), 'hex');
    v_task := (v_contract ->> 'task')::bigint;
    v_revision := (v_contract ->> 'revision')::bigint;
    v_mission := (v_contract ->> 'mission')::bigint;
    v_source := v_contract ->> 'source';
    select mission_id into v_lock_mission from mission_tasks where id = v_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957402, spawn_coord_source_lock_key(v_source));
    if v_lock_mission is distinct from v_mission then
        raise exception 'task % is not a task of mission %', v_task, v_mission using errcode = '22023';
    end if;
    select c.digest, c.event into v_existing
      from coord_contracts c where c.task = v_task and c.revision = v_revision;
    if found then
        if v_existing.digest = v_digest then
            return v_existing.event;
        end if;
        raise exception 'task % already has contract revision % (%), not %',
            v_task, v_revision, v_existing.digest, v_digest using errcode = '23505';
    end if;
    if not spawn_coord_task_open(v_task) then
        raise exception 'task % is closed: it takes no contract', v_task using errcode = '22023';
    end if;
    -- A report waits for its gate under the contract it was sealed under (or under none, for prose).
    select k.state into v_state from mission_tasks k where k.id = v_task;
    if v_state not in ('assigned', 'delivered', 'revise') then
        raise exception 'task % is %: its contract changes only while it is assigned, delivered or sent back (revise); send it back first',
            v_task, v_state using errcode = '22023';
    end if;
    -- A task delivered to a node (AR-5C) works under the context pack it was sent with.
    if v_state = 'delivered' and spawn_task_is_remote_delivery(v_task) then
        raise exception 'task % is delivered to a remote node: it takes no new contract; send it back or wait for its return first',
            v_task using errcode = '22023';
    end if;
    v_next := coalesce((select max(c.revision) from coord_contracts c where c.task = v_task), 0) + 1;
    if v_revision <> v_next then
        raise exception 'task % takes contract revision %, not %', v_task, v_next, v_revision using errcode = '22023';
    end if;
    v_repo := spawn_coord_task_repo(v_task);
    if v_source is distinct from v_repo then
        raise exception 'task %''s worker mounts %, so its contract''s source is that, not %',
            v_task, v_repo, v_source using errcode = '22023';
    end if;
    v_predecessor := spawn_coord_handover_predecessor(v_task);
    select array_to_string(array_agg(distinct h.task order by h.task), ', ') into v_holders
      from jsonb_array_elements(v_contract -> 'leases') as l(lease)
     cross join lateral jsonb_each(l.lease -> 'path') as p(kind, root)
      join coord_leases h on h.source = v_source and h.task <> v_task and h.task is distinct from v_predecessor
       and spawn_coord_leases_conflict(p.kind, p.root #>> '{}', l.lease ->> 'mode', h.kind, h.path, h.mode);
    if v_holders is not null then
        raise exception 'the leases of task % collide with those task % holds on %',
            v_task, v_holders, v_source using errcode = '23P01';
    end if;
    return spawn_control_record_keyed(jsonb_build_object('type', 'task.contracted', 'id', v_task, 'revision', v_revision,
        'digest', v_digest, 'contract', v_contract), format('contract-%s-%s', v_task, v_revision));
end $$;

-- Record a decision of the supervisor or the owner (`decision.recorded`).
create or replace function spawn_decision_record(p_decision text) returns bigint language plpgsql security definer as $$
declare
    v_decision jsonb;
    v_digest text;
    v_about text;
    v_about_id bigint;
    v_supersedes text;
    v_existing bigint;
    v_superseded_by text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is null then
        raise exception '% may not record decisions', session_user using errcode = '42501';
    end if;
    v_decision := spawn_coord_record_json(p_decision, 'decision');
    if spawn_coord_canonical_decision(v_decision) collate "C" <> p_decision collate "C" then
        raise exception 'a decision is its canonical spawn-context-v1 text: fields in order, no whitespace'
            using errcode = '22023';
    end if;
    v_digest := 'sha256:' || encode(sha256(convert_to(p_decision, 'UTF8')), 'hex');
    v_about := v_decision -> 'about' ->> 'type';
    v_about_id := (v_decision -> 'about' ->> 'id')::bigint;
    v_supersedes := v_decision -> 'supersedes' ->> 'digest';
    if (v_about = 'mission' and not exists (select 1 from mission_missions where id = v_about_id))
       or (v_about = 'task' and not exists (select 1 from mission_tasks where id = v_about_id)) then
        raise exception 'no % %', v_about, v_about_id using errcode = '22023';
    end if;
    select event into v_existing from coord_decisions where digest = v_digest;
    if found then
        return v_existing;
    end if;
    if v_supersedes is not null then
        select superseded_by into v_superseded_by from coord_decisions where digest = v_supersedes;
        if not found then
            raise exception 'decision % supersedes %, which is not recorded', v_digest, v_supersedes using errcode = '22023';
        end if;
        if v_superseded_by is not null then
            raise exception 'decision % was already superseded by %', v_supersedes, v_superseded_by using errcode = '23505';
        end if;
    end if;
    return spawn_control_record_keyed(jsonb_build_object(
        'type', 'decision.recorded', 'digest', v_digest, 'decision', v_decision), 'decision-' || v_digest);
end $$;

-- Record a drift under an open task (`task.drifted`, a `coord::DriftRecord` whose `task` is the record's `id`).
create or replace function spawn_task_drifted(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_task bigint;
    v_lock_mission bigint;
    v_digest text;
    v_revision integer;
    v_cause jsonb := p_record -> 'cause';
    v_event bigint;
    v_caused jsonb;
    v_key text;
    v_sibling mission_tasks;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record drifts', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is distinct from 'task.drifted' or jsonb_typeof(p_record -> 'id') is distinct from 'number'
       or jsonb_typeof(v_cause -> 'event') is distinct from 'number' or p_record -> 'action' ->> 'type' is null
       or p_record -> 'action' ->> 'type' not in ('refresh_facts', 'rebase', 'replan') then
        raise exception 'task.drifted names its task, its cause''s event and its action: %', p_record using errcode = '22023';
    end if;
    v_task := (p_record ->> 'id')::bigint;
    v_event := (v_cause ->> 'event')::bigint;
    select mission_id into v_lock_mission from mission_tasks where id = v_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if not spawn_coord_task_open(v_task) then
        raise exception 'task % is closed: nothing drifts under it', v_task using errcode = '22023';
    end if;
    -- The latest revision, or one it only extends with shared leases.
    select c.digest, c.revision into v_digest, v_revision from coord_contracts c
     where c.task = v_task order by c.revision desc limit 1;
    if v_digest is null or (p_record ->> 'contract' = any(spawn_coord_held_digests(v_task, v_revision))) is not true then
        raise exception 'task %''s drift names contract %, not its latest (%) nor one the latest only extends with shared leases',
            v_task, p_record ->> 'contract', coalesce(v_digest, 'none') using errcode = '22023';
    end if;
    if v_cause ->> 'type' = 'main_moved' then
        select e.kind -> 'detail' -> 'record' into v_caused from spawn_events e
         where e.id = v_event and e.session_id = 'session_control' and e.event_name = 'control.recorded';
        if v_caused ->> 'type' is null or v_caused ->> 'type' not in ('task.landed', 'source.moved')
           or v_caused ->> 'from' is distinct from v_cause ->> 'from'
           or v_caused ->> 'to' is distinct from v_cause ->> 'to' then
            raise exception 'task %''s drift names event %, which records no move of main from % to %',
                v_task, v_event, v_cause ->> 'from', v_cause ->> 'to' using errcode = '22023';
        end if;
        v_key := format('drift-%s-main-%s', v_task, v_cause ->> 'to');
    elsif v_cause ->> 'type' = 'sibling_touched' then
        select * into v_sibling from mission_tasks
         where id = spawn_record_id(v_cause ->> 'task');
        if not found or v_sibling.id = v_task or not exists (
               select 1 from spawn_events e
                where e.id = v_event and e.session_id = v_sibling.session_id and e.event_name = 'artifact.committed'
                  and e.kind -> 'detail' -> 'artifact' ->> 'commit' = v_cause ->> 'commit') then
            raise exception 'task %''s drift names event %, which is no checkpoint % of task %',
                v_task, v_event, v_cause ->> 'commit', v_cause ->> 'task' using errcode = '22023';
        end if;
        v_key := format('drift-%s-sib-%s', v_task, v_event);
    else
        raise exception 'a drift''s cause is main_moved or sibling_touched, not %', v_cause ->> 'type' using errcode = '22023';
    end if;
    return spawn_control_record_keyed(p_record, v_key);
end $$;

-- Whether a report of `p_task` whose content has digest `p_digest` was already found unfinished for the task's current revision.
create or replace function spawn_task_report_unfinished_recorded(p_task bigint, p_digest text)
returns boolean language sql stable security definer as $$
    select exists (
        select 1
          from spawn_events e
          join mission_tasks k on k.id = p_task
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.report_unfinished'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text and e.kind -> 'detail' -> 'record' ->> 'digest' = p_digest
           and (e.kind -> 'detail' -> 'record' ->> 'revision')::integer = k.revisions)
$$;

-- Record that a delivered task's report was read and not taken: it is still a draft (crates/spawn-cli/src/deliver/unfinished.rs).
create or replace function spawn_task_report_unfinished(p_task bigint, p_digest text, p_markers jsonb, p_note text,
                                                        p_command bigint)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record reports', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_tasks where id = p_task and state = 'delivered')
       or spawn_task_report_unfinished_recorded(p_task, p_digest) then
        return false;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'task.report_unfinished', 'id', p_task,
        'revision', (select revisions from mission_tasks where id = p_task),
        'digest', p_digest, 'markers', p_markers, 'note', p_note, 'command_id', p_command));
    return true;
end $$;

-- The dispatcher's fork of an assigned objective task's workspace from its predecessor's work failed.
create or replace function spawn_task_fork_failed(p_task bigint, p_from bigint, p_commit text, p_error text)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_first bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record forks', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_tasks where id = p_task and state = 'assigned') then
        return null;
    end if;
    select min(e.recorded_at_ms) into v_first
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.fork_failed';
    if v_first is null then
        perform spawn_control_record(jsonb_build_object(
            'type', 'task.fork_failed', 'id', p_task, 'from', p_from, 'commit', p_commit, 'error', p_error));
        return 0;
    end if;
    return spawn_now_ms() - v_first;
end $$;

-- Review a report: accept, or send it back with a note.
drop function if exists spawn_task_review(bigint, boolean, text);
drop function if exists spawn_task_review(bigint, boolean, text, integer);
create or replace function spawn_task_review(p_task bigint, p_accept boolean, p_note text, p_revision integer default null,
                                             p_by text default null, p_handoff_digest text default null,
                                             p_attestation_signature text default null)
returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_revision integer;
    v_state text;
    v_reported_digest text;
    v_record jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not review tasks', session_user using errcode = '42501';
    end if;
    if not p_accept and coalesce(trim(p_note), '') = '' then
        raise exception 'sending a task back needs a note';
    end if;
    -- A task that is not `reported` is refused naming its state.
    select state, revisions into v_state, v_revision from mission_tasks where id = p_task;
    if v_state is null then
        raise exception 'task % does not exist: it has no report to review', p_task;
    end if;
    if v_state <> 'reported' then
        raise exception 'task % is %: it has no report to review', p_task,
                        case v_state when 'revise' then 'sent back for revision'
                                     else v_state end;
    end if;
    if p_revision is not null and p_revision <> v_revision then
        raise exception 'task % is at revision %, not %: read its report again', p_task, v_revision, p_revision;
    end if;
    if exists (select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
                where k.id = p_task and m.gate is not null and m.accept = 'gate') then
        raise exception 'task % belongs to a mission its gate alone accepts: it is not reviewed', p_task;
    end if;
    if coalesce(trim(p_handoff_digest), '') <> '' then
        select e.kind -> 'detail' -> 'record' ->> 'handoff_digest' into v_reported_digest
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text order by e.session_seq desc limit 1;
        if v_reported_digest is distinct from trim(p_handoff_digest) then
            raise exception 'task % latest handoff digest % does not match review %',
                            p_task, coalesce(v_reported_digest, '<none>'), trim(p_handoff_digest);
        end if;
    end if;
    if p_accept and exists (select 1 from coord_contracts where task = p_task) then
        if coalesce(trim(p_by), '') = '' or coalesce(trim(p_handoff_digest), '') = ''
           or coalesce(trim(p_attestation_signature), '') = '' then
            raise exception 'contracted task % cannot be accepted without reviewer identity, handoff digest, and attestation signature',
                            p_task;
        end if;
        if not exists (
            select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
             where k.id = p_task and m.gate is not null) and exists (
            select 1
              from (select contract from coord_contracts where task = p_task order by revision desc limit 1) c,
                   jsonb_array_elements(c.contract -> 'acceptance') elem
             where elem ->> 'type' <> 'review') then
            raise exception 'contracted task % requires machine gate acceptance and cannot be accepted without a mission gate',
                            p_task;
        end if;
    end if;
    -- A closed mission, or a retired resident, takes no new work.
    if not spawn_task_may_move(p_task, case when p_accept then 'accepted' else 'revise' end) then
        raise exception 'task % belongs to a closed mission or a retired resident: it may not %',
                        p_task, case when p_accept then 'be accepted' else 'be sent back' end;
    end if;
    v_record := jsonb_build_object('type', 'task.reviewed', 'id', p_task, 'accepted', p_accept, 'note', p_note,
        'revision', v_revision);
    if coalesce(trim(p_by), '') <> '' then
        v_record := v_record || jsonb_build_object('by', trim(p_by));
    end if;
    if coalesce(trim(p_handoff_digest), '') <> '' then
        v_record := v_record || jsonb_build_object('handoff_digest', trim(p_handoff_digest));
    end if;
    if coalesce(trim(p_attestation_signature), '') <> '' then
        v_record := v_record || jsonb_build_object('attestation_signature', trim(p_attestation_signature));
    end if;
    perform spawn_control_record(v_record);
end $$;

-- A grading record's grade: its rank when it is a wire name (`l1` to `l3`), else null.
create or replace function spawn_grade_wire(p_grade jsonb) returns smallint language sql immutable as $$
    select case when jsonb_typeof(p_grade) = 'string'
                then case p_grade #>> '{}' when 'l1' then 1 when 'l2' then 2 when 'l3' then 3 end
           end::smallint
$$;
revoke execute on function spawn_grade_wire(jsonb) from public;

-- Agent grading's rework step-up (docs/agent-grading.md).
create or replace function spawn_task_reroute(p_task bigint, p_preset text, p_revision integer, p_routed_difficulty integer)
returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks%rowtype;
    v_preset grading_presets%rowtype;
    v_needed integer;
    v_record jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not reroute tasks', session_user using errcode = '42501';
    end if;
    select * into v_task from mission_tasks where id = p_task;
    if v_task.id is null then
        raise exception 'task % does not exist: there is nothing to reroute', p_task;
    end if;
    if v_task.state <> 'revise' then
        raise exception 'task % is %, not sent back: only a task sent back is rerouted', p_task, v_task.state;
    end if;
    if v_task.revisions is distinct from p_revision then
        raise exception 'task % is at revision %, not %: route it again', p_task, v_task.revisions, p_revision;
    end if;
    if v_task.preset_id is null then
        raise exception 'task % was assigned without the grading catalog: it is not rerouted', p_task;
    end if;
    -- `TaskDifficulty::for_rework`, the same thresholds.
    v_needed := case when v_task.difficulty = 1 and v_task.quality_rejections >= 3 then 3
                     when v_task.difficulty = 1 and v_task.quality_rejections >= 1 then 2
                     when v_task.difficulty = 2 and v_task.quality_rejections >= 2 then 3
                     else v_task.difficulty end;
    if p_routed_difficulty is distinct from v_needed then
        raise exception 'task % of difficulty l% after % quality rejections is routed at l%, not %',
            p_task, v_task.difficulty, v_task.quality_rejections, v_needed, coalesce('l' || p_routed_difficulty, 'nothing');
    end if;
    if p_preset is not distinct from v_task.preset_id then
        raise exception 'task % runs on preset % already: a reroute names another', p_task, p_preset;
    end if;
    select * into v_preset from grading_presets where preset_id = p_preset;
    if v_preset.preset_id is null then
        raise exception 'preset % is not in the grading catalog', p_preset;
    end if;
    if v_preset.state not in ('active', 'demoted') then
        raise exception 'preset % is %: only an active or demoted preset is routed', p_preset, v_preset.state;
    end if;
    if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_routed_difficulty then
        raise exception 'preset % is graded below the l% task % is routed at', p_preset, p_routed_difficulty, p_task;
    end if;
    v_record := jsonb_build_object('type', 'task.rerouted', 'id', p_task, 'preset_id', p_preset,
        'model', v_preset.model_profile, 'from_preset_id', v_task.preset_id,
        'revision', p_revision, 'routed_difficulty', 'l' || p_routed_difficulty,
        -- The preset's engine and model label, so the task's next delivery starts on them rather than its old preset's.
        'engine', v_preset.engine_label, 'model_label', v_preset.model_label)
        -- Phase 2: the preset's named execution profile, when it has one.
        || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end;
    perform spawn_control_record(v_record);
    return v_record;
end $$;

-- The grading catalog's log.
create or replace function spawn_grading_apply(p_record jsonb, p_at bigint, p_event bigint) returns void language plpgsql as $$
declare
    v_id text := p_record ->> 'preset_id';
begin
    perform spawn_lock_migrate_shared();
    case p_record ->> 'type'
    when 'preset.registered' then
        insert into grading_presets (preset_id, engine_label, model_label, model_profile,
                                     cost_rank, state, window_start_ms, created_at_ms,
                                     updated_at_ms, last_event, execution_profile)
        values (v_id, p_record ->> 'engine_label', p_record ->> 'model_label',
                p_record ->> 'model_profile', (p_record ->> 'cost_rank')::integer,
                'unexamined', p_at, p_at, p_at, p_event, p_record ->> 'execution_profile');
    when 'preset.onboarded' then
        update grading_presets set onboarded_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               calibrated_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    when 'preset.regraded' then
        update grading_presets set calibrated_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    when 'preset.grade_locked' then
        update grading_presets set locked_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    when 'preset.state_changed' then
        -- A preset enabled again starts its calibration window afresh; preserve any unexpired cooldown across state toggles.
        update grading_presets set state = p_record ->> 'to_state',
               cooling_until_ms = case when cooling_until_ms > p_at then cooling_until_ms end,
               window_start_ms = case when p_record ->> 'to_state' = 'disabled' then window_start_ms else p_at end,
               updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    when 'preset.cooling' then
        -- A runtime cooldown (spawn_grading_cool): routing skips the preset until then; a null ends it,
        -- and non-null writes are monotonic against any unexpired cooldown so a short backoff cannot truncate a longer one.
        update grading_presets set cooling_until_ms = case
                   when p_record ->> 'cooling_until_ms' is null then null
                   else greatest(case when cooling_until_ms > p_at then cooling_until_ms end,
                                 (p_record ->> 'cooling_until_ms')::bigint) end,
               updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    when 'preset.urgency_changed' then
        -- Urgency restriction keeps calibration window and active cooldown intact.
        update grading_presets set async_only = (p_record ->> 'to_async_only')::boolean,
               updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    else
        raise exception 'unknown grading record %', p_record ->> 'type';
    end case;
end $$;

-- Check one grading record against the catalog and append it (owner only: the people and scripts that run `spawn grade`).
create or replace function spawn_grading_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
    v_id text := p_record ->> 'preset_id';
    v_preset grading_presets%rowtype;
    v_keys text[];
    v_from smallint;
    v_to smallint;
    v_state text;
    v_event bigint;
    v_at bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record grading', session_user using errcode = '42501';
    end if;
    v_keys := case v_type
        when 'preset.registered' then
            array['type', 'preset_id', 'engine_label', 'model_label', 'model_profile', 'cost_rank']
        when 'preset.onboarded' then
            array['type', 'preset_id', 'from_state', 'to_state', 'to_grade', 'passed', 'total', 'failed_cases', 'suite']
        when 'preset.regraded' then
            array['type', 'preset_id', 'decision', 'from_grade', 'to_grade', 'from_state', 'to_state', 'first_pass', 'total']
        when 'preset.grade_locked' then
            array['type', 'preset_id', 'from_grade', 'to_grade', 'from_state', 'to_state']
        when 'preset.state_changed' then array['type', 'preset_id', 'from_state', 'to_state']
        when 'preset.urgency_changed' then array['type', 'preset_id', 'from_async_only', 'to_async_only']
        end;
    if v_keys is null then
        raise exception 'not a grading record: %', v_type;
    end if;
    -- Phase 2: a registration may name its execution profile.
    if v_type = 'preset.registered' and p_record ? 'execution_profile' then
        v_keys := array_append(v_keys, 'execution_profile');
    end if;
    if exists (select 1 from jsonb_object_keys(p_record) k where k <> all(v_keys))
       or exists (select 1 from unnest(v_keys) k where not p_record ? k) then
        raise exception 'a % record has %, and nothing else', v_type, array_to_string(v_keys, ', ');
    end if;
    if jsonb_typeof(p_record -> 'preset_id') is distinct from 'string' or v_id !~ '^[a-z0-9][a-z0-9_-]{0,63}$' then
        raise exception 'a preset id is [a-z0-9][a-z0-9_-]{0,63}, not %', p_record -> 'preset_id';
    end if;
    select * into v_preset from grading_presets where preset_id = v_id;
    if v_type = 'preset.registered' then
        if v_preset.preset_id is not null then
            raise exception 'preset % is already in the grading catalog', v_id;
        end if;
        if exists (select 1 from unnest(array['engine_label', 'model_label']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'string'
                       or char_length(p_record ->> f) not between 1 and 200 or p_record ->> f ~ '^[[:space:]]*$') then
            raise exception 'a preset''s engine and model labels are 1 to 200 characters, not blank';
        end if;
        if p_record ->> 'model_profile' is null or p_record ->> 'model_profile' not in ('default', 'cheap') then
            raise exception 'a preset runs on the default or cheap model profile, not %', p_record -> 'model_profile';
        end if;
        if p_record ? 'execution_profile' and (jsonb_typeof(p_record -> 'execution_profile') is distinct from 'string'
                or p_record ->> 'execution_profile' !~ '^[a-z0-9][a-z0-9_-]{0,63}$'
                or p_record ->> 'execution_profile' in ('default', 'cheap')) then
            raise exception 'a preset''s execution profile is a name [a-z0-9][a-z0-9_-]{0,63} other than default and cheap (those are model_profile), not %',
                p_record -> 'execution_profile';
        end if;
        if (case when jsonb_typeof(p_record -> 'cost_rank') = 'number' then (p_record ->> 'cost_rank')::numeric
                          <> trunc((p_record ->> 'cost_rank')::numeric)
                      or (p_record ->> 'cost_rank')::numeric not between 0 and 1000000
                 else true end) then
            raise exception 'a preset''s cost rank is a whole number from 0 to 1000000, not %', p_record -> 'cost_rank';
        end if;
    else
        if v_preset.preset_id is null then
            raise exception 'preset % is not in the grading catalog', v_id;
        end if;
        if v_type <> 'preset.urgency_changed' and p_record ->> 'from_state' is distinct from v_preset.state then
            raise exception 'preset % is %, not %', v_id, v_preset.state, p_record -> 'from_state';
        end if;
        case v_type
        when 'preset.onboarded' then
            if not (jsonb_typeof(p_record -> 'to_grade') = 'null' or spawn_grade_wire(p_record -> 'to_grade') is not null) then
                raise exception 'an onboarding grade is l1, l2, l3 or null, not %', p_record -> 'to_grade';
            end if;
            -- A person's disable stands until a person enables it.
            if v_preset.state = 'disabled' and coalesce(v_preset.onboarded_grade, v_preset.calibrated_grade,
                            v_preset.locked_grade) is not null then
                raise exception 'preset % is disabled: enable it (spawn grade enable %) before onboarding it again', v_id, v_id;
            end if;
            v_state := case when p_record ->> 'to_grade' is null then 'disabled' else 'active' end;
            if p_record ->> 'to_state' is distinct from v_state then
                raise exception 'an onboarding with grade % leaves the preset %, not %',
                    coalesce(p_record ->> 'to_grade', 'none'), v_state, p_record -> 'to_state';
            end if;
            if jsonb_typeof(p_record -> 'passed') is distinct from 'number'
               or jsonb_typeof(p_record -> 'total') is distinct from 'number'
               or jsonb_typeof(p_record -> 'failed_cases') is distinct from 'array'
               or jsonb_typeof(p_record -> 'suite') is distinct from 'string' then
                raise exception 'an onboarding names passed and total (numbers), failed_cases (a list) and suite';
            end if;
        when 'preset.regraded' then
            v_from := spawn_grade_wire(p_record -> 'from_grade');
            v_to := spawn_grade_wire(p_record -> 'to_grade');
            if v_preset.locked_grade is not null then
                raise exception 'preset % has a locked grade: calibration leaves it alone', v_id;
            end if;
            if v_preset.state not in ('active', 'demoted') then
                raise exception 'preset % is %: calibration grades only a routed preset', v_id, v_preset.state;
            end if;
            if v_from is null or v_from is distinct from v_preset.calibrated_grade then
                raise exception 'preset % is graded l%, not %', v_id, v_preset.calibrated_grade, p_record -> 'from_grade';
            end if;
            if not coalesce(case p_record ->> 'decision'
                   when 'demote' then v_to = v_from - 1 and p_record ->> 'to_state' = 'demoted'
                   when 'restore' then v_to = v_from + 1 and v_to <= v_preset.onboarded_grade and p_record ->> 'to_state'
                                           = case when v_to = v_preset.onboarded_grade then 'active' else 'demoted' end
                   when 'disable' then v_from = 1 and v_to = 1 and p_record ->> 'to_state' = 'disabled'
                   else false end, false) then
                raise exception 'a calibration of preset % from % to % as % is not one step it takes',
                    v_id, p_record -> 'from_grade', p_record -> 'to_grade', p_record -> 'to_state';
            end if;
            if jsonb_typeof(p_record -> 'first_pass') is distinct from 'number'
               or jsonb_typeof(p_record -> 'total') is distinct from 'number' then
                raise exception 'a calibration names first_pass and total, numbers';
            end if;
        when 'preset.grade_locked' then
            if not (jsonb_typeof(p_record -> 'to_grade') = 'null' or spawn_grade_wire(p_record -> 'to_grade') is not null) then
                raise exception 'a locked grade is l1, l2, l3 or null, not %', p_record -> 'to_grade';
            end if;
            if spawn_grade_wire(p_record -> 'from_grade') is distinct from v_preset.locked_grade
               or (jsonb_typeof(p_record -> 'from_grade') <> 'null' and spawn_grade_wire(p_record -> 'from_grade') is null) then
                raise exception 'preset % has locked grade %, not %', v_id,
                    coalesce('l' || v_preset.locked_grade, 'none'), p_record -> 'from_grade';
            end if;
            v_to := spawn_grade_wire(p_record -> 'to_grade');
            if v_to is not distinct from v_preset.locked_grade then
                raise exception 'preset % has locked grade % already', v_id, coalesce('l' || v_preset.locked_grade, 'none');
            end if;
            -- Unlocking the only grade of a routed preset leaves it ungraded: unexamined again, never routed on nothing.
            v_state := case when v_to is null and v_preset.calibrated_grade is null and v_preset.state in ('active', 'demoted')
                            then 'unexamined' else v_preset.state end;
            if p_record ->> 'to_state' is distinct from v_state then
                raise exception 'preset % with locked grade % is %, not %', v_id,
                    coalesce(p_record ->> 'to_grade', 'none'), v_state, p_record -> 'to_state';
            end if;
        when 'preset.state_changed' then
            if p_record ->> 'to_state' = p_record ->> 'from_state' then
                raise exception 'preset % is % already', v_id, v_preset.state;
            end if;
            if p_record ->> 'to_state' = 'disabled' then
                null;
            elsif coalesce(v_preset.locked_grade, v_preset.calibrated_grade) is null then
                raise exception 'preset % has no grade: onboard it or lock its grade before enabling it', v_id;
            else
                v_state := case when v_preset.calibrated_grade is null or v_preset.calibrated_grade = v_preset.onboarded_grade
                                then 'active' else 'demoted' end;
                if p_record ->> 'to_state' is distinct from v_state then
                    raise exception 'preset % enabled is %, not %', v_id, v_state, p_record -> 'to_state';
                end if;
            end if;
        when 'preset.urgency_changed' then
            if jsonb_typeof(p_record -> 'from_async_only') is distinct from 'boolean'
               or jsonb_typeof(p_record -> 'to_async_only') is distinct from 'boolean' then
                raise exception 'preset urgency flags must be booleans';
            end if;
            if (p_record ->> 'from_async_only')::boolean is distinct from v_preset.async_only then
                raise exception 'preset % async_only is %, not %', v_id, v_preset.async_only, p_record -> 'from_async_only';
            end if;
            if (p_record ->> 'to_async_only')::boolean = v_preset.async_only then
                raise exception 'preset % is % already', v_id,
                    case when v_preset.async_only then 'async-only' else 'any' end;
            end if;
        end case;
    end if;
    select a.out_id, a.out_at into v_event, v_at
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', null,
                                jsonb_build_object('name', 'grading.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    perform spawn_grading_apply(p_record, v_at, v_event);
    return v_event;
end $$;

-- Cool preset `p_preset` until `p_cooling_until_ms` (null.
create or replace function spawn_grading_cool(p_preset text, p_cooling_until_ms bigint, p_reason text
) returns bigint language plpgsql security definer as $$
declare
    v_event bigint;
    v_at bigint;
    v_record jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is null then
        raise exception '% may not cool grading presets', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from grading_presets where preset_id = p_preset) then
        raise exception 'preset % is not in the grading catalog', coalesce(p_preset, 'null');
    end if;
    v_record := jsonb_build_object('type', 'preset.cooling', 'preset_id', p_preset, 'cooling_until_ms', p_cooling_until_ms,
        'reason', nullif(btrim(coalesce(p_reason, '')), ''));
    select a.out_id, a.out_at into v_event, v_at
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', null,
                                jsonb_build_object('name', 'grading.recorded',
                                                   'detail', jsonb_build_object('record', v_record))) a;
    perform spawn_grading_apply(v_record, v_at, v_event);
    return v_event;
end $$;

-- The runtime's quota fallback for a routed task (agent_jobs' collection).
create or replace function spawn_task_degrade(
    p_task bigint, p_preset text, p_from_preset text, p_cooling_until_ms bigint, p_reason text
) returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks%rowtype;
    v_preset grading_presets%rowtype;
    v_needed integer;
    v_record jsonb;
    v_restart jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not degrade tasks', session_user using errcode = '42501';
    end if;
    select * into v_task from mission_tasks where id = p_task;
    if v_task.id is null then
        raise exception 'task % does not exist: there is nothing to degrade', p_task;
    end if;
    if v_task.state <> 'delivered' then
        raise exception 'task % is %, not delivered: only a delivered task degrades onto another preset', p_task, v_task.state;
    end if;
    if v_task.preset_id is null or v_task.preset_id is distinct from p_from_preset then
        raise exception 'task % runs on preset %, not %: it is not degraded', p_task,
            coalesce(v_task.preset_id, 'none'), coalesce(p_from_preset, 'none');
    end if;
    if p_preset is not distinct from p_from_preset then
        raise exception 'task % runs on preset % already: a degradation names another', p_task, p_preset;
    end if;
    select * into v_preset from grading_presets where preset_id = p_preset;
    if v_preset.preset_id is null then
        raise exception 'preset % is not in the grading catalog', p_preset;
    end if;
    if v_preset.state not in ('active', 'demoted') then
        raise exception 'preset % is %: only an active or demoted preset is routed', p_preset, v_preset.state;
    end if;
    -- `TaskDifficulty::for_rework`, the same thresholds as spawn_task_reroute.
    v_needed := case when v_task.difficulty = 1 and v_task.quality_rejections >= 3 then 3
                     when v_task.difficulty = 1 and v_task.quality_rejections >= 1 then 2
                     when v_task.difficulty = 2 and v_task.quality_rejections >= 2 then 3
                     else v_task.difficulty end;
    if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < v_needed then
        raise exception 'preset % is graded below the l% task % is routed at', p_preset, v_needed, p_task;
    end if;
    perform spawn_grading_cool(p_from_preset, p_cooling_until_ms, p_reason);
    v_record := jsonb_build_object('type', 'task.rerouted', 'id', p_task, 'preset_id', p_preset,
        'model', v_preset.model_profile, 'from_preset_id', v_task.preset_id,
        'revision', v_task.revisions, 'routed_difficulty', 'l' || v_needed,
        'engine', v_preset.engine_label, 'model_label', v_preset.model_label,
        'reason', nullif(btrim(coalesce(p_reason, '')), '')) || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end;
    perform spawn_control_record(v_record);
    v_restart := spawn_task_restart_as(p_task, p_reason, spawn_task_cancel_by());
    return v_record || jsonb_build_object('reset', v_restart);
end $$;

-- Rebuild the grading catalog from its log. Idempotent: it starts from an empty table every time.
create or replace function spawn_grading_refold() returns void language plpgsql as $$
declare
    v_event record;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    delete from grading_presets;
    for v_event in
        select e.id, e.kind -> 'detail' -> 'record' as record, e.recorded_at_ms
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'grading.recorded' order by e.session_seq
    loop
        perform spawn_grading_apply(v_event.record, v_event.recorded_at_ms, v_event.id);
    end loop;
end $$;

create or replace function spawn_task_cancel(p_task bigint) returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not cancel tasks', session_user using errcode = '42501';
    end if;
    if not exists (
        select 1
          from mission_tasks k
          join mission_missions m on m.id = k.mission_id
         where k.id = p_task and (k.state in ('assigned', 'delivered', 'reported', 'revise')
               or (k.state = 'accepted' and m.gate is not null)
               -- An accepted task with a contract on an open ungated mission would take its leases back with a restored gate.
               or (k.state = 'accepted' and m.gate is null and m.state in ('open', 'active')
                   and exists (select 1 from coord_contracts c where c.task = k.id)))) then
        raise exception 'task % is already closed', p_task;
    end if;
    if exists (select 1 from spawn_remote_return_locks where task_id = p_task) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            p_task using errcode = '55000';
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', p_task, 'by', spawn_task_cancel_by()));
end $$;

-- Owner-only cancellation for a task already in `landing` (e.g.
create or replace function spawn_task_abort_landing(p_task bigint, p_reason text default null)
returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not abort landing tasks', session_user using errcode = '42501';
    end if;
    if not pg_try_advisory_xact_lock(1399957337) then
        raise exception 'task % landing push is in flight; retry after landing hold clears', p_task using errcode = '55P03';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if not exists (
        select 1 from mission_tasks where id = p_task and state = 'landing') then
        raise exception 'task % is not landing', p_task;
    end if;
    if exists (select 1 from spawn_remote_return_locks where task_id = p_task) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            p_task using errcode = '55000';
    end if;
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object('type', 'task.cancelled', 'id', p_task,
        'by', spawn_task_cancel_by(), 'from_landing', true, 'reason', nullif(btrim(coalesce(p_reason, '')), ''))));
end $$;

-- The dispatcher's re-issue, owner only (docs/fleet-architecture.md §3, "Deliveries").
create or replace function spawn_task_reissue(p_task bigint, p_attempts jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_old mission_tasks%rowtype;
    v_id bigint;
    v_agent text;
    v_session text;
    v_label text;
    v_contract jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not re-issue tasks', session_user using errcode = '42501';
    end if;
    select * into v_old from mission_tasks where id = p_task;
    if v_old.id is null then
        raise exception 'task % does not exist', p_task;
    end if;
    if v_old.state <> 'assigned' or v_old.revisions <> 0 then
        raise exception 'task % is %, not waiting for its first delivery: it is not re-issued', p_task, v_old.state;
    end if;
    if v_old.reissue_of is not null then
        raise exception 'task % re-issues task % already: it is not re-issued again', p_task, v_old.reissue_of;
    end if;
    if jsonb_typeof(p_attempts) is distinct from 'array' or jsonb_array_length(p_attempts) = 0 then
        raise exception 'the re-issue of task % names no attempts of its delivery', p_task;
    end if;
    if not spawn_task_may_reassign(p_task) then
        raise exception 'task % may not be assigned again (its mission or worker is closed)', p_task;
    end if;
    v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    if v_old.kind = 'ephemeral' then
        v_label := coalesce(substring(v_old.agent_id from '^agent_worker_(.+)_[0-9]+$'), 'task');
        v_agent := format('agent_worker_%s_%s', v_label, v_id);
        v_session := format('session_worker_%s_%s', v_label, v_id);
    else
        v_agent := v_old.agent_id;
        v_session := v_old.session_id;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.cancelled', 'id', p_task, 'by', 'spawn-dispatch', 'reissued_as', v_id, 'attempts', p_attempts));
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', v_old.mission_id,
        'kind', v_old.kind, 'agent_id', v_agent, 'session_id', v_session,
        'brief', v_old.brief, 'model', v_old.model, 'created_by', v_old.created_by,
        'objective', v_old.objective, 'scenario', v_old.scenario, 'reissue_of', p_task,
        'continues', v_old.continues, 'engine', v_old.engine, 'model_label', v_old.model_label,
        'pinned', case when v_old.pinned then true end,
        'difficulty', case when v_old.difficulty <> 2 then 'l' || v_old.difficulty end, 'preset_id', v_old.preset_id,
        'first_preset_id', nullif(v_old.first_preset_id, v_old.preset_id),
        'quality_rejections', nullif(v_old.quality_rejections, 0), 'placement', v_old.placement)));
    -- Carry the predecessor's sealed contract onto the re-issued successor as its own
    -- revision-1 record (RSI task #1823), exactly as a reassign does: the cancellation
    -- fold just released the predecessor's leases, so the copied leases cannot collide.
    -- The write shares this transaction: if the contract cannot be copied (a missing
    -- source mount, a conflict, a corrupt record), the re-issue rolls back rather than
    -- leaving a contract-less successor that can accept an empty delivery. `split_from`
    -- describes a fission edge, not a re-issue.
    select c.contract into v_contract
      from coord_contracts c
     where c.task = p_task
     order by c.revision desc
     limit 1;
    if found then
        v_contract := jsonb_set(v_contract, '{task}', to_jsonb(v_id));
        v_contract := jsonb_set(v_contract, '{revision}', to_jsonb(1));
        v_contract := v_contract - 'split_from';
        -- jsonb text keeps storage key order; the contract write requires the
        -- canonical spawn-context-v1 text, so canonicalize before recording.
        perform spawn_task_contract_as(spawn_coord_canonical_contract(v_contract));
    end if;
    return v_id;
end $$;

-- Restart and reassign (docs/fleet-architecture.md §9, "Restart and reassign").
drop function if exists spawn_task_restart_as(bigint, text, text);
create or replace function spawn_task_restart_as(p_task bigint, p_reason text, p_by text, p_key text default null)
returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks%rowtype;
    v_execution text;
    v_n bigint;
    v_remote_job text;
    v_job_state text;
    v_job_kind text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    select * into v_task from mission_tasks where id = p_task;
    if v_task.id is null then
        raise exception 'task % does not exist: there is nothing to restart', p_task using errcode = '55000';
    end if;
    if v_task.state <> 'delivered' then
        raise exception 'task % is %, not delivered: only a delivered task''s worker is restarted',
            p_task, v_task.state using errcode = '55000';
    end if;
    -- A remote agent works it (AR-5C): no local session runs it to restart.
    if spawn_task_is_remote_delivery(p_task) then
        select spawn_task_remote_job(p_task) into v_remote_job;
        select j.state, j.kind into v_job_state, v_job_kind
          from spawn_remote_jobs j where j.job_id = v_remote_job;
        -- A terminal/non-running agent job (`dead_letter`, `completed`, `cancelled`, `fallback_local`) has no live remote execution.
        if v_job_kind = 'agent' and v_job_state in ('dead_letter', 'completed', 'cancelled', 'fallback_local') then
            if exists (select 1 from spawn_remote_return_locks l where l.task_id = p_task) then
                raise exception 'task %: its remote job % has a reserved return publication; retry shortly',
                    p_task, v_remote_job using errcode = '55000';
            end if;
            select count(*) + 1 into v_n
              from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
               and e.kind -> 'detail' -> 'record' ->> 'task' = p_task::text;
            perform spawn_control_record(jsonb_build_object('type', 'task.restarted', 'task', p_task,
                    'session_id', v_task.session_id, 'agent_id', v_task.agent_id, 'execution_id', null, 'by', p_by,
                    'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'n', v_n, 'redispatch', true, 'remote', true,
                    'old_remote_job', v_remote_job, 'mission_id', v_task.mission_id, 'revisions', v_task.revisions)
                || case when p_key is not null then jsonb_build_object('key', p_key) else '{}'::jsonb end);
            return jsonb_build_object('task', p_task, 'mission_id', v_task.mission_id,
                'session_id', v_task.session_id, 'agent_id', v_task.agent_id, 'remote', true, 'redispatch', true,
                'old_remote_job', v_remote_job, 'revisions', v_task.revisions,
                'reset_state', case when v_task.revisions > 0 then 'revise' else 'assigned' end);
        end if;
        raise exception 'task % is delivered to a remote node (job % is %, kind %): its remote job cannot be restarted locally; for a live or failed lease use `spawn remote-agent recover --job-id %`, and only a non-running agent job (dead_letter, completed, cancelled, fallback_local) takes `spawn task restart` redispatch',
            p_task, coalesce(v_remote_job, '?'), coalesce(v_job_state, 'unknown'),
            coalesce(v_job_kind, 'unknown'), coalesce(v_remote_job, '?') using errcode = '55000';
    end if;
    select s.execution_id into v_execution
      from agent_status s where s.session_id = v_task.session_id and s.live;
    select count(*) + 1 into v_n
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
       and e.kind -> 'detail' -> 'record' ->> 'task' = p_task::text;
    perform spawn_control_record(jsonb_build_object('type', 'task.restarted', 'task', p_task, 'session_id', v_task.session_id,
            'agent_id', v_task.agent_id, 'execution_id', v_execution, 'by', p_by,
            'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'n', v_n)
        || case when p_key is not null then jsonb_build_object('key', p_key) else '{}'::jsonb end);
    return jsonb_build_object('task', p_task, 'session_id', v_task.session_id, 'agent_id', v_task.agent_id);
end $$;

-- A reassign, in one transaction as the re-issue does (spawn_task_reissue).
drop function if exists spawn_task_reassign_as(bigint, text, text);
create or replace function spawn_task_reassign_as(p_task bigint, p_reason text, p_by text, p_key text default null)
returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_old mission_tasks%rowtype;
    v_id bigint;
    v_agent text;
    v_session text;
    v_label text;
    v_contract jsonb;
    v_contract_event bigint;
    v_contract_digest text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    select * into v_old from mission_tasks where id = p_task;
    if v_old.id is null then
        raise exception 'task % does not exist: there is nothing to reassign', p_task using errcode = '55000';
    end if;
    if v_old.state <> 'delivered' then
        raise exception 'task % is %, not delivered: only a delivered task is reassigned',
            p_task, v_old.state using errcode = '55000';
    end if;
    if not spawn_task_may_reassign(p_task) then
        raise exception 'task % may not be assigned again (its mission or worker is closed)', p_task using errcode = '55000';
    end if;
    if exists (select 1 from spawn_remote_return_locks where task_id = p_task) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            p_task using errcode = '55000';
    end if;
    v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    v_label := coalesce(substring(v_old.agent_id from '^agent_worker_(.+)_[0-9]+$'),
                        (select r.name from mission_residents r where r.agent_id = v_old.agent_id), 'task');
    v_label := trim(both '_' from left(regexp_replace(lower(v_label), '[^a-z0-9]+', '_', 'g'), 20));
    if v_label = '' then v_label := 'task'; end if;
    v_agent := format('agent_worker_%s_%s', v_label, v_id);
    v_session := format('session_worker_%s_%s', v_label, v_id);
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object('type', 'task.cancelled', 'id', p_task, 'by', p_by,
        'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'reassigned_as', v_id, 'key', p_key)));
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', v_old.mission_id,
        'kind', 'ephemeral', 'agent_id', v_agent, 'session_id', v_session,
        'brief', v_old.brief, 'model', v_old.model, 'created_by', v_old.created_by,
        'objective', v_old.objective, 'scenario', v_old.scenario, 'reassign_of', p_task,
        'engine', v_old.engine, 'model_label', v_old.model_label, 'continues', v_old.continues,
        'difficulty', case when v_old.difficulty <> 2 then 'l' || v_old.difficulty end, 'preset_id', v_old.preset_id,
        'first_preset_id', nullif(v_old.first_preset_id, v_old.preset_id),
        'quality_rejections', nullif(v_old.quality_rejections, 0), 'placement', v_old.placement)));
    -- Carry the predecessor's sealed contract onto the successor as its own
    -- revision-1 record (RSI task #1823): a reassigned task continues the same
    -- acceptance, leases, base, invariants and goal. The cancellation fold just
    -- released the predecessor's leases, so the copied leases cannot collide.
    -- The write shares this transaction: if the contract cannot be copied (a
    -- missing source mount, a conflict, a corrupt record), the reassign rolls
    -- back rather than leaving a contract-less successor that can accept an
    -- empty delivery. `split_from` describes a fission edge, not a reassign.
    select c.contract into v_contract
      from coord_contracts c
     where c.task = p_task
     order by c.revision desc
     limit 1;
    if found then
        v_contract := jsonb_set(v_contract, '{task}', to_jsonb(v_id));
        v_contract := jsonb_set(v_contract, '{revision}', to_jsonb(1));
        v_contract := v_contract - 'split_from';
        -- jsonb text keeps storage key order; the contract write requires the
        -- canonical spawn-context-v1 text, so canonicalize before recording.
        v_contract_event := spawn_task_contract_as(spawn_coord_canonical_contract(v_contract));
        select digest into v_contract_digest
          from coord_contracts
         where event = v_contract_event;
    end if;
    return jsonb_strip_nulls(jsonb_build_object('task', v_id, 'session_id', v_session,
        'agent_id', v_agent, 'contract_event', v_contract_event,
        'contract_digest', v_contract_digest));
end $$;

-- The checked restart and reassign of the owner (the CLI) and the supervisor's login: `by` as spawn_task_cancel_by names the caller.
create or replace function spawn_task_restart(p_task bigint, p_reason text)
returns jsonb language plpgsql security definer as $$
begin
    if spawn_mission_caller() is null then
        raise exception '% may not restart tasks', session_user using errcode = '42501';
    end if;
    return spawn_task_restart_as(p_task, p_reason, spawn_task_cancel_by());
end $$;

create or replace function spawn_task_reassign(p_task bigint, p_reason text)
returns jsonb language plpgsql security definer as $$
begin
    if spawn_mission_caller() is null then
        raise exception '% may not reassign tasks', session_user using errcode = '42501';
    end if;
    return spawn_task_reassign_as(p_task, p_reason, spawn_task_cancel_by());
end $$;

-- A person's restart or reassign from the agent page (`spawn serve`, `POST /api/session/<id>/restart` and `/reassign`).
drop function if exists spawn_human_task(text, text, text);
create or replace function spawn_human_task(p_session text, p_action text, p_reason text, p_key text)
returns jsonb language plpgsql security definer as $$
declare
    v_task bigint;
    v_first record;
    v_norm_reason text;
    v_old_session text;
    v_new record;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not restart or reassign as a person (only the spawn_human login does)',
            session_user using errcode = '42501';
    end if;
    if p_action is null or p_action not in ('restart', 'reassign') then
        raise exception 'a person restarts or reassigns, not %', coalesce(p_action, 'null') using errcode = '22023';
    end if;
    if octet_length(coalesce(p_reason, '')) > 2000 then
        raise exception 'a reason is at most 2000 bytes, not %', octet_length(p_reason) using errcode = '22023';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a restart or reassign needs an idempotency key of 1 to 256 bytes, no control character'
            using errcode = '22023';
    end if;
    v_norm_reason := nullif(btrim(coalesce(p_reason, '')), '');
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    -- Global L2(0) strictly precedes per-mission L2 in restart_as / reassign_as.
    perform pg_advisory_xact_lock(1399957402, 0);
    select e.id, e.kind -> 'detail' -> 'record' as r into v_first
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'by' = 'human' and e.kind -> 'detail' -> 'record' ->> 'key' = p_key and (
           e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted' or (
               e.kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled' and e.kind -> 'detail' -> 'record' ? 'reassigned_as'
           )) order by e.id limit 1;
    if v_first.id is not null then
        if v_first.r ->> 'type' = 'task.restarted' then
            if p_action <> 'restart' or v_first.r ->> 'session_id' is distinct from p_session
               or (v_first.r ->> 'reason') is distinct from v_norm_reason then
                raise exception 'idempotency key % was already used for another restart or reassign: send this one with a new key',
                    quote_literal(p_key) using errcode = '23505';
            end if;
            if coalesce((v_first.r ->> 'redispatch')::boolean, false) then
                return jsonb_build_object('task', (v_first.r ->> 'task')::bigint,
                    'mission_id', (v_first.r ->> 'mission_id')::bigint, 'session_id', v_first.r ->> 'session_id',
                    'agent_id', v_first.r ->> 'agent_id', 'remote', coalesce((v_first.r ->> 'remote')::boolean, true),
                    'redispatch', true, 'old_remote_job', v_first.r ->> 'old_remote_job',
                    'revisions', coalesce((v_first.r ->> 'revisions')::integer, 0),
                    'reset_state', case when coalesce((v_first.r ->> 'revisions')::integer, 0) > 0
                                        then 'revise' else 'assigned' end);
            end if;
            return jsonb_build_object('task', (v_first.r ->> 'task')::bigint, 'session_id', v_first.r ->> 'session_id',
                'agent_id', v_first.r ->> 'agent_id');
        else
            select t.session_id into v_old_session
              from mission_tasks t where t.id = (v_first.r ->> 'id')::bigint;
            select t.id, t.session_id, t.agent_id into v_new
              from mission_tasks t where t.id = (v_first.r ->> 'reassigned_as')::bigint;
            if p_action <> 'reassign' or v_old_session is distinct from p_session
               or (v_first.r ->> 'reason') is distinct from v_norm_reason then
                raise exception 'idempotency key % was already used for another restart or reassign: send this one with a new key',
                    quote_literal(p_key) using errcode = '23505';
            end if;
            return jsonb_build_object('task', v_new.id, 'session_id', v_new.session_id, 'agent_id', v_new.agent_id);
        end if;
    end if;
    select k.id into v_task from mission_tasks k
     where k.session_id = p_session and k.state = 'delivered' order by k.id desc limit 1;
    if v_task is null then
        raise exception '% holds no delivered task: there is nothing to %', p_session, p_action using errcode = '55000';
    end if;
    if p_action = 'restart' then
        return spawn_task_restart_as(v_task, p_reason, 'human', p_key);
    end if;
    return spawn_task_reassign_as(v_task, p_reason, 'human', p_key);
end $$;


-- A resident starts only after a human approves it.
create or replace function spawn_cancel_notice_untold(p_session text) returns boolean language sql stable as $$
    select exists (
        select 1
          from mission_tasks k
          join mission_residents r on r.agent_id = k.agent_id and r.state <> 'retired'
         where k.session_id = p_session and k.state = 'cancelled' and k.kind = 'resident' and k.delivered_at_ms is not null
           and not exists (select 1 from mission_tasks later
                            where later.session_id = k.session_id and later.id <> k.id and later.delivered_at_ms is not null
                              and (later.delivered_at_ms, later.id) > (k.delivered_at_ms, k.id))
           and not exists (select 1 from spawn_commands c
                            where c.session_id = k.session_id and c.principal = 'spawn-dispatch'
                              and c.idempotency_key like 'cancel-notice-' || k.id || '-%'))
$$;

-- Work stealing (objective 239, docs/fleet-architecture.md §3.2 "Work stealing").
create or replace function spawn_task_steal(p_task bigint, p_to text, p_by text, p_reason text default null)
returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks;
    v_mission mission_missions;
    v_worker mission_residents;
    v_taker mission_residents;
    v_open record;
    v_source text;
    v_repo text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    if v_lock_mission is not null then
        perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    end if;
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not move tasks', session_user using errcode = '42501';
    end if;
    if coalesce(trim(p_by), '') = '' then
        raise exception 'a move names who moves it';
    end if;
    select * into v_task from mission_tasks where id = p_task;
    if not found then
        raise exception 'task % is not queued (no such task)', p_task;
    end if;
    if v_task.kind <> 'resident' then
        raise exception 'task % is not queued (not a resident task)', p_task;
    end if;
    if v_task.state <> 'assigned' then
        raise exception 'task % is not queued (%)', p_task, v_task.state;
    end if;
    if v_task.revisions <> 0 then
        raise exception 'task % is not queued (revised)', p_task;
    end if;
    if exists (select 1 from spawn_commands
                where principal = 'spawn-dispatch'
                  and idempotency_key ~>=~ ('deliver-' || p_task || '-')
                  and idempotency_key ~<~ ('deliver-' || p_task || '.')
                  and idempotency_key like 'deliver-' || p_task || '-%') then
        raise exception 'task % is not queued (a delivery command exists)', p_task;
    end if;
    select * into v_worker from mission_residents where agent_id = v_task.agent_id;
    if v_task.pinned then
        raise exception 'task % is pinned to %', p_task, coalesce(v_worker.name, v_task.agent_id);
    end if;
    select * into v_mission from mission_missions where id = v_task.mission_id;
    if v_mission.state not in ('open', 'active') then
        raise exception 'task % waits for its mission % (closed)', p_task, v_task.mission_id;
    end if;
    if v_mission.pause_event is not null then
        raise exception 'task % waits for its mission % (paused)', p_task, v_task.mission_id;
    end if;
    if v_mission.halted is not null then
        raise exception 'task % waits for its mission % (halted)', p_task, v_task.mission_id;
    end if;
    select * into v_taker from mission_residents where name = p_to;
    if not found then
        raise exception 'task % cannot go to % (no such resident)', p_task, p_to;
    end if;
    if v_taker.state = 'proposed' then
        raise exception 'task % cannot go to % (not approved)', p_task, p_to;
    end if;
    if v_taker.state = 'retired' then
        raise exception 'task % cannot go to % (retired)', p_task, p_to;
    end if;
    if v_taker.agent_id = v_task.agent_id then
        raise exception 'task % cannot go to % (already its worker)', p_task, p_to;
    end if;
    if v_worker.pool is null or v_taker.pool is null then
        raise exception 'task % cannot go to % (no pool)', p_task, p_to;
    end if;
    if v_worker.pool <> v_taker.pool then
        raise exception 'task % cannot go to % (pool % is not %)', p_task, p_to, v_worker.pool, v_taker.pool;
    end if;
    select k.id, k.state into v_open
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.session_id = v_taker.session_id and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
            or (k.state = 'accepted' and m.gate is not null)) order by k.id limit 1;
    if found then
        raise exception 'task % cannot go to % (not idle: task % %)', p_task, p_to, v_open.id, v_open.state;
    end if;
    if spawn_cancel_notice_untold(v_taker.session_id) then
        raise exception 'task % cannot go to % (not idle: a cancel notice is not told)', p_task, p_to;
    end if;
    -- In its worker's queue: the worker holds an open task delivery waits on, a cancel notice not yet told, or an older task of its own.
    if not exists (select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
                    where k.session_id = v_task.session_id and k.id <> p_task
                      and (k.state in ('delivered', 'reported', 'revise', 'landing')
                           or (k.state = 'accepted' and m.gate is not null) or (k.state = 'assigned' and k.id < p_task)))
       and not spawn_cancel_notice_untold(v_task.session_id) then
        raise exception 'task % is its worker''s next (its worker is idle)', p_task;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'task.stolen', 'id', p_task,
        'from_session', v_task.session_id, 'from_agent', v_task.agent_id,
        'to_session', v_taker.session_id, 'to_agent', v_taker.agent_id,
        'pool', v_taker.pool, 'by', p_by, 'reason', nullif(trim(coalesce(p_reason, '')), ''),
        'queued_since_ms', v_task.created_at_ms));
    -- A contracted task's leases are booked on its contract's source, the repository its worker mounts.
    select c.source into v_source
      from coord_contracts c where c.task = p_task order by c.revision desc limit 1;
    v_repo := spawn_coord_task_repo(p_task);
    if v_source is not null and v_source is distinct from v_repo then
        raise exception 'task % cannot go to % (it mounts %; the task''s contract and leases are on %)',
            p_task, p_to, v_repo, v_source using errcode = '22023';
    end if;
    return jsonb_build_object('task', p_task, 'from_session', v_task.session_id,
                              'to_session', v_taker.session_id, 'agent_id', v_taker.agent_id);
end $$;
drop function if exists spawn_resident_propose(text, text);
-- `p_pool` (objective 239): the resident's pool, whose members may take each other's queued tasks once approved; null, none.
create or replace function spawn_resident_propose(p_name text, p_charter text, p_pool text default null)
returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not propose residents', session_user using errcode = '42501';
    end if;
    if coalesce(trim(p_charter), '') = '' then
        raise exception 'a resident needs a charter';
    end if;
    if coalesce(p_name, '') !~ '^[a-z][a-z0-9_]{0,30}$' then
        raise exception 'resident name % is not [a-z][a-z0-9_]{0,30}', p_name;
    end if;
    if p_pool is not null and p_pool !~ '^[a-z][a-z0-9_]{0,30}$' then
        raise exception 'pool % is not [a-z][a-z0-9_]{0,30}', p_pool;
    end if;
    if exists (select 1 from mission_residents where name = p_name and state <> 'proposed') then
        raise exception 'resident % exists and is not a proposal', p_name;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'resident.proposed', 'name', p_name, 'charter', p_charter,
        'proposed_by', case when v_caller = 'owner' then 'human' else v_caller end)
        || case when p_pool is not null then jsonb_build_object('pool', p_pool)
                else '{}'::jsonb end);
end $$;

create or replace function spawn_resident_approve(p_name text) returns void language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human approves a resident' using errcode = '42501';
    end if;
    if not exists (select 1 from mission_residents where name = p_name and state = 'proposed') then
        raise exception 'resident % is not a proposal', p_name;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'resident.approved', 'name', p_name));
end $$;

create or replace function spawn_resident_retire(p_name text) returns void language plpgsql security definer as $$
declare
    v_open bigint[];
    v_lock_key integer;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    for v_lock_key in
        select distinct spawn_mission_lock_key(k.mission_id) as lock_key
          from mission_tasks k
          join mission_residents r on r.agent_id = k.agent_id
         where r.name = p_name and k.state <> 'cancelled' order by lock_key
    loop
        perform pg_advisory_xact_lock(1399957402, v_lock_key);
    end loop;
    if spawn_mission_caller() is null then
        raise exception '% may not retire residents', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_residents where name = p_name and state <> 'retired') then
        raise exception 'resident % is already retired', p_name;
    end if;
    -- A task the retirement cancels whose node's return is being published (AR-5C, spawn_remote_return_locks) holds it off (55000), as a.
    if exists (select 1 from mission_tasks k
                 join mission_missions m on m.id = k.mission_id
                 join mission_residents r on r.agent_id = k.agent_id
                 join spawn_remote_return_locks l on l.task_id = k.id
                where r.name = p_name and not spawn_task_may_continue(k.state, m.state, m.gate is not null, 'retired')) then
        raise exception 'resident % has a task publishing a completed remote return; retry once publication settles',
            p_name using errcode = '55000';
    end if;
    select coalesce(array_agg(k.id), '{}') into v_open
      from mission_tasks k join mission_residents r on r.agent_id = k.agent_id
     where r.name = p_name and k.state <> 'cancelled';
    perform spawn_control_record(jsonb_build_object('type', 'resident.retired', 'name', p_name));
    perform spawn_task_record_cancelled(v_open);
end $$;

-- Landing settings and halts are a human's (§10.3): the owner's login only.
drop function if exists spawn_mission_configure(bigint, text, text, jsonb);
drop function if exists spawn_mission_configure(bigint, text, text, jsonb, jsonb);
create or replace function spawn_mission_configure(p_mission bigint, p_gate text, p_accept text,
                                                   p_budget jsonb, p_objectives jsonb, p_node_labels text[] default '{}')
returns void language plpgsql security definer as $$
declare
    v_node_labels text[];
    v_landing bigint;
    v_gate text;
    v_lock_key integer;
    v_collision text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human sets a mission''s gate' using errcode = '42501';
    end if;
    v_node_labels := spawn_valid_node_labels(p_node_labels);
    if p_gate is not null and left(p_gate, 1) <> '/' then
        raise exception 'a gate is an absolute path, not %', p_gate;
    end if;
    if coalesce(p_accept, 'review') not in ('review', 'gate') then
        raise exception 'a mission accepts by review or gate, not %', p_accept;
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and state in ('open', 'active')) then
        raise exception 'mission % is not open', p_mission;
    end if;
    -- A backlog is an absolute directory on this host, or (Phase 3, `spawn project up`) a directory of the mission's source read at its.
    if p_objectives is not null and (coalesce(p_objectives ->> 'resident', '') = ''
           or not (left(coalesce(p_objectives ->> 'backlog', ''), 1) = '/' or (coalesce(p_objectives ->> 'backlog', '')
                           ~ '^[A-Za-z0-9_.][A-Za-z0-9_.-]*(/[A-Za-z0-9_.-]+)*/?$'
                       and coalesce(p_objectives ->> 'backlog', '') !~ '(^|/)\.\.?(/|$)'
                       and exists (select 1 from mission_missions
                                    where id = p_mission and sources ->> 0 is not null)))) then
        raise exception 'objectives need an absolute backlog and a resident (or a backlog directory of the mission''s source)';
    end if;
    -- Where the mission's resident runs (Phase 3).
    if p_objectives ? 'placement' and (jsonb_typeof(p_objectives -> 'placement') is distinct from 'string'
            or p_objectives ->> 'placement' not in ('local', 'remote')) then
        raise exception 'an objective mission''s placement is local or remote, not %', p_objectives -> 'placement';
    end if;
    -- The feature map's mapping is an identity file the page reads (crates/spawn-cli/src/serve/feature_map.rs).
    if p_objectives ? 'features' and (jsonb_typeof(p_objectives -> 'features') is distinct from 'string'
            or left(p_objectives ->> 'features', 1) <> '/') then
        raise exception 'a mission''s features is the absolute path of its feature map, not %', p_objectives -> 'features';
    end if;
    if p_objectives is not null and p_gate is null then
        raise exception 'objectives need a gate to land on';
    end if;
    -- A daily budget in money (objective 041): US dollars, above zero.
    if p_budget ? 'daily_usd' and (jsonb_typeof(p_budget -> 'daily_usd') is distinct from 'number'
            or (p_budget ->> 'daily_usd')::numeric <= 0) then
        raise exception 'a mission''s daily_usd is an amount of US dollars above zero, not %', p_budget -> 'daily_usd';
    end if;
    -- The worker limit: how many objective tasks may be in flight at once.
    if p_objectives ? 'workers' and (jsonb_typeof(p_objectives -> 'workers') is distinct from 'number'
            or (p_objectives ->> 'workers')::numeric < 1 or (p_objectives ->> 'workers')::numeric > 128
            or (p_objectives ->> 'workers')::numeric <> trunc((p_objectives ->> 'workers')::numeric)) then
        raise exception 'an objective mission''s workers is a whole number from 1 to 128, not %', p_objectives -> 'workers';
    end if;
    if p_objectives ? 'model' and (jsonb_typeof(p_objectives -> 'model') is distinct from 'string'
            or p_objectives ->> 'model' not in ('default', 'cheap')) then
        raise exception 'an objective mission''s model is default or cheap, not %', p_objectives -> 'model';
    end if;
    -- Agents' branches reach only a directory on this host (the pusher's one producer since the cross-host cut).
    if p_gate is not null and exists (
        select 1 from mission_missions
         where id = p_mission and sources ->> 0 is not null and left(sources ->> 0, 1) <> '/') then
        raise exception 'mission % has a remote source: a gate lands only on a directory on this host', p_mission;
    end if;
    -- GitHub issue #9: a task in `landing` (accepted, not yet landed) is landed by the integrator only while its mission has a gate it.
    select k.id into v_landing
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.mission_id = p_mission and k.state = 'landing' and ((m.gate is not null and p_gate is null)
            or (m.accept = 'gate' and coalesce(p_accept, 'review') <> 'gate')) order by k.id limit 1;
    if v_landing is not null then
        raise exception 'mission %: task % is landing; clearing the gate or moving accept away from gate waits until nothing lands',
            p_mission, v_landing;
    end if;
    -- A gate restored on an ungated mission opens its accepted tasks again, and they take their latest contract's leases back.
    select m.gate into v_gate from mission_missions m where m.id = p_mission;
    if v_gate is null and p_gate is not null then
        for v_lock_key in
            select distinct spawn_coord_source_lock_key(r.source) as lock_key
              from spawn_coord_reopened_leases(p_mission) r order by lock_key
        loop
            perform pg_advisory_xact_lock(1399957402, v_lock_key);
        end loop;
        select format('task %s collides with task %s on %s', r.task, h.task, r.source) into v_collision
          from spawn_coord_reopened_leases(p_mission) r
          join coord_leases h on h.source = r.source and h.task <> r.task
           and spawn_coord_leases_conflict(r.kind, r.path, r.mode, h.kind, h.path, h.mode) order by r.task, h.task limit 1;
        if v_collision is null then
            select format('task %s collides with task %s on %s', a.task, b.task, a.source) into v_collision
              from spawn_coord_reopened_leases(p_mission) a
              join spawn_coord_reopened_leases(p_mission) b on b.source = a.source and a.task < b.task
               and spawn_coord_leases_conflict(a.kind, a.path, a.mode, b.kind, b.path, b.mode) order by a.task, b.task limit 1;
        end if;
        if v_collision is not null then
            raise exception 'mission %: restoring the gate reopens its accepted tasks, and %',
                p_mission, v_collision using errcode = '23P01';
        end if;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'mission.configured', 'id', p_mission, 'gate', p_gate,
        'accept', coalesce(p_accept, 'review'), 'budget', p_budget, 'objectives', p_objectives,
        'node_labels', to_jsonb(v_node_labels)));
end $$;

-- Change some of a mission's settings and keep the rest (owner only; `spawn mission configure`, objective 027).
create or replace function spawn_mission_reconfigure(p_mission bigint, p_change jsonb)
returns jsonb language plpgsql security definer as $$
declare
    v_gate text;
    v_accept text;
    v_budget jsonb;
    v_objectives jsonb;
    v_node_labels text[];
    v_before jsonb;
    v_after jsonb;
    v_key text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human sets a mission''s gate' using errcode = '42501';
    end if;
    if jsonb_typeof(p_change) is distinct from 'object' then
        raise exception 'a mission''s change is a JSON object, not %', p_change;
    end if;
    for v_key in select jsonb_object_keys(p_change) loop
        if v_key not in ('gate', 'accept', 'budget', 'objectives', 'node_labels') then
            raise exception 'a mission has no setting %', v_key;
        end if;
    end loop;
    select gate, accept, budget, objectives, node_labels into v_gate, v_accept, v_budget, v_objectives, v_node_labels
      from mission_missions where id = p_mission and state in ('open', 'active');
    if not found then
        raise exception 'mission % is not open', p_mission;
    end if;
    -- The fold stores a setting recorded as null as JSON null: no setting.
    v_budget := nullif(v_budget, 'null'::jsonb);
    v_objectives := nullif(v_objectives, 'null'::jsonb);
    v_before := jsonb_build_object('gate', v_gate, 'accept', v_accept, 'budget', v_budget,
                                   'objectives', v_objectives, 'node_labels', to_jsonb(v_node_labels));
    if p_change ? 'gate' then
        v_gate := p_change ->> 'gate';
    end if;
    if p_change ? 'accept' then
        v_accept := p_change ->> 'accept';
    end if;
    if p_change ? 'node_labels' then
        if jsonb_typeof(p_change -> 'node_labels') = 'null' then
            v_node_labels := '{}';
        elsif jsonb_typeof(p_change -> 'node_labels') = 'array'
              and not exists (select 1 from jsonb_array_elements(p_change -> 'node_labels') e
                               where jsonb_typeof(e) <> 'string') then
            v_node_labels := spawn_valid_node_labels(array(select jsonb_array_elements_text(p_change -> 'node_labels')));
        else
            raise exception 'a mission''s node_labels is a JSON array of strings, not %',
                p_change -> 'node_labels' using errcode = '22023';
        end if;
    end if;
    v_budget := spawn_settings_merge(v_budget, p_change, 'budget');
    v_objectives := spawn_settings_merge(v_objectives, p_change, 'objectives');
    v_after := jsonb_build_object('gate', v_gate, 'accept', coalesce(v_accept, 'review'),
                                  'budget', v_budget, 'objectives', v_objectives, 'node_labels', to_jsonb(v_node_labels));
    if v_after is distinct from v_before then
        perform spawn_mission_configure(p_mission, v_gate, v_accept, v_budget, v_objectives, v_node_labels);
    end if;
    return jsonb_build_object('mission', p_mission, 'before', v_before, 'after', v_after);
end $$;

-- One setting of `spawn_mission_reconfigure`: `p_current` with `p_change -> p_name` merged into it key by key.
create or replace function spawn_settings_merge(p_current jsonb, p_change jsonb, p_name text)
returns jsonb language plpgsql immutable as $$
declare
    v_change jsonb := p_change -> p_name;
    v_merged jsonb;
begin
    if not p_change ? p_name then
        return p_current;
    end if;
    if jsonb_typeof(v_change) = 'null' then
        return null;
    end if;
    if jsonb_typeof(v_change) is distinct from 'object' then
        raise exception 'a mission''s % is a JSON object, not %', p_name, v_change;
    end if;
    -- Only this level's nulls are removed (jsonb_strip_nulls is deep).
    select coalesce(jsonb_object_agg(key, value), '{}'::jsonb) into v_merged
      from jsonb_each(coalesce(p_current, '{}'::jsonb) || v_change)
     where jsonb_typeof(value) <> 'null';
    return case when v_merged = '{}'::jsonb then null else v_merged end;
end $$;

-- Node labels a mission or a remote job requires (matched against a node's `spec.labels` by spawn_node_admits), canonical.
create or replace function spawn_valid_node_labels(p_labels text[]) returns text[] language plpgsql immutable as $$
declare
    v_labels text[];
begin
    if exists (select 1 from unnest(p_labels) l
                where l is null or l !~ '^[a-z0-9][a-z0-9._:-]{0,63}$') then
        raise exception 'a node label matches ^[a-z0-9][a-z0-9._:-]{0,63}$; % has one that does not',
            p_labels using errcode = '22023';
    end if;
    v_labels := array(select distinct l from unnest(p_labels) l order by l);
    if cardinality(v_labels) > 16 then
        raise exception 'at most 16 node labels, not %', cardinality(v_labels) using errcode = '22023';
    end if;
    return v_labels;
end $$;

-- The integrator assigns one of an objective mission's open objectives (owner only).
drop function if exists spawn_objective_assign(bigint, integer, text, text);
drop function if exists spawn_objective_assign(bigint, integer, text, text, bigint);

-- An objective's task, assigned by the integrator (owner only).
create or replace function spawn_objective_assign(p_mission bigint, p_objective integer, p_scenario text, p_brief text,
                                                  p_continues bigint default null, p_model text default 'default',
                                                  p_difficulty integer default 2, p_preset text default null,
                                                  p_classification jsonb default null)
returns bigint language plpgsql security definer as $$
declare
    v_id bigint;
    v_agent text;
    v_session text;
    v_kind text := 'resident';
    v_workers integer;
    v_open integer;
    v_preset grading_presets%rowtype;
    v_old mission_tasks%rowtype;
    v_model text := p_model;
    v_difficulty integer := p_difficulty;
    v_preset_id text := p_preset;
    v_classification jsonb := p_classification;
    v_first text;
    v_rejections integer;
    v_needed integer;
    v_carried boolean := false;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not assign objectives', session_user using errcode = '42501';
    end if;
    if p_model is null or p_model not in ('default', 'cheap') then
        raise exception 'a task runs on the default or cheap model profile, not %', p_model;
    end if;
    if p_difficulty is null or p_difficulty not in (1, 2, 3) then
        raise exception 'a task''s difficulty is 1, 2 or 3 (l1, l2 or l3), not %', p_difficulty;
    end if;
    if p_classification is not null and (jsonb_typeof(p_classification) <> 'object'
            or spawn_grade_wire(p_classification -> 'difficulty') is null
            or jsonb_typeof(p_classification -> 'signals') is distinct from 'array') then
        raise exception 'a classification is an object naming its difficulty and signals, not %', p_classification;
    end if;
    if p_continues is not null then
        select * into v_old from mission_tasks where id = p_continues;
        -- The rule spawn_coord_handover_predecessor reads.
        if not coalesce(p_objective is not null and v_old.id is not null
                        and v_old.mission_id = p_mission and v_old.objective is not null
                        and v_old.objective = p_objective and v_old.over_budget and not spawn_coord_task_open(v_old.id)
                        and not exists (select 1 from mission_retired_objectives r
                                         where r.mission_id = p_mission and r.objective = p_objective), false) then
            raise exception 'task % is no closed over-budget task of objective % of mission %: nothing continues it',
                p_continues, p_objective, p_mission using errcode = '22023';
        end if;
    end if;
    if v_old.preset_id is not null then
        -- `TaskDifficulty::for_rework`, the same thresholds.
        v_needed := case when v_old.difficulty = 1 and v_old.quality_rejections >= 3 then 3
                         when v_old.difficulty = 1 and v_old.quality_rejections >= 1 then 2
                         when v_old.difficulty = 2 and v_old.quality_rejections >= 2 then 3
                         else v_old.difficulty end;
        select * into v_preset from grading_presets
         where preset_id = coalesce(p_preset, v_old.preset_id);
        if v_preset.preset_id is not null and v_preset.state in ('active', 'demoted')
           and coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) >= v_needed then
            v_carried := true;
            v_preset_id := v_preset.preset_id;
            v_model := v_preset.model_profile;
            v_difficulty := v_old.difficulty;
            v_first := coalesce(v_old.first_preset_id, v_old.preset_id);
            v_rejections := v_old.quality_rejections;
            v_classification := null;
        elsif p_preset is not null then
            raise exception 'preset % does not take the continuation of task % (l% after % quality rejections, needing l%): only an active or demoted preset graded for it does',
                p_preset, p_continues, v_old.difficulty, v_old.quality_rejections, v_needed;
        else
            v_preset := null;
        end if;
    end if;
    if p_preset is not null and not v_carried then
        select * into v_preset from grading_presets where preset_id = p_preset;
        if v_preset.preset_id is null then
            raise exception 'preset % is not in the grading catalog', p_preset;
        end if;
        if v_preset.state not in ('active', 'demoted') then
            raise exception 'preset % is %: only an active or demoted preset is routed', p_preset, v_preset.state;
        end if;
        if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_difficulty then
            raise exception 'preset % is graded %, below the l% task it is assigned', p_preset,
                coalesce('l' || coalesce(v_preset.locked_grade, v_preset.calibrated_grade), 'nothing'), p_difficulty;
        end if;
        if v_preset.model_profile <> p_model then
            raise exception 'preset % runs on the % model profile, not %', p_preset, v_preset.model_profile, p_model;
        end if;
    end if;
    select r.agent_id, r.session_id, coalesce((m.objectives ->> 'workers')::numeric::integer, 1)
      into v_agent, v_session, v_workers
      from mission_missions m join mission_residents r on r.name = m.objectives ->> 'resident'
     where m.id = p_mission and m.state in ('open', 'active') and r.state = 'approved';
    if v_agent is null then
        raise exception 'mission % has no open objectives with an approved resident', p_mission;
    end if;
    -- A paused mission gets no work until the owner resumes it.
    if exists (select 1 from mission_missions where id = p_mission and pause_event is not null) then
        raise exception 'mission % is paused by the owner: no objective is assigned until it is resumed',
            p_mission using errcode = '55000';
    end if;
    if exists (select 1 from mission_tasks
                where mission_id = p_mission and objective = p_objective and state not in ('landed', 'cancelled')) then
        raise exception 'objective % of mission % already has a task in flight', p_objective, p_mission;
    end if;
    select count(*) into v_open from mission_tasks
     where mission_id = p_mission and state not in ('landed', 'cancelled');
    if v_open >= v_workers then
        raise exception 'mission % already has % tasks in flight (its workers: %)', p_mission, v_open, v_workers;
    end if;
    v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    -- A continuation of an overrun always starts on a per-task worker.
    if p_continues is not null or exists (select 1 from mission_tasks
                   where mission_id = p_mission and agent_id = v_agent and state not in ('landed', 'cancelled')) then
        v_kind := 'ephemeral';
        v_agent := format('agent_worker_objective_%s', v_id);
        v_session := format('session_worker_objective_%s', v_id);
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', p_mission, 'kind', v_kind,
        'agent_id', v_agent, 'session_id', v_session, 'brief', p_brief,
        'created_by', 'spawn-integrate', 'objective', p_objective, 'scenario', p_scenario)
        || jsonb_strip_nulls(jsonb_build_object('continues', p_continues)) || case when v_model <> 'default'
                then jsonb_build_object('model', v_model) else '{}'::jsonb end
        || case when v_preset_id is not null or v_difficulty <> 2 then jsonb_strip_nulls(jsonb_build_object(
                         'difficulty', 'l' || v_difficulty, 'preset_id', v_preset_id, 'tier_role', case coalesce(
                             case when v_preset.preset_id is not null and v_preset.state in ('active', 'demoted')
                                  then coalesce(v_preset.locked_grade, v_preset.calibrated_grade) end, v_difficulty)
                             when 1 then 'mechanical-offload'
                             when 2 then 'mainline'
                             when 3 then 'top-decision' end))
                else '{}'::jsonb end || case when v_carried then jsonb_strip_nulls(jsonb_build_object(
                         'first_preset_id', nullif(v_first, v_preset_id), 'quality_rejections', nullif(v_rejections, 0)))
                else '{}'::jsonb end || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end || case when v_classification is not null
                then jsonb_build_object('classification', v_classification)
                else '{}'::jsonb end);
    return v_id;
end $$;

-- The one-time import of the retired RSI controller's attempts has run.
drop function if exists spawn_objective_import(bigint, integer, text, text, bigint);

-- The owner's resume (`spawn mission resume`, owner only).
create or replace function spawn_mission_resume(p_mission bigint) returns void language plpgsql security definer as $$
declare
    v_pause bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human resumes a halted or paused mission' using errcode = '42501';
    end if;
    select pause_event into v_pause from mission_missions where id = p_mission;
    if v_pause is not null then
        perform spawn_control_record(jsonb_build_object('type', 'mission.unpaused', 'id', p_mission, 'pause_event', v_pause));
        return;
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and halted is not null) then
        raise exception 'mission % is neither halted nor paused', p_mission;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'mission.resumed', 'id', p_mission, 'by', spawn_mission_caller()));
end $$;

-- Repair signals for the integrator's bounded automatic recovery of an abort-streak halt (PR self-heal 2026-12-05, production task #4).
create or replace function spawn_mission_auto_resume_signals(p_mission bigint, p_halt_at_ms bigint
) returns jsonb language plpgsql security definer as $$
declare
    v_source text;
    v_source_moved boolean := false;
    v_node_recovered boolean := false;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads mission auto-resume signals; % may not', session_user using errcode = '42501';
    end if;
    select sources ->> 0 into v_source from mission_missions where id = p_mission;
    if v_source is not null and p_halt_at_ms is not null then
        select exists (
            select 1 from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
               and e.kind -> 'detail' -> 'record' ->> 'source' = v_source and e.recorded_at_ms > p_halt_at_ms
        ) into v_source_moved;
    end if;
    select exists (
        select 1 from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'node.recorded' and e.kind -> 'detail' -> 'record' ->> 'type'
               in ('node.auto_undegraded', 'node.enrolled', 'node.undrained') and e.recorded_at_ms > p_halt_at_ms
    ) into v_node_recovered;
    return jsonb_build_object('source', v_source, 'source_moved', v_source_moved, 'node_recovered', v_node_recovered,
        'runnable_nodes', (select count(*)::integer from spawn_node_state n
            where n.node_id is not null and n.status = 'active' and not n.drained and not n.degraded and not n.lost_recorded));
end $$;

-- The owner holds a mission (`spawn mission pause`, objective 099; a human only: an agent's login is refused).
create or replace function spawn_mission_pause(p_mission bigint, p_reason text)
returns bigint language plpgsql security definer as $$
declare
    v_state text;
    v_pause bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner (a human) pauses a mission; % may not', session_user using errcode = '42501';
    end if;
    if p_reason is not null and char_length(p_reason) > 500 then
        raise exception 'a pause''s reason is at most 500 characters' using errcode = '22023';
    end if;
    select state, pause_event into v_state, v_pause from mission_missions where id = p_mission;
    if not found then
        raise exception 'mission % does not exist', p_mission using errcode = 'P0002';
    end if;
    if v_state not in ('open', 'active') then
        raise exception 'mission % is closed (%): there is nothing to pause', p_mission, v_state using errcode = '55000';
    end if;
    if v_pause is not null then
        raise exception 'mission % is already paused (record %)', p_mission, v_pause using errcode = '55000';
    end if;
    return spawn_control_record(jsonb_build_object('type', 'mission.paused', 'id', p_mission, 'reason', nullif(p_reason, '')));
end $$;

-- A person's resume of a halted mission from the web page (`spawn serve`, `POST /api/mission/<id>/resume`, objective 051).
create or replace function spawn_human_resume(p_mission bigint, p_halt bigint, p_key text)
returns bigint language plpgsql security definer as $$
declare
    v_first record;
    v_halted text;
    v_halt bigint;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not resume as a person (only the spawn_human login does)', session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a resume needs an idempotency key of 1 to 256 bytes, no control character' using errcode = '22023';
    end if;
    if p_mission is null or p_halt is null then
        raise exception 'a resume names its mission and the halt it resumes' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    -- Serialize resumes for this mission under L2(p_mission).
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    select e.id, e.kind -> 'detail' -> 'record' as r into v_first
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed' and e.kind -> 'detail' -> 'record' ->> 'by' = 'human'
       and e.kind -> 'detail' -> 'record' ->> 'key' = p_key order by e.id limit 1;
    if v_first.id is not null then
        if v_first.r ->> 'id' is distinct from p_mission::text or v_first.r ->> 'halt' is distinct from p_halt::text then
            raise exception 'idempotency key % was already used for another resume: send this one with a new key',
                quote_literal(p_key) using errcode = '23505';
        end if;
        return v_first.id;
    end if;
    select m.halted, m.halt_event into v_halted, v_halt
      from mission_missions m where m.id = p_mission;
    if not found then
        raise exception 'mission % does not exist', p_mission using errcode = 'P0002';
    end if;
    if v_halted is null then
        raise exception 'mission % is not halted: there is nothing to resume', p_mission using errcode = '55000';
    end if;
    if v_halt is distinct from p_halt then
        raise exception 'mission % is halted on %, not on %: reload the page to see its halt',
            p_mission, coalesce(v_halt::text, 'an earlier halt'), p_halt using errcode = '55000';
    end if;
    return spawn_control_record(jsonb_build_object(
        'type', 'mission.resumed', 'id', p_mission, 'by', spawn_principal(), 'halt', p_halt, 'key', p_key));
end $$;


-- A person's pause of a mission from the web page (`spawn serve`, `POST /api/missions/<id>/pause`, objective 099).
drop function if exists spawn_human_pause(bigint, text);
create or replace function spawn_human_pause(p_mission bigint, p_reason text, p_key text default null)
returns bigint language plpgsql security definer as $$
declare
    v_state text;
    v_pause bigint;
    v_reason text;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not pause as a person (only the spawn_human login does)', session_user using errcode = '42501';
    end if;
    if p_reason is not null and char_length(p_reason) > 500 then
        raise exception 'a pause''s reason is at most 500 characters' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if p_key is not null then
        if p_key = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
            raise exception 'invalid pause key' using errcode = '22023';
        end if;
        select e.id, e.kind #>> '{detail,record,reason}' into v_pause, v_reason
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_mission::text and e.kind #> '{detail,record}' @> jsonb_build_object(
               'type', 'mission.paused', 'by', 'human', 'key', p_key) order by e.session_seq limit 1;
        if found then
            if v_reason is distinct from nullif(p_reason, '') then
                raise exception 'pause key reused with another reason' using errcode = '55000';
            end if;
            return v_pause;
        end if;
    end if;
    select state, pause_event into v_state, v_pause from mission_missions where id = p_mission;
    if not found then
        raise exception 'mission % does not exist', p_mission using errcode = 'P0002';
    end if;
    if v_state not in ('open', 'active') then
        raise exception 'mission % is closed (%): there is nothing to pause', p_mission, v_state using errcode = '55000';
    end if;
    if v_pause is not null then
        raise exception 'mission % is already paused (record %)', p_mission, v_pause using errcode = '55000';
    end if;
    return spawn_control_record(jsonb_build_object('type', 'mission.paused', 'id', p_mission,
                                                   'reason', nullif(p_reason, ''), 'key', p_key, 'by', spawn_principal()));
end $$;


-- The owner moved a source's main forward outside the gate (a deploy).
create or replace function spawn_source_moved(p_source text, p_from text, p_to text)
returns integer language plpgsql security definer as $$
declare
    v_count integer;
    v_missions jsonb;
    v_cleared jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner moves a source outside the gate' using errcode = '42501';
    end if;
    -- A halted mission keeps its baseline: the human who resumes it sees the source as it is, and the resume re-anchors it.
    select coalesce(jsonb_agg(m.id order by m.id) filter (where m.halted is null), '[]'::jsonb),
           coalesce(jsonb_agg(m.id order by m.id) filter (where m.halted is not null), '[]'::jsonb) into v_missions, v_cleared
      from mission_missions m
      left join lateral (
        select e.kind -> 'detail' -> 'record' as r
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.halted'
           and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text order by e.id desc limit 1) halt on true
     where m.sources ->> 0 = p_source
       -- Through the commit map (objective 173): a baseline or a halt recorded before a history rewrite names the commit it is now.
       and spawn_commit_now(m.baseline) = spawn_commit_now(p_from) and (m.halted is null
            or (halt.r ->> 'cause' = 'main_moved' and halt.r ->> 'source' = p_source
                and spawn_commit_now(halt.r ->> 'from') = spawn_commit_now(p_from)
                and spawn_commit_now(halt.r ->> 'to') = spawn_commit_now(p_to)));
    v_count := jsonb_array_length(v_missions) + jsonb_array_length(v_cleared);
    perform spawn_control_record(jsonb_build_object('type', 'source.moved', 'source', p_source, 'from', p_from, 'to', p_to,
        'missions', (select coalesce(jsonb_agg(id order by id), '[]'::jsonb)
                       from jsonb_array_elements_text(v_missions || v_cleared) m(id)), 'clear', v_cleared));
    return v_count;
end $$;

-- The owner asks for `p_commit` on a mission source's main (`spawn mission push`, owner only).
drop function if exists spawn_source_push_request(text, text, text);
create or replace function spawn_source_push_request(p_source text, p_commit text, p_ref text, p_gated boolean default false,
                                                     p_urgent boolean default false, p_reason text default null)
returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner lands on a source' using errcode = '42501';
    end if;
    if not spawn_source_allowed(p_source) then
        raise exception 'not a mission source: %', p_source;
    end if;
    if left(p_source, 1) <> '/' then
        raise exception 'the source % is remote: agents'' branches reach only a directory on '
                        'this host, so nothing lands on it', p_source;
    end if;
    if not exists (select 1 from mission_missions where sources ->> 0 = p_source) then
        raise exception 'no mission is on the source %', p_source;
    end if;
    if p_commit is null or p_commit !~ '^[0-9a-f]{40}([0-9a-f]{24})?$' then
        raise exception 'a commit is named by its full hash, not %', p_commit;
    end if;
    if p_ref is distinct from 'refs/spawn-owner/' || p_commit then
        raise exception 'the owner''s commit waits at refs/spawn-owner/%, not %', p_commit, p_ref;
    end if;
    if length(coalesce(p_reason, '')) > 2000 then
        raise exception 'the reason is at most 2000 characters';
    end if;
    return spawn_control_record(jsonb_build_object('type', 'source.push_requested', 'source', p_source, 'commit', p_commit,
        'ref', p_ref, 'by', 'human') || case when coalesce(p_gated, false) then jsonb_build_object('gated', true)
                else '{}'::jsonb end || case when coalesce(p_urgent, false) then jsonb_build_object('urgent', true)
                else '{}'::jsonb end || case when coalesce(p_reason, '') <> '' then jsonb_build_object('reason', p_reason)
                else '{}'::jsonb end);
end $$;

-- The integrator's hold on an owner's landing (owner only).
create or replace function spawn_source_push_hold() returns void language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not land work', session_user using errcode = '42501';
    end if;
    perform pg_advisory_lock(1399957337);
end $$;

-- The integrator's records (`spawn integrate`, owner only).
create or replace function spawn_integrator_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_mission bigint;
    v_stale bigint;
    v_recorded bigint;
    v_subject text;
    v_other text;
    v_request jsonb;
    v_hold mission_source_holds;
    v_rec_type text := p_record ->> 'type';
    v_rec_id bigint := spawn_record_id(p_record ->> 'id');
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    -- The mission lock of the record's mission: a task's records name the task by `id`, a halt and an `objective.solved` the mission.
    if v_rec_type = 'task.landed' then
        perform pg_advisory_xact_lock(1399957402, 0);
        if v_rec_id is not null then
            select mission_id into v_lock_mission from mission_tasks
             where id = v_rec_id;
            if v_lock_mission is not null then
                perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
            end if;
        end if;
    elsif v_rec_type in ('task.gated', 'task.aborted', 'task.over_budget',
                         'task.held', 'task.cancelled', 'task.shadow_gated', 'task.released',
                         'task.pr_opened') then
        if v_rec_id is not null then
            select mission_id into v_lock_mission from mission_tasks
             where id = v_rec_id;
        end if;
        perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    elsif v_rec_type in ('mission.halted', 'objective.solved', 'mission.resumed') then
        v_lock_mission := v_rec_id;
        perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    else
        perform pg_advisory_xact_lock(1399957402, 0);
    end if;
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record landings', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is null or p_record ->> 'type' not in ('task.gated', 'task.landed', 'task.aborted', 'mission.halted',
                                      'task.held', 'source.hold_expired', 'task.cancelled',
                                      'source.moved', 'source.push_refused', 'source.push_no_verdict',
                                      'task.over_budget', 'objective.solved', 'source.main_red', 'source.main_probe',
                                      'source.main_green', 'task.shadow_gated', 'integrator.draining', 'integrator.drained',
                                      'integrator.drain_expired', 'task.released', 'integrator.started', 'mission.resumed',
                                      'task.pr_opened') then
        raise exception 'the integrator does not record %', p_record ->> 'type';
    end if;
    if p_record ->> 'type' = 'task.pr_opened' then
        if jsonb_typeof(p_record -> 'id') is distinct from 'number'
           or coalesce(p_record ->> 'url', '') = ''
           or not exists (select 1 from mission_tasks where id = (p_record ->> 'id')::bigint) then
            raise exception 'task.pr_opened names its task and url: %', p_record using errcode = '22023';
        end if;
        return spawn_control_record(p_record);
    end if;
    -- The integrator may record `mission.resumed` ONLY as the bounded automatic recovery of an abort-streak halt.
    if p_record ->> 'type' = 'mission.resumed' then
        if coalesce(p_record ->> 'by', '') <> 'auto-recovery' or jsonb_typeof(p_record -> 'id') is distinct from 'number'
           or not exists (select 1 from mission_missions
                           where id = (p_record ->> 'id')::bigint and halted is not null) then
            raise exception 'the integrator records mission.resumed only as by=auto-recovery for a halted mission: %',
                p_record using errcode = '22023';
        end if;
    end if;
    -- A release of a task the load-sensitive bound parked.
    if p_record ->> 'type' = 'task.released' and (jsonb_typeof(p_record -> 'id') is distinct from 'number'
            or coalesce(p_record ->> 'by', '') = '' or coalesce(p_record ->> 'reason', '') = ''
            or not exists (select 1 from mission_tasks
                            where id = (p_record ->> 'id')::bigint and gate_parked_pushed is not null)) then
        raise exception 'task.released names a parked task, its by and its reason: %', p_record using errcode = '22023';
    end if;
    -- A shadow verdict (the shadow track, retired in ADR-008 Purge-2A).
    if p_record ->> 'type' = 'task.shadow_gated' then
        if jsonb_typeof(p_record -> 'id') is distinct from 'number'
           or not exists (select 1 from mission_tasks where id = (p_record ->> 'id')::bigint)
           or coalesce(p_record ->> 'runner', '') = '' or jsonb_typeof(p_record -> 'inputs') is distinct from 'object'
           or jsonb_typeof(p_record -> 'unequal') is distinct from 'array'
           or coalesce(jsonb_typeof(p_record -> 'agrees'), 'absent') not in ('boolean', 'null')
           or (jsonb_typeof(p_record -> 'agrees') = 'boolean' and jsonb_array_length(p_record -> 'unequal') > 0) then
            raise exception 'a task.shadow_gated names its task, runner, inputs and unequal, and agrees only on equal inputs: %',
                            p_record;
        end if;
        return spawn_control_record(p_record);
    end if;
    -- Who an integrator start that took the lock is (objective 234).
    if p_record ->> 'type' = 'integrator.started' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'pid', 'ppid', 'parent_comm', 'ancestors', 'cwd',
                                    'cgroup', 'gate', 'gate_from_env', 'root', 'once')) then
            raise exception 'an integrator.started has type, pid, ppid, parent_comm, ancestors, cwd, cgroup, gate, gate_from_env, root and once, and nothing else: %',
                p_record using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'pid') is distinct from 'number' or (p_record ->> 'pid')::numeric < 1 then
            raise exception 'an integrator.started''s pid is a number from 1: %', p_record -> 'pid' using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'ppid') is distinct from 'number' or (p_record ->> 'ppid')::numeric < 0 then
            raise exception 'an integrator.started''s ppid is a number from 0: %', p_record -> 'ppid' using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['gate', 'root']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'string' or p_record ->> f = '') then
            raise exception 'an integrator.started''s gate and root are non-empty strings: %', p_record using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['gate_from_env', 'once']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'boolean') then
            raise exception 'an integrator.started''s gate_from_env and once are booleans: %', p_record using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['parent_comm', 'cwd', 'cgroup']) f
                    where coalesce(jsonb_typeof(p_record -> f), 'absent') not in ('string', 'null')) then
            raise exception 'an integrator.started''s parent_comm, cwd and cgroup are strings or null: %',
                p_record using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'ancestors') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'ancestors') a
                       where jsonb_typeof(a) is distinct from 'object' or jsonb_typeof(a -> 'pid') is distinct from 'number'
                          or jsonb_typeof(a -> 'comm') is distinct from 'string') then
            raise exception 'an integrator.started''s ancestors are [{pid, comm}]: %',
                p_record -> 'ancestors' using errcode = '22023';
        end if;
        return spawn_control_record(p_record);
    end if;
    -- The integrator's own drain (`spawn integrate --drain`, SIGUSR1).
    if p_record ->> 'type' like 'integrator.%' then
        if jsonb_typeof(p_record -> 'bound_s') is distinct from 'number'
           or (p_record ->> 'bound_s')::numeric not between 1 and 86400 or (p_record ->> 'type' <> 'integrator.drained'
               and (jsonb_typeof(p_record -> 'gates') is distinct from 'array'
                    or exists (select 1 from jsonb_array_elements(p_record -> 'gates') g
                                where jsonb_typeof(g) is distinct from 'number'))) then
            raise exception 'an % names its bound_s (1 to 86400) and, but drained, its gates (task numbers): %',
                            p_record ->> 'type', p_record;
        end if;
        return spawn_control_record(p_record);
    end if;
    -- A judging's outcome names its judging (gate v2, design-gate-survives- restart.md D4).
    if p_record ? 'judging' then
        if p_record ->> 'type' not in ('task.gated', 'task.landed', 'source.moved',
                                       'source.push_refused', 'source.push_no_verdict')
           or jsonb_typeof(p_record -> 'judging') is distinct from 'string'
           or p_record ->> 'judging' !~ '^[0-9a-f]{16,64}$' then
            raise exception 'a judging names a gate''s outcome by 16 to 64 hex digits: %', p_record;
        end if;
        v_subject := case when p_record ->> 'type' like 'source.%' then 'request ' || coalesce(p_record ->> 'request', '?')
                          else 'task ' || coalesce(p_record ->> 'id', '?') end;
        select r.subject into v_other
          from spawn_events e
         cross join lateral (
             select case when e.kind #>> '{detail,record,type}' like 'source.%'
                         then 'request ' || coalesce(e.kind #>> '{detail,record,request}', '?')
                         else 'task ' || coalesce(e.kind #>> '{detail,record,id}', '?') end as subject) r
         where e.session_id = 'session_control' and e.kind #>> '{detail,record,judging}' = p_record ->> 'judging'
           and r.subject <> v_subject order by e.id limit 1;
        if v_other is not null then
            raise exception 'judging % is about % already, not %: %', p_record ->> 'judging', v_other, v_subject, p_record;
        end if;
        select e.id into v_recorded
          from spawn_events e
         where e.session_id = 'session_control' and e.kind #>> '{detail,record,judging}' = p_record ->> 'judging'
           and case p_record ->> 'type'
               when 'task.gated' then
                   e.kind #>> '{detail,record,type}' in ('task.gated', 'task.aborted')
                   and (p_record ->> 'verdict' is distinct from 'stale'
                        or e.kind #>> '{detail,record,verdict}' is distinct from 'accepted')
               when 'task.landed' then e.kind #>> '{detail,record,type}' = 'task.landed'
               when 'source.push_no_verdict' then
                   e.kind #>> '{detail,record,type}' in ('source.moved', 'source.push_refused', 'source.push_no_verdict')
               else e.kind #>> '{detail,record,type}' in ('source.moved', 'source.push_refused')
               end order by coalesce(e.kind #>> '{detail,record,verdict}', '') = coalesce(p_record ->> 'verdict', '') desc, e.id
         limit 1;
        if v_recorded is not null then
            return v_recorded;
        end if;
    end if;
    -- Main of a source red on a check (docs/fleet-architecture.md §10.3, "Main is red").
    if p_record ->> 'type' = 'source.main_red' then
        if coalesce(p_record ->> 'source', '') = '' or coalesce(p_record ->> 'main', '') = ''
           or coalesce(p_record ->> 'scenario', '') !~ '^check-[^/[:space:]]+\.sh$'
           or jsonb_typeof(p_record -> 'failures') is distinct from 'array' or jsonb_array_length(p_record -> 'failures') = 0
           or jsonb_typeof(p_record -> 'task') is distinct from 'number' then
            raise exception 'a source.main_red names its source, main, check, failures and task: %', p_record;
        end if;
        p_record := p_record || jsonb_build_object('alert', not exists (
            select 1 from mission_source_reds r
             where r.source = p_record ->> 'source' and r.scenario = p_record ->> 'scenario'));
    end if;
    if p_record ->> 'type' = 'source.main_probe' then
        if jsonb_typeof(p_record -> 'probe_ms') is distinct from 'number' or (p_record ->> 'probe_ms')::numeric < 1
           or jsonb_typeof(p_record -> 'task') is distinct from 'number' then
            raise exception 'a source.main_probe names its task and probe_ms: %', p_record;
        end if;
        -- Source-level due guard over the source's red episodes on the probed main (commit-mapped, objective 177).
        if not exists (
            with reds as (
                select max(r.red_ms) as last_red_ms
                  from mission_source_reds r
                 where r.source = p_record ->> 'source'
                   -- Both through the commit map (objective 177): a red main recorded before a history rewrite is its new commit.
                   and coalesce(spawn_commit_now(r.main), r.main)
                       = coalesce(spawn_commit_now(p_record ->> 'main'), p_record ->> 'main')), probe_ledger as (
                select probed_ms, probed_candidates
                  from mission_source_red_probes
                 where source = p_record ->> 'source')
            select 1
              from reds
              left join probe_ledger on true
             where reds.last_red_ms is not null and (spawn_now_ms() - greatest(reds.last_red_ms,
                                   coalesce(probe_ledger.probed_ms, reds.last_red_ms)) >= (p_record ->> 'probe_ms')::numeric
                    -- Issue #373: a candidate SHA this source's probe ledger has never recorded is due immediately, whatever the.
                    or (coalesce(p_record ->> 'candidate', '') <> ''
                        -- Parenthesize the `?` operand.
                        and not coalesce(probe_ledger.probed_candidates, '[]'::jsonb) ? (p_record ->> 'candidate')))) then
            raise exception 'no probe of % is due', p_record ->> 'source';
        end if;
    end if;
    if p_record ->> 'type' = 'source.main_green' then
        if not exists (select 1 from mission_source_reds r
                        where r.source = p_record ->> 'source' and r.scenario = p_record ->> 'scenario') then
            raise exception '% is not red on %', p_record ->> 'source', p_record ->> 'scenario';
        end if;
        p_record := p_record || (select jsonb_build_object('since_ms', r.since_ms, 'red_main', r.main)
                                   from mission_source_reds r
                                  where r.source = p_record ->> 'source' and r.scenario = p_record ->> 'scenario');
    end if;
    -- The integrator cancels one kind of task.
    if p_record ->> 'type' = 'task.cancelled' then
        -- In flight: for a yield, a task being worked again (not one whose gate runs now).
        if not exists (
            select 1 from mission_tasks
             where id = (p_record ->> 'id')::bigint and objective is not null and (state in ('assigned', 'delivered', 'revise')
                    or (state = 'reported' and p_record ->> 'yielded' is distinct from 'true'
                        and jsonb_typeof(p_record -> 'solved') = 'number'))) then
            raise exception 'the integrator cancels only an objective''s task in flight, not task %', p_record ->> 'id';
        end if;
        -- Two kinds: the yield of a slot (out of attempts), and an objective already solved on the base.
        if p_record ->> 'yielded' is distinct from 'true' then
            if jsonb_typeof(p_record -> 'solved') is distinct from 'number' or not exists (
                select 1 from spawn_events e
                 where e.id = (p_record ->> 'solved')::bigint and e.session_id = 'session_control'
                   and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
                   and e.kind -> 'detail' -> 'record' ->> 'task' = p_record ->> 'id') then
                raise exception 'the integrator cancels task % only as a yield or as an objective solved on the base',
                                p_record ->> 'id';
            end if;
        end if;
        p_record := p_record || jsonb_build_object('by', 'spawn-integrate');
    end if;
    -- A halt that says what moved it names the source and both commits, so `spawn mission moved` can tell this halt from any other and.
    if p_record ->> 'type' = 'mission.halted' and p_record ? 'cause' then
        if p_record ->> 'cause' is distinct from 'main_moved' or coalesce(p_record ->> 'source', '') = ''
           or coalesce(p_record ->> 'from', '') = '' or coalesce(p_record ->> 'to', '') = '' then
            raise exception 'a halt on a moved main names cause main_moved, the source and both commits: %', p_record;
        end if;
    end if;
    -- An objective solved on the base.
    if p_record ->> 'type' = 'objective.solved' then
        if coalesce(p_record ->> 'objective', '') !~ '^[0-9]{1,6}$' or coalesce(p_record ->> 'scenario', '') = ''
           or coalesce(p_record ->> 'base', '') = '' then
            raise exception 'an objective.solved names its objective, scenario and base: %', p_record;
        end if;
    end if;
    -- An overrun names what it measured: its reason, its tool calls and the budget it ran past (the mission's, as it was).
    if p_record ->> 'type' = 'task.over_budget' and (coalesce(p_record ->> 'reason', '') = ''
            or jsonb_typeof(p_record -> 'tool_calls') is distinct from 'number'
            or jsonb_typeof(p_record -> 'budget') is distinct from 'object') then
        raise exception 'a task.over_budget names its reason, tool_calls and budget: %', p_record;
    end if;
    -- Upstream origin/main sync (PR-1 SSOT read side) advances unhalted mission baselines without an owner request.
    if p_record ->> 'type' = 'source.moved' and p_record ->> 'by' = 'upstream' then
        if coalesce(p_record ->> 'source', '') = '' or coalesce(p_record ->> 'from', '') = ''
           or coalesce(p_record ->> 'to', '') = '' then
            raise exception 'an upstream source.moved names source, from and to: %', p_record using errcode = '22023';
        end if;
        p_record := p_record || jsonb_build_object('missions', (
            select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
              from mission_missions m
             where m.sources ->> 0 = p_record ->> 'source'
               and spawn_commit_now(m.baseline) = spawn_commit_now(p_record ->> 'from') and m.halted is null),
            'without_baseline', (
            select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
              from mission_missions m
             where m.sources ->> 0 = p_record ->> 'source' and m.baseline is null and m.halted is null));
        return spawn_control_record(p_record);
    end if;
    -- The outcome of an owner's landing names its request.
    if p_record ->> 'type' in ('source.moved', 'source.push_refused') then
        if coalesce(p_record ->> 'request', '') !~ '^[0-9]{1,18}$' then
            raise exception 'an owner landing''s outcome names its request: %', p_record;
        end if;
        select e.kind -> 'detail' -> 'record' into v_request
          from spawn_events e
         where e.id = (p_record ->> 'request')::bigint
           and e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.push_requested';
        if v_request is null then
            raise exception 'no owner landing request %', p_record ->> 'request';
        end if;
        if exists (
            select 1 from spawn_events o
             where o.session_id = 'session_control' and o.event_name = 'control.recorded'
               and o.kind -> 'detail' -> 'record' ->> 'type' in ('source.push_requested', 'source.push_refused', 'source.moved')
               and o.kind -> 'detail' -> 'record' ->> 'request' = p_record ->> 'request') then
            raise exception 'the owner landing request % has its outcome already', p_record ->> 'request';
        end if;
        if p_record ->> 'type' = 'source.moved' then
            if p_record ->> 'source' is distinct from v_request ->> 'source'
               or p_record ->> 'from' is null or p_record ->> 'to' is null then
                raise exception 'a source.moved names the request''s source %, from and to: %',
                                v_request ->> 'source', p_record;
            end if;
            p_record := p_record || jsonb_build_object('by', 'human', 'missions', (
                select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
                  from mission_missions m
                 where m.sources ->> 0 = p_record ->> 'source'
                   and spawn_commit_now(m.baseline) = spawn_commit_now(p_record ->> 'from') and m.halted is null),
                -- No baseline yet: a gate of theirs judging against the old main would make it their first one, and halt them at the.
                'without_baseline', (
                select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
                  from mission_missions m
                 where m.sources ->> 0 = p_record ->> 'source' and m.baseline is null and m.halted is null));
        else
            if coalesce(p_record ->> 'reason', '') = '' then
                raise exception 'a source.push_refused names its reason: %', p_record;
            end if;
            p_record := p_record || jsonb_build_object('source', v_request ->> 'source', 'commit', v_request ->> 'commit');
        end if;
        return spawn_control_record(p_record);
    end if;
    -- A hold past its bound ends by this record alone, and only the active hold of its source, once the database's clock has reached its.
    if p_record ->> 'type' = 'source.hold_expired' then
        select * into v_hold from mission_source_holds where source = p_record ->> 'source';
        if v_hold.hold is null or v_hold.hold::text is distinct from p_record ->> 'hold' then
            raise exception 'hold % is not the active hold of %', p_record ->> 'hold', p_record ->> 'source';
        end if;
        if spawn_now_ms() < v_hold.expires_ms then
            raise exception 'hold % on % expires at %, not before', v_hold.hold, v_hold.source, v_hold.expires_ms;
        end if;
        return spawn_control_record(p_record || jsonb_build_object('expires_ms', v_hold.expires_ms,
            'waiting', (select coalesce(jsonb_agg(k.id order by k.id), '[]'::jsonb)
                          from mission_tasks k
                         where k.state = 'landing' and k.held_by = v_hold.hold)));
    end if;
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' not in ('accepted', 'rejected', 'conflict', 'incompatible',
                                          'aborted', 'stale', 'no_room', 'host_fault') then
        raise exception 'unknown gate verdict %', p_record ->> 'verdict';
    end if;
    -- A verdict says what it is about (objective 035).
    if p_record ->> 'type' = 'task.gated' and p_record ? 'class' and p_record ->> 'class' is distinct from (
           case when p_record ->> 'verdict' in ('accepted', 'rejected', 'conflict', 'incompatible') then 'code'
                when p_record ->> 'verdict' in ('aborted', 'host_fault', 'no_room') then 'infrastructure'
                when p_record ->> 'verdict' = 'stale' then 'superseded' end) then
        raise exception 'a % verdict is not of class %', p_record ->> 'verdict', p_record ->> 'class';
    end if;
    -- A host fault names its evidence (§14).
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'host_fault'
       and (coalesce(p_record ->> 'evidence', '') not in ('failures', 'server_log', 'base_disagrees', 'gate', 'cannot_judge',
                                                          'sandbox_never_started', 'main_red', 'test_server_never_started',
                                                          'validator_defect', 'abandoned', 'load_sensitive',
                                                          'load_sensitive_parked', 'gate_evidence_gap', 'memory_limit')
            or jsonb_typeof(p_record -> 'backoff_ms') is distinct from 'number'
            or (p_record ->> 'evidence' = 'memory_limit'
                and (coalesce(p_record ->> 'scope', '') = ''
                     or jsonb_typeof(p_record -> 'memory_max') is distinct from 'number'
                     or jsonb_typeof(p_record -> 'oom_kills') is distinct from 'number'
                     or (p_record ->> 'oom_kills')::numeric <= 0))
            or (p_record ->> 'evidence' = 'gate_evidence_gap'
                and (coalesce(p_record ->> 'missing_evidence', '') = ''
                     or jsonb_typeof(p_record -> 'missing_evidence') is distinct from 'string'))
            or (p_record ->> 'evidence' in ('failures', 'server_log')
                and (case when jsonb_typeof(p_record -> 'failures') = 'array'
                          then jsonb_array_length(p_record -> 'failures') else 0 end = 0
                     or (p_record ->> 'evidence' = 'server_log' and case when jsonb_typeof(p_record -> 'crash') = 'array'
                                  then jsonb_array_length(p_record -> 'crash') else 0 end = 0)))
            or (p_record ->> 'evidence' = 'base_disagrees' and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or jsonb_typeof(p_record -> 'exits') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'exits') <> 2 or p_record -> 'exits' ->> 0 is distinct from '1'
                     or p_record -> 'exits' ->> 1 is distinct from '0'
                     or jsonb_typeof(p_record -> 'base_disagrees') is distinct from 'number'
                     or jsonb_typeof(p_record -> 'alert') is distinct from 'boolean'
                     or p_record ->> 'escalate' is distinct from 'false' or (p_record ? 'setup_s'
                         and jsonb_typeof(p_record -> 'setup_s') is distinct from 'number')))
            or (p_record ->> 'evidence' = 'gate' and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or coalesce(p_record -> 'fact' ->> 'on', '') not in ('base', 'candidate and base')))
            or (p_record ->> 'evidence' = 'validator_defect'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or p_record -> 'fact' ->> 'on' is distinct from 'candidate and base'
                     or jsonb_typeof(p_record -> 'validator_defects') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'validator_defects') = 0 or exists (select 1
                                  from jsonb_array_elements(p_record -> 'validator_defects') d
                                 where jsonb_typeof(d) <> 'string' or d #>> '{}' !~ '^[^/[:space:]]+\.sh$')))
            or (p_record ->> 'evidence' = 'cannot_judge' and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or jsonb_typeof(p_record -> 'escalate') is distinct from 'boolean'))
            -- A regression gate.sh found load-sensitive (like for like), and the bound's second one for the same pushed commit (parked).
            or (p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or coalesce(p_record ->> 'pushed', '') !~ '^[0-9a-f]{7,64}$'
                     or jsonb_typeof(p_record -> 'escalate') is distinct from 'boolean'
                     or jsonb_typeof(p_record -> 'sensitive') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'sensitive') = 0 or exists (select 1
                                  from jsonb_array_elements(p_record -> 'sensitive') d
                                 where jsonb_typeof(d) <> 'string' or d #>> '{}' !~ '^[^/[:space:]]+\.sh$')
                     or (p_record ->> 'evidence' = 'load_sensitive_parked' and (p_record ->> 'parked' is distinct from 'true'
                              or p_record ->> 'escalate' is distinct from 'true'))))
            or (p_record ->> 'evidence' = 'sandbox_never_started' and (coalesce(p_record -> 'fact' ->> 'scenario', '') = ''
                     or p_record -> 'fact' ->> 'on' is distinct from 'sandbox'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'never started'
                     or coalesce(p_record -> 'fact' ->> 'tree', '') not in ('candidate', 'base', 'gate')))
            or (p_record ->> 'evidence' = 'test_server_never_started'
                and (p_record -> 'fact' ->> 'scenario' is distinct from 'test server'
                     or p_record -> 'fact' ->> 'on' is distinct from 'test server'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'never started'
                     or coalesce(p_record -> 'fact' ->> 'tree', '') not in ('gate', 'candidate')))
            or (p_record ->> 'evidence' = 'abandoned' and (p_record -> 'fact' ->> 'on' is distinct from 'runner'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'no status')) or (p_record ->> 'evidence' = 'main_red'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^check-[^/[:space:]]+\.sh$'
                     or p_record -> 'fact' ->> 'on' is distinct from 'main'
                     or jsonb_typeof(p_record -> 'fact' -> 'failures') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'fact' -> 'failures') = 0))) then
        raise exception 'a host_fault verdict names its evidence, its facts and backoff_ms: %', p_record;
    end if;
    -- No room to judge names what it measured.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'no_room' and ((p_record ? 'check'
             and (coalesce(p_record ->> 'check', '') not in ('disk', 'memory', 'database')
                  or coalesce(p_record ->> 'measured', '') = '' or coalesce(p_record ->> 'threshold', '') = ''))
            or (coalesce(p_record ->> 'check', 'disk') = 'disk'
                and (jsonb_typeof(p_record -> 'free_kb') is distinct from 'number' or p_record ->> 'tmpdir' is null))) then
        raise exception 'a no_room verdict names its check, measured and threshold, and a disk one free_kb and tmpdir: %',
                        p_record;
    end if;
    -- The gate runs for minutes: the task may have been closed meanwhile. A verdict only moves work that is still waiting for it.
    if p_record ->> 'type' like 'task.%' and not exists (
        select 1 from mission_tasks
         where id = (p_record ->> 'id')::bigint and state = any (case p_record ->> 'type'
                              when 'task.landed' then array['landing']
                              when 'task.held' then array['landing']
                              when 'task.aborted' then array['delivered']
                              when 'task.over_budget' then array['delivered']
                              when 'task.cancelled' then
                                  case when jsonb_typeof(p_record -> 'solved') = 'number'
                                       then array['assigned', 'delivered', 'revise', 'reported']
                                       else array['assigned', 'delivered', 'revise'] end
                              else array['reported', 'accepted', 'landing'] end)) then
        raise exception 'task % is not waiting for %', p_record ->> 'id', p_record ->> 'type';
    end if;
    -- A delivered task whose node's return is being published (AR-5C, spawn_remote_return_locks) is not closed under it (55000).
    if v_rec_type in ('task.cancelled', 'task.aborted', 'task.over_budget')
       and exists (select 1 from spawn_remote_return_locks where task_id = v_rec_id) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            v_rec_id using errcode = '55000';
    end if;
    -- A landing that waits behind the active hold of its mission's source.
    if p_record ->> 'type' = 'task.held' then
        select h.* into v_hold
          from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          join mission_source_holds h on h.source = m.sources ->> 0
         where k.id = (p_record ->> 'id')::bigint;
        if v_hold.hold is null or v_hold.hold::text is distinct from p_record ->> 'hold'
           or v_hold.source is distinct from p_record ->> 'source' then
            raise exception 'hold % is not the active hold on task %''s source %',
                            p_record ->> 'hold', p_record ->> 'id', p_record ->> 'source';
        end if;
    end if;
    if p_record ->> 'type' = 'task.held' and exists (
        select 1 from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_record ->> 'id'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.held'
           and e.kind -> 'detail' -> 'record' ->> 'hold' = p_record ->> 'hold') then
        return null;
    end if;
    -- Leaving `landing` via `task.gated` requires holding L1 (`spawn_landing_hold`, 1399957337) and matching the task's
    -- current revision; late or duplicate verdicts without L1 (or on another revision, or non-leaving verdicts) are
    -- idempotently ignored so they cannot move `landing -> revise` behind an active lander and unlock normal cancel.
    if p_record ->> 'type' = 'task.gated' and exists (
        select 1 from mission_tasks where id = (p_record ->> 'id')::bigint and state = 'landing') then
        if p_record ->> 'verdict' not in ('stale', 'rejected', 'conflict', 'incompatible')
           or not exists (
               select 1 from mission_tasks
                where id = (p_record ->> 'id')::bigint and revisions::text = p_record ->> 'revision')
           or not exists (
               select 1 from pg_locks
                where locktype = 'advisory' and pid = pg_backend_pid() and granted
                  and classid = 0 and objid = 1399957337 and objsubid = 1) then
            select e.id into v_recorded
              from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated'
               and (e.kind -> 'detail' -> 'record' ->> 'id') = p_record ->> 'id'
               and (e.kind -> 'detail' -> 'record' ->> 'verdict') = 'accepted'
             order by e.session_seq desc
             limit 1;
            return v_recorded;
        end if;
    end if;
    -- A verdict names the revision of the report it judged (the task's `revisions` when the gate began).
    if p_record ->> 'type' = 'task.gated' and not exists (
        select 1 from mission_tasks
         where id = (p_record ->> 'id')::bigint and revisions::text = p_record ->> 'revision') then
        raise exception 'task % is not at the revision the verdict judged (%)',
                        p_record ->> 'id', coalesce(p_record ->> 'revision', 'none named');
    end if;
    -- A gate accepts only a task of a mission with a gate.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'accepted' and not exists (
        select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = (p_record ->> 'id')::bigint and m.gate is not null) then
        raise exception 'task % is of a mission with no gate: no gate''s acceptance lands it', p_record ->> 'id';
    end if;
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'accepted' and exists (
        select 1 from coord_contracts cc where cc.task = (p_record ->> 'id')::bigint) then
        if coalesce(trim(p_record ->> 'verifier'), '') = '' or coalesce(trim(p_record ->> 'verifier_digest'), '') = ''
           or coalesce(trim(p_record ->> 'handoff_digest'), '') = '' or coalesce(trim(p_record ->> 'handoff_commit'), '') = ''
           or coalesce(trim(p_record ->> 'attestation_signature'), '') = '' then
            raise exception 'contracted task % cannot accept gate verdict without verifier, verifier_digest, handoff_digest, handoff_commit, and attestation_signature',
                            p_record ->> 'id';
        end if;
    end if;
    -- A landing moves the baseline of the other missions on its source whose baseline was its `from` (they saw the same main), never a.
    if p_record ->> 'type' = 'task.landed' then
        p_record := p_record || jsonb_build_object('missions', (
            select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
              from mission_missions m
              join mission_missions own on m.sources ->> 0 = own.sources ->> 0 and m.id <> own.id
              join mission_tasks k on k.mission_id = own.id
             where k.id = (p_record ->> 'id')::bigint and spawn_commit_now(m.baseline) = spawn_commit_now(p_record ->> 'from')
               and m.halted is null));
    end if;
    -- A done mission's work still lands, but nothing new comes for it.
    select k.mission_id into v_mission
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.id = (p_record ->> 'id')::bigint and m.state = 'done'
       and p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'stale';
    if v_mission is not null then
        select count(*) into v_stale
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and x.r ->> 'id' = p_record ->> 'id' and x.r ->> 'type' = 'task.gated' and x.r ->> 'verdict' = 'stale'
           and e.session_seq > (
               select max(c.session_seq) from spawn_events c
                where c.session_id = 'session_control' and c.event_name = 'control.recorded'
                  and c.kind -> 'detail' -> 'record' ->> 'id' = v_mission::text
                  and c.kind -> 'detail' -> 'record' ->> 'type' = 'mission.closed');
        if v_stale >= 2 then
            return spawn_control_record(jsonb_build_object('type', 'task.aborted', 'id', (p_record ->> 'id')::bigint,
                'reason', format('the landing went stale %s times after mission %s was done', v_stale + 1, v_mission))
                || jsonb_strip_nulls(jsonb_build_object('judging', p_record -> 'judging')));
        end if;
    end if;
    v_recorded := spawn_control_record(p_record);
    -- A verdict that sends work back to a task the closure rule does not let take new work (a closed mission's, a retired resident's).
    if p_record ->> 'type' = 'task.gated' and not exists (
        select 1 from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          left join mission_residents r on r.agent_id = k.agent_id
         where k.id = (p_record ->> 'id')::bigint
           and spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state)) then
        perform spawn_control_record(jsonb_build_object(
            'type', 'task.cancelled', 'id', (p_record ->> 'id')::bigint, 'by', 'spawn-integrate'));
    end if;
    return v_recorded;
end $$;

-- Inner body of `spawn_landing_hold` (owner only): keeps L0 (`spawn_lock_migrate_shared`)
-- outside the caller's `EXCEPTION` subtransaction so `lock_order_guard` verifies unconditional L0.
create or replace function spawn_landing_hold_body(p_task bigint) returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not land work', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    if exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'landing')
       and spawn_task_may_move(p_task, 'landing') then
        return true;
    end if;
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'landing')
       and not spawn_task_may_move(p_task, 'landing') then
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', p_task, 'by', 'spawn-integrate'));
    end if;
    return false;
end $$;

-- The integrator's hold on one landing (owner only).
create or replace function spawn_landing_hold(p_task bigint) returns boolean language plpgsql security definer as $$
declare
    v_held boolean;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not land work', session_user using errcode = '42501';
    end if;
    perform pg_advisory_lock(1399957337);
    begin
        v_held := spawn_landing_hold_body(p_task);
    exception
        when query_canceled or assert_failure then
            perform pg_advisory_unlock(1399957337);
            raise;
        when others then
            perform pg_advisory_unlock(1399957337);
            raise;
    end;
    if not v_held then
        perform pg_advisory_unlock(1399957337);
    end if;
    return v_held;
end $$;

create or replace function spawn_landing_release() returns void language plpgsql security definer as $$
begin
    perform pg_advisory_unlock(1399957337);
end $$;

-- The owner's hold on a mission source (docs/fleet-architecture.md §10.3, "Landing.
create or replace function spawn_source_holdable(p_source text) returns void language plpgsql as $$
begin
    if not spawn_source_allowed(p_source) then
        raise exception 'a source is an absolute path or an https:// or ssh:// URL, not %',
            coalesce(p_source, 'null') using errcode = '22023';
    end if;
    if not exists (select 1 from mission_missions where sources ->> 0 = p_source) then
        raise exception 'no mission names % as its source: nothing lands there to hold', p_source using errcode = '22023';
    end if;
    if p_source not like '/%' then
        raise exception '% is remote: nothing lands there to hold', p_source using errcode = '22023';
    end if;
end $$;

-- Take the integrator's landing lock (spawn_landing_hold's) for an owner's hold on `p_source` (owner only).
create or replace function spawn_source_hold_lock(p_source text) returns void language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner holds a source' using errcode = '42501';
    end if;
    perform spawn_source_holdable(p_source);
    perform pg_advisory_lock(1399957337);
end $$;

-- Record the owner's hold on `p_source` (owner only, under the landing lock taken by spawn_source_hold_lock).
create or replace function spawn_source_hold(p_source text, p_main text, p_bound_s integer, p_reason text)
returns jsonb language plpgsql security definer as $$
declare
    v_renews bigint;
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner holds a source' using errcode = '42501';
    end if;
    perform spawn_source_holdable(p_source);
    if not exists (select 1 from pg_locks
                    where locktype = 'advisory' and pid = pg_backend_pid() and granted
                      and classid = 0 and objid = 1399957337 and objsubid = 1) then
        raise exception 'a hold is recorded under the landing lock (spawn_source_hold_lock)';
    end if;
    if coalesce(p_main, '') !~ '^[0-9a-f]{40}([0-9a-f]{24})?$' then
        raise exception 'a hold names the source''s main as a full commit id, not %',
            coalesce(p_main, 'null') using errcode = '22023';
    end if;
    if p_bound_s is null or p_bound_s < 1 or p_bound_s > 86400 then
        raise exception 'SPAWN_SOURCE_HOLD_SECS is a whole number of seconds from 1 to 86400, not %',
            coalesce(p_bound_s::text, 'null') using errcode = '22023';
    end if;
    if length(p_reason) > 500 then
        raise exception 'a hold''s reason is at most 500 characters, not %', length(p_reason) using errcode = '22023';
    end if;
    select hold into v_renews from mission_source_holds where source = p_source;
    v_id := spawn_control_record(jsonb_build_object('type', 'source.held', 'source', p_source, 'main', p_main, 'by', 'human',
        'bound_s', p_bound_s, 'renews', v_renews) || case when p_reason is null then '{}'::jsonb
                else jsonb_build_object('reason', p_reason) end);
    return (select jsonb_build_object('hold', h.hold, 'source', h.source, 'main', h.main,
                                      'expires_ms', h.expires_ms, 'renews', v_renews)
              from mission_source_holds h where h.source = p_source and h.hold = v_id);
end $$;

-- The owner releases the active hold on `p_source` (owner only).
create or replace function spawn_source_release(p_source text) returns jsonb language plpgsql security definer as $$
declare
    v_hold bigint;
    v_waiting jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner releases a source' using errcode = '42501';
    end if;
    select hold into v_hold from mission_source_holds where source = p_source;
    if v_hold is null then
        return jsonb_build_object('source', p_source, 'released', null, 'waiting', '[]'::jsonb);
    end if;
    select coalesce(jsonb_agg(k.id order by k.id), '[]'::jsonb) into v_waiting
      from mission_tasks k where k.state = 'landing' and k.held_by = v_hold;
    perform spawn_control_record(jsonb_build_object(
        'type', 'source.released', 'source', p_source, 'hold', v_hold, 'by', 'human'));
    return jsonb_build_object('source', p_source, 'released', v_hold, 'waiting', v_waiting);
end $$;

-- The records that end a hold, by source, found without reading the rest of the stream.
create index if not exists spawn_events_hold_end on spawn_events ((kind -> 'detail' -> 'record' ->> 'source'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('source.released', 'source.hold_expired');

-- A task's (or a mission's) records in the control stream, found without reading the rest.
create index if not exists spawn_events_control_record on spawn_events ((kind -> 'detail' -> 'record' ->> 'id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';
create index if not exists spawn_events_control_record_id_type
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'id'), (kind -> 'detail' -> 'record' ->> 'type'), session_seq desc)
    where session_id = 'session_control' and event_name = 'control.recorded';
drop index if exists spawn_events_control_task_gated_non_accepted;
create index if not exists spawn_events_control_task_gated_id_verdict
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'id'), (kind -> 'detail' -> 'record' ->> 'verdict'), session_seq desc)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type') = 'task.gated';
create index if not exists spawn_events_control_task_gated_verdict
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'verdict'), recorded_at_ms, session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type') = 'task.gated';
create index if not exists spawn_events_control_model_finals
    on spawn_events (id)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type') = 'execution.interrupted'
      and (kind -> 'detail' -> 'record' ->> 'path') = 'final'
      and (kind -> 'detail' -> 'record' ->> 'cause') in ('model_error', 'model_unavailable');
-- Consolidated control-record index by `(type, session_seq)` replacing redundant single/few-type partial indexes.
create index if not exists spawn_events_control_type_seq
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'type'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';
-- Targeted partials preserved where ordering (`recorded_at_ms`), multi-type `session_seq`, or escalation selectivity matters.
create index if not exists spawn_events_host_storage on spawn_events (recorded_at_ms)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage';
create index if not exists spawn_events_host_core_lines on spawn_events (recorded_at_ms)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.core_lines';
create index if not exists spawn_events_admission on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('admission.waiting', 'admission.admitted');
create index if not exists spawn_events_control_source_away on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('alert.fired', 'alert.cleared')
      and kind -> 'detail' -> 'record' ->> 'kind' = 'source_away';
create index if not exists spawn_events_gate_room on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'no_room'
      and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';
create index if not exists spawn_events_gate_host_fault on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
      and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';
create index if not exists spawn_events_gate_base_disagrees on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
      and kind -> 'detail' -> 'record' ->> 'evidence' = 'base_disagrees'
      and kind -> 'detail' -> 'record' ->> 'alert' = 'true';
drop index if exists
    spawn_events_source_push, spawn_events_objective_solved,
    spawn_events_host_disk, spawn_events_host_envelope, spawn_events_host_storage_bytes,
    spawn_events_landing, spawn_events_backup, spawn_events_alert, spawn_events_source_moved;

-- The loop's own records, owner only, folded into no table.
create or replace function spawn_host_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
    v_cause text := p_record ->> 'cause';
    v_path text := p_record ->> 'path';
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record host facts', session_user using errcode = '42501';
    end if;
    if v_type is null then
        raise exception 'a host record has a type';
    end if;
    if v_type = 'host.disk' then
        if p_record ->> 'state' not in ('low', 'recovered') or p_record ->> 'path' is null
           or jsonb_typeof(p_record -> 'free_bytes') is distinct from 'number' then
            raise exception 'a host.disk record has a path, free_bytes and state low or recovered: %', p_record;
        end if;
    elsif v_type = 'host.envelope' then
        if p_record ->> 'state' not in ('systemd', 'unavailable', 'off') then
            raise exception 'a host.envelope record has state systemd, unavailable or off: %', p_record;
        end if;
        if p_record ->> 'state' = 'systemd'
           and (coalesce(p_record ->> 'slice', '') = ''
                or jsonb_typeof(p_record -> 'memory_high') is distinct from 'number'
                or jsonb_typeof(p_record -> 'memory_max') is distinct from 'number'
                or jsonb_typeof(p_record -> 'cpu_weight') is distinct from 'number'
                or jsonb_typeof(p_record -> 'execution_memory_high') is distinct from 'number'
                or jsonb_typeof(p_record -> 'execution_memory_max') is distinct from 'number'
                or jsonb_typeof(p_record -> 'execution_memory_swap_max') is distinct from 'number'
                or jsonb_typeof(p_record -> 'gate_memory_high') is distinct from 'number'
                or jsonb_typeof(p_record -> 'gate_memory_max') is distinct from 'number'
                or jsonb_typeof(p_record -> 'gate_memory_swap_max') is distinct from 'number') then
            raise exception 'a host.envelope systemd record names slice and every limit in bytes: %', p_record;
        end if;
        if p_record ->> 'state' = 'unavailable' and coalesce(p_record ->> 'error', '') = '' then
            raise exception 'a host.envelope unavailable record names error: %', p_record;
        end if;
    elsif v_type = 'admission.waiting' then
        if p_record ->> 'kind' not in ('execution', 'gate')
           or p_record ->> 'measure' not in ('slice', 'host')
           or jsonb_typeof(p_record -> 'envelope_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'measured_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'threshold_bytes') is distinct from 'number'
           or (p_record ->> 'kind' = 'execution'
               and (coalesce(p_record ->> 'agent_id', '') = ''
                    or coalesce(p_record ->> 'session_id', '') = ''
                    or jsonb_typeof(p_record -> 'command_id') is distinct from 'number'))
           or (p_record ->> 'kind' = 'gate'
               and jsonb_typeof(p_record -> 'task') is distinct from 'number') then
            raise exception 'an admission.waiting record names kind, subject, measure, envelope_bytes, measured_bytes and threshold_bytes: %', p_record;
        end if;
    elsif v_type = 'admission.admitted' then
        if p_record ->> 'kind' not in ('execution', 'gate')
           or jsonb_typeof(p_record -> 'envelope_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'waited_ms') is distinct from 'number'
           or (p_record ->> 'waited_ms')::numeric < 0
           or (p_record ->> 'kind' = 'execution'
               and (coalesce(p_record ->> 'agent_id', '') = ''
                    or coalesce(p_record ->> 'session_id', '') = ''
                    or jsonb_typeof(p_record -> 'command_id') is distinct from 'number'))
           or (p_record ->> 'kind' = 'gate'
               and jsonb_typeof(p_record -> 'task') is distinct from 'number') then
            raise exception 'an admission.admitted record names kind, subject, envelope_bytes and waited_ms: %', p_record;
        end if;
    elsif v_type = 'host.storage' then
        -- What the transcript archive and Claude Code's own transcripts hold, sampled by the loop at its start and hourly.
        if jsonb_typeof(p_record -> 'archive_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'archive_files') is distinct from 'number'
           or jsonb_typeof(p_record -> 'projects_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'projects_files') is distinct from 'number' then
            raise exception 'a host.storage record has archive_bytes, archive_files, projects_bytes and projects_files: %', p_record;
        end if;
    elsif v_type = 'host.core_lines' then
        -- The Core lines figures' values, sampled by the loop at its start and hourly (objective 090): {<figure key>: <value>}.
        if jsonb_typeof(p_record -> 'values') is distinct from 'object' then
            raise exception 'a host.core_lines record has values, an object: %', p_record;
        end if;
    elsif v_type = 'host.storage_bytes' then
        -- The real bytes on disk of each storage source, read daily by the loop outside every owner hold (objective 180).
        if jsonb_typeof(p_record -> 'sources') is distinct from 'object'
           or not exists (select 1 from jsonb_each(p_record -> 'sources')) or exists (
               select 1 from jsonb_each(p_record -> 'sources') s(name, source)
                where s.name = '' or jsonb_typeof(s.source) is distinct from 'object' or not coalesce(
                          jsonb_typeof(s.source -> 'bytes') is not distinct from 'number'
                              and (s.source ->> 'bytes')::numeric >= 0 and s.source -> 'not_measured' is null
                          or jsonb_typeof(s.source -> 'not_measured') is not distinct from 'string'
                              and s.source -> 'bytes' is null, false)) then
            raise exception 'a host.storage_bytes record has sources, each with bytes (a number from 0) or not_measured (why): %', p_record;
        end if;
    elsif v_type = 'host.judge' then
        if p_record ->> 'judge' is null or p_record ->> 'state' is null or p_record ->> 'state' not in ('down', 'up') then
            raise exception 'a host.judge record names its judge and a state down or up: %', p_record;
        end if;
        if p_record ->> 'state' = 'down' and (jsonb_typeof(p_record -> 'error') is distinct from 'string'
                or jsonb_typeof(p_record -> 'first_failed_ms') is distinct from 'number') then
            raise exception 'a host.judge down record says the call''s error and first_failed_ms: %', p_record;
        end if;
        if p_record ->> 'state' = 'up' and jsonb_typeof(p_record -> 'failed_calls') is distinct from 'number' then
            raise exception 'a host.judge up record counts failed_calls: %', p_record;
        end if;
    elsif v_type = 'host.gc' then
        if jsonb_typeof(p_record -> 'dry_run') is distinct from 'boolean'
           or jsonb_typeof(p_record -> 'active_bridges') is distinct from 'number'
           or jsonb_typeof(p_record -> 'stale_shards') is distinct from 'number'
           or jsonb_typeof(p_record -> 'expired_queue_leases') is distinct from 'number'
           or jsonb_typeof(p_record -> 'deleted_queue_rows') is distinct from 'number'
           or jsonb_typeof(p_record -> 'deleted_remote_jobs') is distinct from 'number' then
            raise exception 'a host.gc record requires dry_run (boolean) and numeric sweep counts: %', p_record
                using errcode = '22023';
        end if;
    elsif v_type = 'host.messages_marked' then
        if jsonb_typeof(p_record -> 'started_at_ms') is distinct from 'number' then
            raise exception 'a host.messages_marked record has started_at_ms: %', p_record;
        end if;
        -- The first such loop is what it says: a later start records nothing and answers the first record.
        if exists (select 1 from spawn_events
                    where session_id = 'session_control' and event_name = 'control.recorded'
                      and kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked') then
            return (select min(id) from spawn_events
                     where session_id = 'session_control' and event_name = 'control.recorded'
                       and kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked');
        end if;
    elsif v_type = 'host.loop_started' then
        if p_record ->> 'boot_id' is null or jsonb_typeof(p_record -> 'started_at_ms') is distinct from 'number' then
            raise exception 'a host.loop_started record has a boot_id and started_at_ms: %', p_record;
        end if;
    elsif v_type = 'self_heal.triggered' then
        if p_record ->> 'fingerprint' is null or p_record ->> 'kind' is null
           or p_record ->> 'action' is null
           or jsonb_typeof(p_record -> 'at_ms') is distinct from 'number' then
            raise exception 'a self_heal.triggered record has fingerprint, kind, action and at_ms: %', p_record;
        end if;
    elsif v_type = 'execution.interrupted' then
        if p_record ->> 'agent_id' is null or p_record ->> 'session_id' is null or p_record ->> 'execution_id' is null then
            raise exception 'an execution.interrupted record names its agent, session and execution: %', p_record;
        end if;
        -- One vocabulary for every cause and path: a reader that knows them is the only one that may write them.
        if v_cause is null or v_cause not in ('exited', 'crashed', 'memory_limit', 'context_exhausted',
               'model_unavailable', 'model_auth', 'model_error', 'host_restart',
               'database_unavailable', 'disk_full', 'budget', 'stopped', 'restarted', 'reassigned') then
            raise exception 'not an interruption cause: %', v_cause using errcode = '22023';
        end if;
        if v_path is null or v_path not in ('resume', 'handoff', 'wait', 'final') then
            raise exception 'not a recovery path: %', v_path using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'attempt') is distinct from 'number' or (p_record ->> 'attempt')::numeric < 1 then
            raise exception 'an interruption has an attempt of 1 or more: %', p_record;
        end if;
        if jsonb_typeof(p_record -> 'evidence') is distinct from 'object' then
            raise exception 'an interruption names its evidence: %', p_record;
        end if;
        if v_path = 'final' then
            if p_record -> 'due_ms' is not null and jsonb_typeof(p_record -> 'due_ms') = 'number' then
                raise exception 'a final interruption is due never (due_ms null): %', p_record;
            end if;
        elsif jsonb_typeof(p_record -> 'due_ms') is distinct from 'number' then
            raise exception 'a revival is due at due_ms: %', p_record;
        end if;
    elsif v_type = 'execution.cleared' then
        if p_record ->> 'execution_id' is null or p_record ->> 'session_id' is null or v_cause is null then
            raise exception 'an execution.cleared record names its execution, session and cause: %', p_record;
        end if;
        if jsonb_typeof(p_record -> 'waited_ms') is distinct from 'number' then
            raise exception 'an execution.cleared record names waited_ms: %', p_record;
        end if;
    else
        raise exception 'not a host record: %', v_type;
    end if;
    return spawn_control_record(p_record);
end $$;

-- The recovery's records of one execution, found without reading the rest of the stream: every pass of every loop reads the latest back.
create index if not exists spawn_events_recovery
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'execution_id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'type'
          in ('execution.interrupted', 'execution.cleared');

-- The nodes (multi-host P1; docs/fleet-architecture.md §1.2): the machines Spawn may use and whether they answer.

-- The latest record of type `p_type` of node `p_name` after `p_after` (a session_seq), through spawn_events_node.
create or replace function spawn_node_latest(p_type text, p_name text, p_after bigint)
returns table (id bigint, seq bigint, at_ms bigint, record jsonb) language sql stable as $$
    select e.id, e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record'
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'node.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = p_type and e.kind -> 'detail' -> 'record' ->> 'name' = p_name
       and e.session_seq > p_after order by e.session_seq desc limit 1
$$;

-- Whether `p_value` is a JSON number at least 0.
create or replace function spawn_node_count(p_value jsonb) returns boolean language sql immutable as $$
    select case when jsonb_typeof(p_value) = 'number' then p_value::text::numeric >= 0
                else false end
$$;

-- The reader login (`/api/nodes`) reads through spawn_node_latest, with its own rights; nobody else is handed either helper.
revoke execute on function spawn_node_latest(text, text, bigint) from public;
revoke execute on function spawn_node_count(jsonb) from public;

-- The writer of a node's facts (owner only).
create or replace function spawn_node_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
    v_name text := p_record ->> 'name';
    v_transport text := coalesce(p_record ->> 'transport', 'ssh');
    v_via jsonb := coalesce(p_record -> 'via', 'null'::jsonb);
    v_seen text[];
    v_front text[];
    v_bad text;
    v_join bigint;
    v_seq bigint;
    v_on bigint;
    v_off bigint;
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner records a node''s facts; % may not', session_user using errcode = '42501';
    end if;
    if v_type is null or v_type not in ('node.joined', 'node.drained', 'node.undrained',
                                        'node.removed', 'node.heartbeat', 'node.lost', 'node.back') then
        raise exception 'not a node record: its type is none of node.joined, node.drained, node.undrained, node.removed, node.heartbeat, node.lost, node.back'
            using errcode = '22023';
    end if;
    if v_name is null or v_name !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$' then
        raise exception 'a node''s name is 1 to 63 letters, digits, dots, dashes or underscores, first a letter or digit'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and v_transport not in ('ssh', 'tcp', 'udp', 'coord') then
        raise exception 'a node''s transport is ssh, tcp or udp, or coord (through a coordinator)' using errcode = '22023';
    end if;
    -- A coord node (issue #87) is reached through a coordinator: its endpoint is the coordinator's URL, its mode relay or hole_punch.
    if v_type = 'node.joined' and v_transport = 'coord' and (jsonb_typeof(p_record -> 'endpoint') is distinct from 'string'
            or length(p_record ->> 'endpoint') > 255 or p_record ->> 'endpoint' ~ '[@[:space:][:cntrl:]]'
            or p_record ->> 'endpoint' !~ ('^(ws|wss|tcp)://'
                                           '([A-Za-z0-9][A-Za-z0-9.-]*|\[[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*\])'
                                           '(:[0-9]{1,5})?'
                                           '(/[A-Za-z0-9._~:/?#\[\]@!$&''()*+,;=%-]*)?$')
            or coalesce(substring(p_record ->> 'endpoint'
                                  from '^[a-z]+://(?:[A-Za-z0-9][A-Za-z0-9.-]*|\[[0-9A-Fa-f:.]*\]):([0-9]{1,5})')::integer
                        between 1 and 65535, true) is not true) then
        raise exception 'a coord node''s endpoint is its coordinator''s ws://, wss:// or tcp://host[:port][/path], the port 1 to 65535'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and v_transport = 'coord'
       and coalesce(p_record ->> 'mode', '') not in ('relay', 'hole_punch') then
        raise exception 'a coord node''s mode is relay or hole_punch' using errcode = '22023';
    end if;
    if v_type = 'node.joined' and ((coalesce(jsonb_typeof(p_record -> 'node_id'), 'null') <> 'null'
             and (jsonb_typeof(p_record -> 'node_id') <> 'string' or p_record ->> 'node_id' !~ '^[0-9a-f]{64}$'))
            or (coalesce(jsonb_typeof(p_record -> 'pubkey'), 'null') <> 'null'
                and (jsonb_typeof(p_record -> 'pubkey') <> 'string'
                     or p_record ->> 'pubkey' !~ '^[A-Za-z0-9+/_-]{43,44}={0,2}$'))) then
        raise exception 'a node''s node_id is 64 lowercase hex digits and its pubkey a base64 Ed25519 key'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and coalesce(jsonb_typeof(p_record -> 'role'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'role') <> 'string' or p_record ->> 'role' not in ('worker', 'peer')) then
        raise exception 'a node''s role is worker or peer' using errcode = '22023';
    end if;
    if v_type = 'node.joined' and coalesce(jsonb_typeof(p_record -> 'zone'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'zone') <> 'string' or p_record ->> 'zone' !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$') then
        raise exception 'a node''s zone is 1 to 63 letters, digits, dots, dashes or underscores, first a letter or digit'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and (v_transport = 'ssh' or p_record ->> 'ssh' is not null)
       and (p_record ->> 'ssh' is null or length(p_record ->> 'ssh') > 255
            or p_record ->> 'ssh' !~ ('^(([A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*'
                                      '|ssh://([A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*(:[0-9]{1,5})?)$')
            or coalesce(substring(p_record ->> 'ssh' from ':([0-9]{1,5})$')::integer
                        between 1 and 65535, true) is not true) then
        raise exception 'a node''s ssh destination is [user@]host or ssh://[user@]host[:port], the port 1 to 65535'
            using errcode = '22023';
    end if;
    -- An ssh node's destination is `ssh`, no endpoint.
    if v_type = 'node.joined' and v_transport = 'ssh' and coalesce(jsonb_typeof(p_record -> 'endpoint'), 'null') <> 'null' then
        raise exception 'an ssh node''s endpoint is null: its destination is ssh' using errcode = '22023';
    end if;
    if v_type = 'node.joined' and v_transport in ('tcp', 'udp')
       and (jsonb_typeof(p_record -> 'endpoint') is distinct from 'string' or length(p_record ->> 'endpoint') > 255
            or p_record ->> 'endpoint' !~ ('^(' || v_transport || '://)?'
                                           '([A-Za-z0-9][A-Za-z0-9.-]*|\[[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*\])'
                                           ':[0-9]{1,5}$') or substring(p_record ->> 'endpoint' from ':([0-9]{1,5})$')::integer
               not between 1 and 65535) then
        raise exception 'a % node''s endpoint is [%://]host:port (a name, an IPv4 or a bracketed IPv6 address), the port 1 to 65535',
            v_transport, v_transport using errcode = '22023';
    end if;
    if v_type = 'node.joined' and coalesce(jsonb_typeof(p_record -> 'mode'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'mode') <> 'string' or p_record ->> 'mode' not in ('direct', 'relay', 'hole_punch')) then
        raise exception 'a node''s mode is direct, relay or hole_punch' using errcode = '22023';
    end if;
    if v_type = 'node.joined' and jsonb_typeof(v_via) <> 'null' then
        if jsonb_typeof(v_via) <> 'array' or jsonb_array_length(v_via) > 8
           or exists (select 1 from jsonb_array_elements(v_via) h
                       where jsonb_typeof(h) <> 'string' or h #>> '{}' !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$') then
            raise exception 'a node''s via is a list of at most 8 node names' using errcode = '22023';
        end if;
        if exists (select 1 from jsonb_array_elements_text(v_via) h where h = v_name) then
            raise exception 'node % cannot be a hop of its own via', v_name using errcode = '22023';
        end if;
        if (select count(distinct h) <> count(*) from jsonb_array_elements_text(v_via) h) then
            raise exception 'a node''s via names a hop twice' using errcode = '22023';
        end if;
        select h into v_bad from jsonb_array_elements_text(v_via) with ordinality v(h, o)
         where not exists (select 1 from spawn_node_latest('node.joined', v.h, 0) j
                            where not exists (select 1 from spawn_node_latest('node.removed', v.h, j.seq))) order by o limit 1;
        if v_bad is not null then
            raise exception 'hop % of the via is not joined', v_bad using errcode = 'P0002';
        end if;
        -- An ssh node's hops are its jump hosts, ssh nodes; a tcp, udp or coord node's are relays, tcp, udp or coord nodes.
        select h into v_bad from jsonb_array_elements_text(v_via) with ordinality v(h, o)
         cross join lateral spawn_node_latest('node.joined', v.h, 0) j
         where (coalesce(j.record ->> 'transport', 'ssh') = 'ssh') <> (v_transport = 'ssh') order by o limit 1;
        if v_bad is not null then
            raise exception 'hop % is reached over another transport: an ssh node''s hops are ssh nodes, a tcp, udp or coord node''s are tcp, udp or coord nodes',
                v_bad using errcode = '22023';
        end if;
        if p_record ->> 'mode' = 'direct' and jsonb_array_length(v_via) > 0 then
            raise exception 'a direct node has no via (its mode is relay or hole_punch)' using errcode = '22023';
        end if;
        -- No loop: walk the hops' own `via` (their current joins), each name once, and never reach this node.
        v_seen := array(select jsonb_array_elements_text(v_via));
        v_front := v_seen;
        while cardinality(v_front) > 0 loop
            v_front := array(
                select distinct n.hop
                  from unnest(v_front) f(name)
                 cross join lateral spawn_node_latest('node.joined', f.name, 0) j
                 cross join lateral jsonb_array_elements_text(case when jsonb_typeof(j.record -> 'via') = 'array'
                          then j.record -> 'via' else '[]'::jsonb end) n(hop)
                 where not exists (select 1 from spawn_node_latest('node.removed', f.name, j.seq)) and n.hop <> all(v_seen));
            if v_name = any(v_front) then
                raise exception 'node % via % makes a loop: a hop is reached through %',
                    v_name, v_via, v_name using errcode = '22023';
            end if;
            v_seen := v_seen || v_front;
        end loop;
        v_bad := null;
    end if;
    -- Each field this record type holds, named when it is wrong; the record itself is never said back.
    select c.field, c.what into v_bad, v_on
      from (values (1, 'node.joined', 'arch', 0), (2, 'node.joined', 'os', 0),
                   (3, 'node.joined', 'kernel', 0), (4, 'node.joined', 'cores', 1),
                   (5, 'node.joined', 'mem_total', 1), (6, 'node.joined', 'disk_free', 1),
                   (7, 'node.joined', 'cpu_max', 3), (8, 'node.joined', 'mem_max', 3),
                   (9, 'node.joined', 'gpu', 3), (10, 'node.joined', 'exit_country', 3), (11, 'node.joined', 'note', 4),
                   (12, 'node.heartbeat', 'load1', 1), (13, 'node.heartbeat', 'mem_available', 1),
                   (14, 'node.heartbeat', 'disk_free', 1), (15, 'node.lost', 'silent_ms', 1),
                   (16, 'node.lost', 'last_seen_ms', 2), (17, 'node.back', 'down_ms', 2)) as c(o, type, field, what)
     where c.type = v_type and not coalesce(case c.what
               when 0 then jsonb_typeof(p_record -> c.field) = 'string'
               when 1 then spawn_node_count(p_record -> c.field)
               when 2 then coalesce(jsonb_typeof(p_record -> c.field), 'null') = 'null' or spawn_node_count(p_record -> c.field)
               when 3 then p_record ? c.field
               else char_length(coalesce(p_record ->> c.field, '')) <= 500 end, false) order by c.o limit 1;
    if v_bad is not null then
        raise exception 'a % record''s % is %', v_type, v_bad, case v_on when 0 then 'text' when 1 then 'a number at least 0'
                      when 2 then 'null or a number at least 0' when 3 then 'there, null or not'
                      else 'at most 500 characters' end using errcode = '22023';
    end if;
    if v_type in ('node.joined', 'node.heartbeat') and coalesce(jsonb_typeof(p_record -> 'power'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'power') <> 'object'
            or jsonb_typeof(p_record #> '{power,on_ac}') is distinct from 'boolean'
            or jsonb_typeof(p_record #> '{power,charging}') is distinct from 'boolean'
            or (coalesce(jsonb_typeof(p_record #> '{power,battery_pct}'), 'null') <> 'null'
                and (jsonb_typeof(p_record #> '{power,battery_pct}') <> 'number'
                     or (p_record #>> '{power,battery_pct}') !~ '^[0-9]{1,3}$'
                     or (p_record #>> '{power,battery_pct}')::integer > 100))
            or (coalesce(jsonb_typeof(p_record #> '{power,remaining_mins}'), 'null') <> 'null'
                and (jsonb_typeof(p_record #> '{power,remaining_mins}') <> 'number'
                     or (p_record #>> '{power,remaining_mins}') !~ '^[0-9]{1,9}$'))) then
        raise exception 'a % record''s power is null or {on_ac, battery_pct, charging, remaining_mins}: on_ac and charging booleans, battery_pct null or 0 to 100, remaining_mins null or a whole number at least 0',
            v_type using errcode = '22023';
    end if;
    v_on := null;
    select j.id, j.seq into v_join, v_seq from spawn_node_latest('node.joined', v_name, 0) j;
    if v_join is not null and exists (select 1 from spawn_node_latest('node.removed', v_name, v_seq)) then
        v_join := null;
    end if;
    if v_type = 'node.joined' then
        if v_join is not null then
            raise exception 'node % is joined already (spawn node remove first)', v_name using errcode = '23505';
        end if;
        -- A spawn-node v1 node's name (spawn_node_state, below) is never a P1 node's too, revoked or not.
        if exists (select 1 from spawn_node_state s where s.name = v_name) then
            raise exception 'node % is a spawn-node v1 node (spawn node enroll-token): one name is one node',
                v_name using errcode = '23505';
        end if;
    elsif v_join is null then
        raise exception 'node % is not joined', v_name using errcode = 'P0002';
    elsif v_type in ('node.heartbeat', 'node.lost', 'node.back') and (p_record -> 'join') is distinct from to_jsonb(v_join) then
        raise exception 'node % is joined as event %, and this record names another: a stale probe',
            v_name, v_join using errcode = '55000';
    elsif v_type in ('node.drained', 'node.undrained') then
        select d.seq into v_on from spawn_node_latest('node.drained', v_name, v_seq) d;
        select u.seq into v_off from spawn_node_latest('node.undrained', v_name, v_seq) u;
        if (coalesce(v_on, 0) > coalesce(v_off, 0)) = (v_type = 'node.drained') then
            raise exception 'node % is % already', v_name,
                case when v_type = 'node.drained' then 'drained' else 'not drained' end using errcode = '55000';
        end if;
    end if;
    if v_type in ('node.lost', 'node.back') then
        select l.seq into v_on from spawn_node_latest('node.lost', v_name, v_seq) l;
        select b.seq into v_off from spawn_node_latest('node.back', v_name, v_seq) b;
        if (coalesce(v_on, 0) > coalesce(v_off, 0)) = (v_type = 'node.lost') then
            raise exception 'node % is % already', v_name, case when v_type = 'node.lost' then 'lost' else 'not lost' end
                using errcode = '55000';
        end if;
    end if;
    select a.out_id into v_id
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', null,
                                jsonb_build_object('name', 'node.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    return v_id;
end $$;

-- spawn-node v1 ledger: begin (PR S1).

create table if not exists spawn_node_state (
    name                text primary key
                        check (name ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$'),
    node_id             text unique check (node_id ~ '^[0-9a-f]{64}$'),
    pubkey              bytea check (pubkey is null or octet_length(pubkey) = 32),
    cell_id             text not null default 'c0' check (cell_id ~ '^[a-z0-9][a-z0-9-]{0,15}$'),
    status              text not null default 'pending'
                        check (status in ('pending', 'active', 'revoked')),
    drained             boolean not null default false,
    degraded            boolean not null default false,
    lost_recorded       boolean not null default false,
    host_fault_strikes  integer not null default 0 check (host_fault_strikes >= 0),
    -- Gate/gate_shadow faults are counted separately: successful agent jobs must not reset a
    -- gate streak (n252 failed 7/7 gates while agent successes wiped the shared counter).
    gate_fault_strikes  integer not null default 0 check (gate_fault_strikes >= 0),
    enroll_token_sha256 bytea unique
                        check (enroll_token_sha256 is null or octet_length(enroll_token_sha256) = 32),
    enroll_expires_ms   bigint,
    enrolled_at_ms      bigint,
    boot_id             text check (boot_id is null or boot_id ~ '^[0-9a-f]{32}$'),
    boot_seen_ms        bigint,
    beat_seq            bigint not null default 0,
    seq_hi              bigint not null default 0,   -- v0.2 UDP: highest seq seen
    seq_window          bigint not null default 0,   -- v0.2 UDP: 64-bit sliding bitmap below seq_hi
    last_beat_ms        bigint,
    beat                jsonb,
    warm_bases          text[] not null default '{}',
    spec_sha256         text check (spec_sha256 is null or spec_sha256 ~ '^[0-9a-f]{64}$'),
    spec                jsonb,
    spec_at_ms          bigint,
    revoked_at_ms       bigint,
    check ((node_id is null) = (pubkey is null)),
    check (status <> 'active' or node_id is not null)) with (fillfactor = 50);

create table if not exists spawn_remote_jobs (
    job_id            text primary key check (job_id ~ '^[a-z0-9][a-z0-9._-]{7,63}$'),
    cell_id           text not null default 'c0' check (cell_id ~ '^[a-z0-9][a-z0-9-]{0,15}$'),
    kind              text not null
                      check (kind in ('gate', 'gate_shadow', 'build', 'de_batch', 'agent')),
    state             text not null default 'queued'
                      check (state in ('queued', 'leased', 'result_pending', 'completed',
                                       'fallback_local', 'dead_letter', 'cancelled')),
    priority          integer not null default 0,
    judging_id        text,            -- never named `judging`: spawn_events_control_judging_outcome
    mission_id        bigint,
    task_id           bigint,
    spec              jsonb not null
                      check (jsonb_typeof(spec) = 'object' and octet_length(spec::text) <= 65536),
    requires          jsonb not null default '{}' check (jsonb_typeof(requires) = 'object'),
    cost              jsonb not null default '{}' check (jsonb_typeof(cost) = 'object'),
    base_commit       text check (base_commit is null or base_commit ~ '^[0-9a-f]{40}$'),
    excluded_nodes    text[] not null default '{}',
    fault_nodes       text[] not null default '{}',
    node_id           text,
    boot_id           text,
    lease_epoch       bigint not null default 0,
    lease_expires_ms  bigint,
    grace_until_ms    bigint,
    grant_seq         bigint,
    attempts          integer not null default 0,
    max_attempts      integer not null default 2 check (max_attempts >= 1),
    enqueued_at_ms    bigint not null,
    queue_deadline_ms bigint,
    leased_at_ms      bigint,
    finished_at_ms    bigint,
    exit_code         integer,
    -- The metadata line (at most 256 KiB as sent) as jsonb's text writes it back (a space after each `:` and `,`), with `result_sha256`.
    result            jsonb check (result is null or octet_length(result::text) <= 524288),
    result_sha256     text,
    log_sha256        text,
    log_bytes         bigint check (log_bytes is null or log_bytes between 0 and 33554432),
    check (state not in ('leased', 'result_pending')
           or (node_id is not null and lease_expires_ms is not null))) with (fillfactor = 70);

-- Only a currently leased agent can bind a structured session. The job keeps
-- its workspace lease while the inference slot is parked.
do $$
declare
    v_col text[];
begin
    foreach v_col slice 1 in array array[
        array['runtime_phase', 'text check (runtime_phase in (''starting'',''active'',''blocked'',''waiting'',''done''))'],
        array['runtime_turn', 'text'],
        array['runtime_detail', 'text']
    ] loop
        if not exists (select 1 from pg_attribute
                        where attrelid = 'spawn_remote_jobs'::regclass and attname = v_col[1] and not attisdropped) then
            execute format('alter table spawn_remote_jobs add column %I %s', v_col[1], v_col[2]);
        end if;
    end loop;
end $$;
create index if not exists spawn_structured_leases on spawn_remote_jobs(task_id)
    where state = 'leased' and runtime_phase is not null;
do $$ begin
    if exists (select 1 from spawn_remote_jobs
                where state in ('completed', 'cancelled', 'dead_letter', 'fallback_local')
                  and runtime_phase is not null and runtime_phase <> 'done' limit 1) then
        update spawn_remote_jobs set runtime_phase = 'done'
         where state in ('completed', 'cancelled', 'dead_letter', 'fallback_local')
           and runtime_phase is not null and runtime_phase <> 'done';
    end if;
end $$;

create table if not exists spawn_session_turn_items (
    id bigint generated always as identity primary key,
    session_id text not null, turn_id text not null, seq bigint not null check (seq > 0),
    ts_ms bigint not null, item jsonb not null check (jsonb_typeof(item) = 'object'),
    unique(session_id,turn_id,seq));
create index if not exists spawn_turn_page on spawn_session_turn_items(session_id,id);

-- Immutable index of source-encrypted (SRW1) verbatim raw session segments.
-- Stores routing metadata and ciphertext digests ONLY (zero plaintext, never GC-deleted).
create table if not exists spawn_raw_session_segments (
    id bigint generated always as identity primary key,
    node_id text not null,
    node_name text not null,
    cell_id text not null,
    source_kind text not null,
    engine text not null,
    artifact_kind text not null,
    session_key text not null,
    logical_path text not null,
    job_id text,
    lease_epoch bigint,
    spawn_session_id text,
    native_session_id text,
    generation bigint not null check (generation >= 0),
    byte_offset bigint not null check (byte_offset >= 0),
    plain_bytes bigint not null check (plain_bytes > 0),
    plain_sha256 text not null check (plain_sha256 ~ '^[0-9a-f]{64}$'),
    ciphertext_bytes bigint not null check (ciphertext_bytes >= 52),
    ciphertext_sha256 text not null check (ciphertext_sha256 ~ '^[0-9a-f]{64}$'),
    recipient_key_id text not null check (recipient_key_id ~ '^[0-9a-f]{16}$'),
    storage_backend text not null check (storage_backend in ('s3', 'local')),
    storage_key text not null,
    captured_at_ms bigint not null check (captured_at_ms > 0),
    ingested_at_ms bigint not null check (ingested_at_ms > 0),
    unique(node_id, session_key, generation, byte_offset, plain_sha256)
);
create index if not exists spawn_raw_segments_node_time
    on spawn_raw_session_segments(node_name, source_kind, captured_at_ms desc);
create index if not exists spawn_raw_segments_session_order
    on spawn_raw_session_segments(session_key, generation, byte_offset);
create index if not exists spawn_raw_segments_job
    on spawn_raw_session_segments(job_id) where job_id is not null;
create index if not exists spawn_raw_segments_spawn_session
    on spawn_raw_session_segments(spawn_session_id) where spawn_session_id is not null;
revoke all on spawn_raw_session_segments from public;

-- A delegation is also the direct parent/child read grant and a one-shot subscription.
create table if not exists spawn_notification_mailbox (
    -- A refold replaces the task projection within one transaction.
    parent_task bigint not null references mission_tasks(id) deferrable initially deferred,
    call_id text not null, child_task bigint unique not null references mission_tasks(id) deferrable initially deferred,
    state text not null default 'subscribed' check (state in ('subscribed','waiting','notified')),
    primary key(parent_task,call_id));
revoke all on spawn_session_turn_items, spawn_notification_mailbox from public;

create or replace function spawn_runtime_routed(p_session text) returns boolean language sql stable as $$
    select exists (select from spawn_remote_jobs j join mission_tasks t on t.id=j.task_id
        where j.state='leased' and j.runtime_phase <> 'starting' and t.session_id=p_session)
$$;
revoke execute on function spawn_runtime_routed(text) from public;

-- One rule for admission, diagnostics, the board and reconciliation.
create or replace view spawn_remote_queue as
select j.job_id, case
    when j.kind = 'agent' and t.state in ('landed','accepted','reported','landing','cancelled','failed','rejected')
        then 'task_terminal'
    when j.kind = 'agent' and m.state in ('done','dropped','cancelled','aborted') then 'mission_terminal'
    when j.kind = 'agent' and j.queue_deadline_ms <= (extract(epoch from statement_timestamp()) * 1000)::bigint - 60000
        then 'queue_deadline_expired'
    end as cancelled_reason
from spawn_remote_jobs j
left join mission_tasks t on t.id = j.task_id
left join mission_missions m on m.id = coalesce(j.mission_id, t.mission_id)
where j.state = 'queued';

-- Delivery takes its identity from the task.
create or replace view spawn_agent_leases as
select j.job_id, coalesce(nullif(t.session_id, ''), nullif(j.spec ->> 'session_id', '')) as session_id,
       coalesce(nullif(t.agent_id, ''), nullif(j.spec ->> 'agent_id', '')) as agent_id,
       j.spec #>> '{inputs,engine}' as engine, j.leased_at_ms, n.name as node,
       jsonb_build_object('driver', 'remote_sandbox', 'authority', jsonb_build_object(
           'node_id', j.node_id, 'boot_id', j.boot_id, 'lease_epoch', j.lease_epoch),
           'vouched_at_ms', n.last_beat_ms, 'expires_at_ms',
           case when n.status = 'active' and not n.lost_recorded and n.boot_id = j.boot_id
                then j.lease_expires_ms else 0 end) as vouch, j.runtime_phase, j.runtime_detail
from spawn_remote_jobs j
left join mission_tasks t on t.id = j.task_id
left join spawn_node_state n on n.node_id = j.node_id
where j.kind = 'agent' and j.state = 'leased';

-- One execution per managed session, including a first remote delivery before any local event.
create or replace view spawn_agent_runtime as
with leases as (
    select distinct on (session_id) * from spawn_agent_leases
     where session_id is not null and agent_id is not null order by session_id, leased_at_ms desc nulls last, job_id desc
), chosen as (
    select coalesce(p.session_id, r.session_id) as session_id, coalesce(p.agent_id, r.agent_id) as agent_id,
           p.observation, p.observation_seq, p.last_session_seq, p.last_event_at_ms,
           x.execution_id, x.engine, x.started_at_ms, x.ended_at_ms, x.exit_reported, x.launch,
           r.job_id, r.leased_at_ms, r.runtime_phase, r.runtime_detail, r.engine as remote_engine, r.vouch, r.node,
           r.job_id is not null and (x.execution_id is null or x.ended_at_ms is not null
               or r.leased_at_ms > x.started_at_ms) as remote
      from spawn_session_state p full join leases r using (session_id, agent_id)
      left join lateral (
          select a.* from agent_executions a where a.session_id = p.session_id
           order by a.started_at_ms desc, a.execution_id desc limit 1) x on true
     where (not starts_with(p.session_id, 'session_term_') or x.execution_id is not null or r.job_id is not null)
       and (p.session_id is not null or not exists (
           select 1 from spawn_session_state s where s.session_id = r.session_id))), execution as (
    select c.session_id, c.agent_id, case when c.remote then case c.runtime_phase
               when 'blocked' then 'BLOCKED' when 'waiting' then 'WAITING' when 'done' then 'COMPLETED' else 'WORKING' end
               else c.observation ->> 'state' end as state,
           case when c.remote then c.runtime_detail else c.observation ->> 'reason' end as reason,
           case when not c.remote then c.observation_seq end as observation_seq, c.last_session_seq,
           case when c.remote then greatest(c.last_event_at_ms, (c.vouch ->> 'vouched_at_ms')::bigint, c.leased_at_ms)
                else c.last_event_at_ms end as last_event_at_ms,
           case when c.remote then 'exec_' || c.job_id else c.execution_id end as execution_id,
           case when c.remote then c.remote_engine else c.engine end as engine,
           case when c.remote then c.leased_at_ms else c.started_at_ms end as started_at_ms,
           case when not c.remote then c.ended_at_ms end as ended_at_ms,
           case when c.remote then false else c.exit_reported end as exit_reported,
           c.remote or (c.execution_id is not null and c.ended_at_ms is null) as live,
           case when not c.remote then c.launch end as launch, case when c.remote then c.job_id end as remote_job_id,
           case when c.remote then c.node || '/' || c.job_id
                else 'spawn-' || c.execution_id end as terminal, case when c.remote then c.vouch
                when c.ended_at_ms is null and c.execution_id is not null and spawn_watched(c.session_id, c.execution_id) then (
               -- Worker registration is the Bridge grant. The database backend start identifies the lock holder across restarts.
               select jsonb_build_object('driver', 'herdr_local', 'authority', jsonb_build_object(
                   'node_id', b.worker, 'boot_id', (extract(epoch from b.checked_backend_start)
                       * 1000000)::bigint::text, 'lease_epoch', b.registered_ms),
                   'vouched_at_ms', b.checked_ms, 'expires_at_ms', b.checked_ms + 120000)
                 from spawn_bridge_shards b
                where c.execution_id = any(b.checked_executions)
                  and b.checked_ms is not null and b.checked_backend_start is not null
                order by b.checked_ms desc, b.worker limit 1)
           end as vouch, (extract(epoch from statement_timestamp()) * 1000)::bigint as as_of_ms
      from chosen c)
select e.*, coalesce((e.vouch ->> 'expires_at_ms')::bigint > e.as_of_ms, false) as watched
  from execution e;

-- Keep the public column contract exactly, including upgrades (42P16).
create or replace view agent_status as
select session_id, agent_id, state, reason, observation_seq, last_session_seq, last_event_at_ms,
       execution_id, engine, started_at_ms, ended_at_ms, exit_reported, live, launch
  from spawn_agent_runtime;
revoke all on spawn_remote_queue, spawn_agent_leases, spawn_agent_runtime, agent_status from public;

-- Grant-filtered readers: `spawn_read_<view>()` for the views that list sessions, `spawn_read_<view>(session_id)` for per-session views.
do $$
declare
    v_view text;
    v_filter constant text := '(session_user = current_user or exists (select 1 from spawn_grants g'
        ' where g.principal = spawn_principal()'
        ' and spawn_grant_matches(g.agent_id, r.agent_id)))';
begin
    foreach v_view in array array['state', 'status', 'tasks', 'freshness'] loop
        execute format('create or replace function spawn_read_%1$s() returns setof agent_%1$s'
            ' language sql stable security definer set search_path = %2$I, pg_temp'
            ' as $f$ select r.* from agent_%1$s r where %3$s $f$', v_view, current_schema(), v_filter);
    end loop;
    foreach v_view in array array['timeline', 'judgements'] loop
        execute format('create or replace function spawn_read_%1$s(p_session text) returns setof agent_%1$s'
            ' language sql stable security definer set search_path = %2$I, pg_temp'
            ' as $f$ select r.* from agent_%1$s r where r.session_id = p_session and %3$s $f$',
            v_view, current_schema(), v_filter);
    end loop;
end
$$;
create index if not exists spawn_remote_jobs_queue
    on spawn_remote_jobs (cell_id, priority desc, enqueued_at_ms) where state = 'queued';
create index if not exists spawn_remote_jobs_held on spawn_remote_jobs (node_id) where state in ('leased', 'result_pending');
drop index if exists spawn_remote_jobs_judging;
create index if not exists spawn_remote_jobs_agent_finished on spawn_remote_jobs (finished_at_ms)
    where kind = 'agent' and finished_at_ms is not null;
create index if not exists spawn_remote_jobs_gate_node_finished
    on spawn_remote_jobs (node_id, finished_at_ms desc, job_id desc)
    where kind in ('gate', 'gate_shadow') and node_id is not null and finished_at_ms is not null;
create index if not exists spawn_remote_jobs_task on spawn_remote_jobs (task_id, enqueued_at_ms desc)
    where task_id is not null;
-- R2-5 (PR#400): one recovery successor per old job.
create unique index if not exists spawn_remote_jobs_recovered_from_unique
    on spawn_remote_jobs ((spec ->> 'recovered_from_job_id'))
    where (spec ->> 'recovered_from_job_id') is not null;

-- Self-healing degraded nodes (PR 2026-12-05, production n252).
alter table spawn_node_state add column if not exists degraded_at_ms bigint;
alter table spawn_node_state add column if not exists degraded_build_sha text;
alter table spawn_node_state add column if not exists degraded_spec_sha256 text;
alter table spawn_node_state add column if not exists auto_undegrade_count integer not null default 0
    check (auto_undegrade_count >= 0);
alter table spawn_node_state add column if not exists last_auto_undegrade_ms bigint;
-- Split gate strikes from host (agent/other) strikes so an unrelated successful job cannot reset them.
alter table spawn_node_state add column if not exists gate_fault_strikes integer not null default 0
    check (gate_fault_strikes >= 0);
-- Timestamp each kind's last fault strike so sub-degraded strikes decay after fault-free health instead of starving peers.
alter table spawn_node_state add column if not exists host_fault_strike_at_ms bigint;
alter table spawn_node_state add column if not exists gate_fault_strike_at_ms bigint;

-- AR-5C: an `agent` job (a remote agent session).
do $$ begin
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_kind_check' and pg_get_constraintdef(oid) like '%''agent''%') then
        alter table spawn_remote_jobs drop constraint if exists spawn_remote_jobs_kind_check;
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_kind_check
            check (kind in ('gate', 'gate_shadow', 'build', 'de_batch', 'agent'));
    end if;
    -- A database made before the 512 KiB bound gets it here (its 256 KiB one refused a line of 256 KiB, as jsonb writes it back longer).
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_result_check' and pg_get_constraintdef(oid) like '%524288%') then
        alter table spawn_remote_jobs drop constraint if exists spawn_remote_jobs_result_check;
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_result_check
            check (result is null or octet_length(result::text) <= 524288);
    end if;
end $$;
do $$
declare
    v_col text[];
begin
    foreach v_col slice 1 in array array[
        array['attended_on', 'text'],
        array['holders', 'text[] not null default ''{}'''],
        array['drain_refunds', 'integer not null default 0 check (drain_refunds >= 0)'],
        array['grant_lost_counts', 'jsonb not null default ''{}''::jsonb'],
        array['required_labels', 'text[] not null default ''{}''']
    ] loop
        if not exists (select 1 from pg_attribute
                        where attrelid = 'spawn_remote_jobs'::regclass and attname = v_col[1] and not attisdropped) then
            execute format('alter table spawn_remote_jobs add column %I %s', v_col[1], v_col[2]);
        end if;
    end loop;
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_attended_on_check') then
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_attended_on_check check (attended_on is null
                   or (kind = 'agent' and attended_on ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$'));
    end if;
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_grant_lost_counts_check') then
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_grant_lost_counts_check
            check (jsonb_typeof(grant_lost_counts) = 'object');
    end if;
end $$;

create table if not exists spawn_remote_checkpoints (
    job_id                 text not null references spawn_remote_jobs(job_id) on delete cascade,
    lease_epoch            bigint not null check (lease_epoch >= 1),
    turn_seq               bigint not null check (turn_seq >= 1),
    node_id                text not null,
    snapshot_digest        text not null check (snapshot_digest ~ '^sha256:[0-9a-f]{64}$'),
    tree_digest            text not null check (tree_digest ~ '^sha256:[0-9a-f]{64}$'),
    parent_snapshot_digest text check (parent_snapshot_digest is null
                                       or parent_snapshot_digest ~ '^sha256:[0-9a-f]{64}$'),
    context_bundle_digest  text check (context_bundle_digest is null
                                       or context_bundle_digest ~ '^sha256:[0-9a-f]{64}$'),
    transcript_tail_digest text check (transcript_tail_digest is null
                                       or transcript_tail_digest ~ '^sha256:[0-9a-f]{64}$'),
    native_session_id      text,
    source_event_id        text not null,
    idempotency_key        text not null,
    reason                 text not null default 'turn_end'
                           check (reason in ('periodic', 'pre_drain', 'preempt', 'turn_end',
                                             'final', 'manual')),
    summary                text,
    delta_bytes            bigint check (delta_bytes is null or delta_bytes >= 0),
    recorded_at_ms         bigint not null,
    primary key (job_id, lease_epoch, turn_seq),
    unique (job_id, idempotency_key));
create index if not exists spawn_remote_checkpoints_latest_idx
    on spawn_remote_checkpoints (job_id, recorded_at_ms desc, lease_epoch desc, turn_seq desc);

-- One `node.recorded` record of the control session. `p_key` makes a transition recorded once.
create or replace function spawn_node_event(p_name text, p_type text, p_fields jsonb, p_key text)
returns bigint language plpgsql security definer as $$
declare
    v_id bigint;
begin
    select a.out_id into v_id
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', p_key,
               jsonb_build_object('name', 'node.recorded', 'detail', jsonb_build_object(
                   'record', jsonb_build_object('type', p_type, 'name', p_name, 'proto', 'node-v1')
                             || coalesce(p_fields, '{}'::jsonb)))) a;
    return v_id;
end $$;

-- The transitions a function collected, `[{name, type, fields, key}]`, recorded in order.
create or replace function spawn_node_events(p_facts jsonb) returns integer language plpgsql security definer as $$
declare
    v_fact jsonb;
    v_count integer := 0;
begin
    for v_fact in select f from jsonb_array_elements(coalesce(p_facts, '[]'::jsonb)) f loop
        perform spawn_node_event(v_fact ->> 'name', v_fact ->> 'type', v_fact -> 'fields', v_fact ->> 'key');
        v_count := v_count + 1;
    end loop;
    return v_count;
end $$;

-- Fences every lease of `p_node_id` in `p_states` except the jobs in `p_keep` (and, when `p_only` is given, only those).
create or replace function spawn_node_fence(
    p_node_id text, p_name text, p_states text[], p_keep text[], p_only text[], p_reason text, p_refund boolean
) returns jsonb language plpgsql security definer as $$
declare
    v_facts jsonb;
begin
    perform spawn_lock_migrate_shared();
    with fenced as (
        update spawn_remote_jobs j set lease_epoch = j.lease_epoch + 1,
               queue_deadline_ms = case when j.queue_deadline_ms is not null
                                        then greatest(j.queue_deadline_ms, spawn_now_ms()) end,
               attempts = j.attempts - case when p_refund then 1 else 0 end, state = case
                         when p_refund or j.attempts < j.max_attempts then 'queued'
                         when j.kind = 'gate' then 'fallback_local'
                         when j.kind = 'gate_shadow' then 'cancelled'
                         else 'dead_letter' end,
               -- A job it ends (none queued again) finished now.
               finished_at_ms = case
                                  when p_refund or j.attempts < j.max_attempts then j.finished_at_ms
                                  else spawn_now_ms() end, node_id = null, boot_id = null, lease_expires_ms = null,
               grace_until_ms = null, grant_seq = null
         where j.node_id = p_node_id and j.state = any(p_states) and not (j.job_id = any(coalesce(p_keep, '{}')))
           and (p_only is null or j.job_id = any(p_only))
        returning j.job_id, j.lease_epoch, j.state, j.kind)
    select coalesce(jsonb_agg(jsonb_build_object('name', p_name, 'type', 'remote_job.lease_fenced',
               'fields', jsonb_build_object('job_id', f.job_id, 'lease_epoch', f.lease_epoch,
                                            'reason', p_reason, 'next', f.state, 'kind', f.kind),
               'key', 'remote_job:' || f.job_id || ':' || f.lease_epoch || ':fenced') order by f.job_id), '[]'::jsonb)
      into v_facts from fenced f;
    return v_facts;
end $$;

-- Private helpers shared by `spawn_node_gw_*` entrypoints (never granted to the gateway login).
create or replace function spawn_node_gw_err(p_error text, p_now bigint, p_pub text default null)
returns jsonb language sql immutable as $$
    select jsonb_build_object('ok', false, 'error', p_error, 'server_time_ms', p_now)
        || case when p_pub is not null then jsonb_build_object('pubkey', p_pub) else '{}'::jsonb end;
$$;

create or replace function spawn_node_gw_auth_boot(
    p_node_id text, p_boot_id text, p_now bigint, p_for_update boolean,
    p_check_boot boolean default true, p_extra_bad boolean default false
) returns table (out_node spawn_node_state, out_pub text, out_err jsonb) language plpgsql as $$
declare
    v_n spawn_node_state;
    v_pub text;
begin
    if p_for_update then
        select * into v_n from spawn_node_state where node_id = p_node_id for update;
    else
        select * into v_n from spawn_node_state where node_id = p_node_id for share;
    end if;
    if not found or v_n.status = 'pending' then
        return query select null::spawn_node_state, null::text, spawn_node_gw_err('unknown_node', p_now);
        return;
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return query select v_n, v_pub, spawn_node_gw_err('revoked', p_now, v_pub);
        return;
    end if;
    if p_extra_bad then
        return query select v_n, v_pub, spawn_node_gw_err('bad_request', p_now, v_pub);
        return;
    end if;
    if p_check_boot then
        if coalesce(p_boot_id, '') !~ '^[0-9a-f]{32}$' then
            return query select v_n, v_pub, spawn_node_gw_err('bad_request', p_now, v_pub);
            return;
        end if;
        if v_n.boot_id is null then
            return query select v_n, v_pub, spawn_node_gw_err('beat_first', p_now, v_pub);
            return;
        end if;
        if p_boot_id <> v_n.boot_id then
            return query select v_n, v_pub, spawn_node_gw_err('stale_boot', p_now, v_pub);
            return;
        end if;
    end if;
    return query select v_n, v_pub, null::jsonb;
end $$;

create or replace function spawn_node_tc_healthy(p_beat jsonb, p_version text, p_sha256 text)
returns boolean language sql immutable as $$
    select coalesce(
        jsonb_typeof(p_beat -> 'gate_toolchain') = 'object'
        and (p_beat -> 'gate_toolchain' ->> 'state') = 'ready'
        and (p_beat -> 'gate_toolchain' ->> 'version') = p_version
        and (p_beat -> 'gate_toolchain' ->> 'sha256') = p_sha256
        and not (case when jsonb_typeof(p_beat -> 'unready_reasons') = 'array'
                      then p_beat -> 'unready_reasons' else '[]'::jsonb end
                 ?| array['gate_toolchain_unhealthy', 'executor_missing']),
        false);
$$;

-- 1 of 4. POST /node/v1/enroll: consumes a one-time token, pins the key.
create or replace function spawn_node_gw_enroll(
    p_token_sha256 bytea, p_pubkey bytea, p_boot_id text, p_spec_sha256 text, p_spec jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_node_id text;
    v_facts jsonb := '[]'::jsonb;
begin
    if octet_length(p_token_sha256) is distinct from 32 or octet_length(p_pubkey) is distinct from 32
       or p_boot_id is null or p_boot_id !~ '^[0-9a-f]{32}$' or p_spec_sha256 is null or p_spec_sha256 !~ '^[0-9a-f]{64}$'
       or jsonb_typeof(p_spec) is distinct from 'object' or octet_length(p_spec::text) > 65536 then
        return spawn_node_gw_err('bad_request', v_now);
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select * into v_n from spawn_node_state where enroll_token_sha256 = p_token_sha256 for update;
    if not found or v_n.status = 'revoked' or coalesce(v_n.enroll_expires_ms, 0) < v_now then
        return spawn_node_gw_err('bad_token', v_now);
    end if;
    v_node_id := encode(sha256(p_pubkey), 'hex');
    if exists (select 1 from spawn_node_state o where o.node_id = v_node_id and o.name <> v_n.name) then
        return spawn_node_gw_err('key_in_use', v_now);
    end if;
    update spawn_node_state set node_id = v_node_id, pubkey = p_pubkey, status = 'active',
           enroll_token_sha256 = null, enroll_expires_ms = null, enrolled_at_ms = v_now,
           boot_id = p_boot_id, boot_seen_ms = v_now, beat_seq = 0, seq_hi = 0, seq_window = 0,
           last_beat_ms = v_now, beat = null, warm_bases = '{}', lost_recorded = false,
           degraded = false, host_fault_strikes = 0, host_fault_strike_at_ms = null,
           gate_fault_strikes = 0, gate_fault_strike_at_ms = null,
           degraded_at_ms = null, degraded_build_sha = null, degraded_spec_sha256 = null,
           spec_sha256 = p_spec_sha256, spec = p_spec, spec_at_ms = v_now
     where name = v_n.name;
    if v_n.node_id is not null then
        -- A new key for the name: whatever the old key held is fenced.
        v_facts := spawn_node_fence(v_n.node_id, v_n.name, array['leased', 'result_pending'], null, null, 're_enrolled', false);
    end if;
    perform spawn_node_events(v_facts || jsonb_build_array(jsonb_build_object('name', v_n.name, 'type', 'node.enrolled',
        'fields', jsonb_build_object('node_id', v_node_id, 'cell_id', v_n.cell_id,
                                     'spec_sha256', p_spec_sha256, 'replaced', v_n.node_id),
        'key', 'node:' || v_node_id || ':enrolled:' || v_now)));
    return jsonb_build_object('ok', true, 'name', v_n.name, 'node_id', v_node_id,
                              'cell_id', v_n.cell_id, 'server_time_ms', v_now);
end $$;

-- 2 of 4. POST /node/v1/heartbeat.
create table if not exists spawn_node_failover_policy (
    id integer primary key check (id = 1),
    lost_ms bigint not null default 30000 check (lost_ms between 10000 and 300000),
    lease_ttl_ms bigint not null default 30000 check (lease_ttl_ms between 15000 and 300000),
    grace_ms bigint not null default 30000 check (grace_ms between 5000 and 300000),
    updated_at_ms bigint not null default 0);
insert into spawn_node_failover_policy (id, lost_ms, lease_ttl_ms, grace_ms, updated_at_ms) values (1, 30000, 30000, 30000, 0)
on conflict (id) do nothing;

-- Owner side (never granted to the gateway): tune node failover policy bounds.
create or replace function spawn_node_set_failover_policy(p_lost_ms bigint, p_lease_ttl_ms bigint, p_grace_ms bigint
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sets node failover policy; % may not', session_user using errcode = '42501';
    end if;
    if p_lost_ms is null or p_lost_ms < 10000 or p_lost_ms > 300000 then
        raise exception 'lost_ms must be within 10000..=300000' using errcode = '22023';
    end if;
    if p_lease_ttl_ms is null or p_lease_ttl_ms < 15000 or p_lease_ttl_ms > 300000 then
        raise exception 'lease_ttl_ms must be within 15000..=300000' using errcode = '22023';
    end if;
    if p_grace_ms is null or p_grace_ms < 5000 or p_grace_ms > 300000 then
        raise exception 'grace_ms must be within 5000..=300000' using errcode = '22023';
    end if;
    insert into spawn_node_failover_policy (id, lost_ms, lease_ttl_ms, grace_ms, updated_at_ms)
    values (1, p_lost_ms, p_lease_ttl_ms, p_grace_ms, v_now)
    on conflict (id) do update set lost_ms = excluded.lost_ms, lease_ttl_ms = excluded.lease_ttl_ms,
           grace_ms = excluded.grace_ms, updated_at_ms = excluded.updated_at_ms;
    return jsonb_build_object('lost_ms', p_lost_ms, 'lease_ttl_ms', p_lease_ttl_ms, 'grace_ms', p_grace_ms,
        'updated_at_ms', v_now);
end $$;

-- Issue #350: the control-plane half of fleet node auto-upgrade.
create sequence if not exists spawn_node_release_seq;

create table if not exists spawn_node_release (
    id integer primary key check (id = 1),
    seq bigint not null check (seq >= 1),
    tag text not null,
    -- R3 P2 parity with Rust `is_release_tag`/`valid_tag` (crates/spawn-node-proto/src/heartbeat.rs).
    constraint spawn_node_release_tag_grammar_chk check (
        tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$'),
    build_sha text not null check (build_sha ~ '^[0-9a-f]{7,64}$'),
    assets jsonb not null default '{}'::jsonb
        check (jsonb_typeof(assets) = 'object'),
    updated_at_ms bigint not null default 0,
    -- Issue #350 R2: the atomic fleet offer slot.
    offer_node_id text,
    offer_seq bigint,
    offer_at_ms bigint,
    -- Issue #350 R3 P1#1: release-scoped per-node unacked-offer cooldown map: `node_id -> cooldown_expiry_ms`.
    offer_cooldowns jsonb not null default '{}'::jsonb
        check (jsonb_typeof(offer_cooldowns) = 'object'),
    -- Persistent per-seq rollback circuit-breaker (survives node restart / beat overwrite).
    rolled_back boolean not null default false,
    constraint spawn_node_release_offer_triplet_chk check (
        (offer_node_id is null and offer_seq is null and offer_at_ms is null)
        or (offer_node_id is not null and offer_seq is not null and offer_at_ms is not null
            and offer_seq >= 1 and offer_at_ms >= 0)));
revoke all on spawn_node_release from public;

-- R2 idempotent migration for ledgers created by the R1 revision.
alter table spawn_node_release add column if not exists offer_node_id text;
alter table spawn_node_release add column if not exists offer_seq bigint;
alter table spawn_node_release add column if not exists offer_at_ms bigint;
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_offer_triplet_chk' and conrelid = 'spawn_node_release'::regclass) then
        alter table spawn_node_release add constraint spawn_node_release_offer_triplet_chk check (
                (offer_node_id is null and offer_seq is null and offer_at_ms is null)
                or (offer_node_id is not null and offer_seq is not null and offer_at_ms is not null
                    and offer_seq >= 1 and offer_at_ms >= 0));
    end if;
end $$;

-- R3 idempotent migration: the per-node offer cooldown map and the tightened tag grammar.
alter table spawn_node_release add column if not exists offer_cooldowns jsonb not null default '{}'::jsonb;
do $$
begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'spawn_node_release'::regclass and attname = 'rolled_back' and not attisdropped) then
        alter table spawn_node_release add column rolled_back boolean not null default false;
    end if;
end $$;
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_tag_grammar_chk' and conrelid = 'spawn_node_release'::regclass) then
        if exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_tag_check' and conrelid = 'spawn_node_release'::regclass) then
            alter table spawn_node_release
                drop constraint spawn_node_release_tag_check;
        end if;
        alter table spawn_node_release add constraint spawn_node_release_tag_grammar_chk check (
                tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$');
    end if;
end $$;

-- Owner side (never granted to the gateway): arm the active fleet release.
create or replace function spawn_node_set_release(p_tag text, p_build_sha text, p_assets jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_seq bigint;
    v_key text;
    v_value jsonb;
    v_count integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sets the node release; % may not', session_user using errcode = '42501';
    end if;
    -- R3 P2: reject the bare literal "v" so the RPC matches the table CHECK and the Rust `is_release_tag`.
    if p_tag is null or p_tag = 'v' or p_tag !~ '^v?[A-Za-z0-9._-]{1,64}$' then
        raise exception 'tag must be one optional leading v plus 1..=64 [A-Za-z0-9._-] chars (bare "v" is invalid)'
            using errcode = '22023';
    end if;
    if p_build_sha is null or p_build_sha !~ '^[0-9a-f]{7,64}$' then
        raise exception 'build_sha must be 7..64 lowercase hex' using errcode = '22023';
    end if;
    if jsonb_typeof(p_assets) is distinct from 'object' then
        raise exception 'assets must be a JSON object of platform -> sha256:<hex>' using errcode = '22023';
    end if;
    -- R2 P2#6a: iterate the JSON values.
    for v_key, v_value in select key, value from jsonb_each(p_assets) loop
        v_count := v_count + 1;
        if jsonb_typeof(v_value) is distinct from 'string' or v_key !~ '^[A-Za-z0-9._-]{1,64}/[A-Za-z0-9._-]{1,64}$'
           or (v_value #>> '{}') !~ '^sha256:[0-9a-f]{64}$' then
            raise exception 'asset % must be platform/arch -> sha256:<64 lowercase hex>', v_key using errcode = '22023';
        end if;
    end loop;
    if v_count not between 1 and 16 then
        raise exception 'assets must contain 1..=16 platform entries (got %)', v_count using errcode = '22023';
    end if;
    v_seq := nextval('spawn_node_release_seq');
    insert into spawn_node_release (id, seq, tag, build_sha, assets, updated_at_ms)
    values (1, v_seq, p_tag, p_build_sha, p_assets, v_now)
    on conflict (id) do update set seq = excluded.seq, tag = excluded.tag, build_sha = excluded.build_sha,
           assets = excluded.assets, updated_at_ms = excluded.updated_at_ms,
           -- A new release invalidates every outstanding offer slot, per-node cooldown, and prior rollback halt.
           offer_node_id = null, offer_seq = null, offer_at_ms = null, offer_cooldowns = '{}'::jsonb, rolled_back = false;
    return jsonb_build_object('seq', v_seq, 'tag', p_tag, 'build_sha', p_build_sha, 'assets', p_assets, 'updated_at_ms', v_now);
end $$;

-- Owner side: disarm the active release.
create or replace function spawn_node_clear_release() returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_seq bigint;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner clears the node release; % may not', session_user using errcode = '42501';
    end if;
    select seq into v_seq from spawn_node_release where id = 1;
    delete from spawn_node_release where id = 1;
    return jsonb_build_object('cleared', true, 'seq', v_seq, 'server_time_ms', v_now);
end $$;

-- Control-plane gate toolchain auto-push & failure recovery singleton.
create sequence if not exists spawn_node_gate_toolchain_seq;

create table if not exists spawn_node_gate_toolchain (
    id integer primary key check (id = 1),
    seq bigint not null check (seq >= 1),
    version text not null check (version ~ '^[A-Za-z0-9._-]{1,64}$'),
    assets jsonb not null default '{}'::jsonb check (jsonb_typeof(assets) = 'object'),
    backoff jsonb not null default '{}'::jsonb check (jsonb_typeof(backoff) = 'object'),
    updated_at_ms bigint not null default 0
);
revoke all on spawn_node_gate_toolchain from public;

-- Owner side (never granted to the gateway): arm the active gate toolchain target.
create or replace function spawn_node_set_gate_toolchain(p_version text, p_assets jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_seq bigint;
    v_key text;
    v_value jsonb;
    v_count integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sets the gate toolchain; % may not', session_user using errcode = '42501';
    end if;
    if p_version is null or p_version !~ '^[A-Za-z0-9._-]{1,64}$' then
        raise exception 'version must be 1..=64 [A-Za-z0-9._-] chars' using errcode = '22023';
    end if;
    if jsonb_typeof(p_assets) is distinct from 'object' then
        raise exception 'assets must be a JSON object of platform -> {url, sha256, size}' using errcode = '22023';
    end if;
    for v_key, v_value in select key, value from jsonb_each(p_assets) loop
        v_count := v_count + 1;
        if v_key !~ '^[A-Za-z0-9._-]{1,64}/[A-Za-z0-9._-]{1,64}$'
           or jsonb_typeof(v_value) is distinct from 'object'
           or exists (select 1 from jsonb_object_keys(v_value) k where k not in ('url', 'sha256', 'size'))
           or jsonb_typeof(v_value -> 'url') is distinct from 'string'
           or octet_length(v_value ->> 'url') > 512
           or (v_value ->> 'url') !~ '^https?://[^[:space:]/?#]+'
           or (v_value ->> 'url') ~ '[[:space:]\x00-\x1f\x7f]'
           or jsonb_typeof(v_value -> 'sha256') is distinct from 'string'
           or (v_value ->> 'sha256') !~ '^[0-9a-f]{64}$'
           or jsonb_typeof(v_value -> 'size') is distinct from 'number'
           or (v_value ->> 'size') !~ '^[1-9][0-9]{0,10}$'
           or (v_value ->> 'size')::bigint not between 1 and 4294967296 then
            raise exception 'gate toolchain asset % must be {url, sha256, size}', v_key using errcode = '22023';
        end if;
    end loop;
    if v_count not between 1 and 16 then
        raise exception 'assets must contain 1..=16 platform entries (got %)', v_count using errcode = '22023';
    end if;
    v_seq := nextval('spawn_node_gate_toolchain_seq');
    insert into spawn_node_gate_toolchain (id, seq, version, assets, backoff, updated_at_ms)
    values (1, v_seq, p_version, p_assets, '{}'::jsonb, v_now)
    on conflict (id) do update set seq = excluded.seq, version = excluded.version,
           assets = excluded.assets, backoff = '{}'::jsonb, updated_at_ms = excluded.updated_at_ms;
    return jsonb_build_object('seq', v_seq, 'version', p_version, 'assets', p_assets,
                              'backoff', '{}'::jsonb, 'updated_at_ms', v_now);
end $$;

-- Owner side: disarm the active gate toolchain target.
create or replace function spawn_node_clear_gate_toolchain() returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_seq bigint;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner clears the gate toolchain; % may not', session_user using errcode = '42501';
    end if;
    select seq into v_seq from spawn_node_gate_toolchain where id = 1;
    delete from spawn_node_gate_toolchain where id = 1;
    return jsonb_build_object('cleared', true, 'seq', v_seq, 'server_time_ms', v_now);
end $$;

-- The canonical release platform for a node's spec labels.
create or replace function spawn_node_platform(p_labels jsonb) returns text language sql immutable as $$
    select case when jsonb_typeof(p_labels) = 'array' then
        case
            when exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('linux', 'os:linux')) and exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('amd64', 'x86_64', 'arch:amd64', 'arch:x86_64')) then 'linux/amd64'
            when exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('linux', 'os:linux')) and exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('arm64', 'aarch64', 'arch:arm64', 'arch:aarch64')) then 'linux/arm64'
            when exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('darwin', 'os:darwin')) and exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('arm64', 'aarch64', 'arch:arm64', 'arch:aarch64')) then 'darwin/arm64'
        end
    end
$$;

-- Whether a node-reported build SHA is the release target.
create or replace function spawn_build_sha_same(p_reported text, p_target text) returns boolean language sql immutable as $$
    select p_reported is not null and p_target is not null and p_reported ~ '^[0-9a-f]{7,64}$' and p_target ~ '^[0-9a-f]{7,64}$'
       and (p_reported = p_target or p_target like p_reported || '%' or p_reported like p_target || '%')
$$;

-- AR-5C placement (docs/ar-5b-remote-agent-contract.md §4).

-- A beat's hardware telemetry, as strictly as spawn-node-proto's `Beat::validate` (Go `proto/health.go`).
create or replace function spawn_node_beat_valid(p_beat jsonb) returns boolean language plpgsql immutable as $$
declare
    c_max constant numeric := 9007199254740991;
    c_memory constant text[] := array['mem_total_bytes', 'mem_avail_bytes', 'ephemeral_ram_budget_bytes'];
    v_sizes jsonb := '[]'::jsonb;
    v jsonb;
    v_disks jsonb := coalesce(p_beat -> 'disks', '[]'::jsonb);
    v_unready jsonb := coalesce(p_beat -> 'unready_reasons', '[]'::jsonb);
    v_misuse jsonb := p_beat -> 'root_disk_misuse';
    v_mount text;
    v_mounts text[] := '{}';
    v_prev text;
begin
    if jsonb_typeof(p_beat) is distinct from 'object' then
        return false;
    end if;
    if p_beat ? 'load1_milli' then
        v_sizes := v_sizes || jsonb_build_array(p_beat -> 'load1_milli');
    end if;
    if p_beat ? 'cpu_pct_tenths' then
        v_sizes := v_sizes || jsonb_build_array(p_beat -> 'cpu_pct_tenths');
    end if;
    if p_beat ?| c_memory then
        if not (p_beat ?& c_memory) then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(p_beat -> 'mem_total_bytes', p_beat -> 'mem_avail_bytes',
                                                p_beat -> 'ephemeral_ram_budget_bytes');
    end if;
    if p_beat ? 'scratch_budget_mb' then
        if jsonb_typeof(p_beat -> 'scratch_budget_mb') is distinct from 'object' then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(p_beat #> '{scratch_budget_mb,free}', p_beat #> '{scratch_budget_mb,total}');
    end if;
    if (case when jsonb_typeof(v_disks) = 'array' then jsonb_array_length(v_disks) > 8
             else true end) then
        return false;
    end if;
    for v in select d from jsonb_array_elements(v_disks) d loop
        if jsonb_typeof(v) is distinct from 'object' then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(v -> 'total_bytes', v -> 'avail_bytes', v -> 'used_pct');
    end loop;
    -- Every size first, so the casts below cannot fail.
    for v in select x from jsonb_array_elements(v_sizes) x loop
        if (case when jsonb_typeof(v) = 'number' and v::text ~ '^[0-9]{1,16}$' then v::text::numeric > c_max else true end) then
            return false;
        end if;
    end loop;
    if p_beat ? 'cpu_pct_tenths' and (p_beat ->> 'cpu_pct_tenths')::numeric > 1000 then
        return false;
    end if;
    if p_beat ? 'mem_total_bytes' and not ((p_beat ->> 'ephemeral_ram_budget_bytes')::numeric
                    <= (p_beat ->> 'mem_avail_bytes')::numeric and (p_beat ->> 'mem_avail_bytes')::numeric
                    <= (p_beat ->> 'mem_total_bytes')::numeric) then
        return false;
    end if;
    -- Free within total, the total at most 2^43 - 1 MiB (Go proto.MaxTmpfsBudgetMB, Rust MAX_SCRATCH_BUDGET_MB).
    if p_beat ? 'scratch_budget_mb' and ((p_beat #>> '{scratch_budget_mb,free}')::numeric
                > (p_beat #>> '{scratch_budget_mb,total}')::numeric
            or (p_beat #>> '{scratch_budget_mb,total}')::numeric > 8796093022207) then
        return false;
    end if;
    for v in select d from jsonb_array_elements(v_disks) d loop
        v_mount := v ->> 'mount_point';
        if jsonb_typeof(v -> 'mount_point') is distinct from 'string'
           or v_mount !~ '^/' or octet_length(v_mount) > 256 or v_mount ~ '[\x01-\x1f\x7f]'
           or (v_mount <> '/' and (v_mount ~ '//' or v_mount ~ '/$' or v_mount ~ '/\.\.?(/|$)')) or v_mount = any(v_mounts)
           or jsonb_typeof(v -> 'fs_type') is distinct from 'string' or (v ->> 'fs_type') !~ '^[A-Za-z0-9._-]{1,32}$'
           or coalesce(v ->> 'role', '') not in ('root', 'data', 'memory', 'other')
           or ((v ->> 'role') = 'root') <> (v_mount = '/')
           or (v ? 'read_only' and jsonb_typeof(v -> 'read_only') is distinct from 'boolean')
           or ((v ->> 'role') = 'data' and coalesce(v -> 'read_only', 'false'::jsonb) = 'true'::jsonb)
           or (v ->> 'avail_bytes')::numeric > (v ->> 'total_bytes')::numeric or (v ->> 'used_pct')::numeric > 100 then
            return false;
        end if;
        v_mounts := v_mounts || v_mount;
    end loop;
    if (case when jsonb_typeof(v_unready) = 'array' then jsonb_array_length(v_unready) > 8
             else true end) then
        return false;
    end if;
    v_prev := null;
    for v in select r from jsonb_array_elements(v_unready) r loop
        if jsonb_typeof(v) is distinct from 'string' or (v #>> '{}') !~ '^[a-z][a-z0-9_]{0,31}$'
           or (v_prev is not null and (v #>> '{}') collate "C" <= v_prev collate "C") then
            return false;
        end if;
        v_prev := v #>> '{}';
    end loop;
    if jsonb_array_length(v_unready) > 0 and coalesce(p_beat ->> 'state', '') <> 'draining' then
        return false;
    end if;
    if v_misuse is not null then
        if (case when jsonb_typeof(v_misuse) = 'object' and jsonb_typeof(v_misuse -> 'paths') = 'array'
                 then jsonb_array_length(v_misuse -> 'paths') not between 1 and 4
                      or jsonb_typeof(v_misuse -> 'recommend') is distinct from 'string'
                 else true end) then
            return false;
        end if;
        v_mount := v_misuse ->> 'recommend';
        if v_mount = '/' or v_mount !~ '^/' or octet_length(v_mount) > 256 or v_mount ~ '[\x01-\x1f\x7f]'
           or v_mount ~ '//' or v_mount ~ '/$' or v_mount ~ '/\.\.?(/|$)' then
            return false;
        end if;
        v_prev := null;
        for v in select p from jsonb_array_elements(v_misuse -> 'paths') p loop
            if jsonb_typeof(v) is distinct from 'string'
               or (v #>> '{}') not in ('agent_work_root', 'cas', 'tmpdir', 'work_root')
               or (v_prev is not null and (v #>> '{}') collate "C" <= v_prev collate "C") then
                return false;
            end if;
            v_prev := v #>> '{}';
        end loop;
    end if;
    -- Issue #350: the node's auto-upgrade progress (spawn-node-proto `Upgrade`).
    if p_beat ? 'upgrade' then
        -- R2 P2#6a: every scalar field gets an explicit jsonb_typeof check.
        if jsonb_typeof(p_beat -> 'upgrade') is distinct from 'object'
           or jsonb_typeof(p_beat -> 'upgrade' -> 'seq') is distinct from 'number'
           or (p_beat -> 'upgrade' ->> 'seq') !~ '^[0-9]{1,16}$'
           or (p_beat -> 'upgrade' ->> 'seq')::numeric not between 1 and c_max
           or jsonb_typeof(p_beat -> 'upgrade' -> 'state') is distinct from 'string'
           or (p_beat -> 'upgrade' ->> 'state') not in ('upgrading', 'rolled_back')
           or jsonb_typeof(p_beat -> 'upgrade' -> 'build_sha') is distinct from 'string'
           or (p_beat -> 'upgrade' ->> 'build_sha') !~ '^[0-9a-f]{7,64}$' or (p_beat -> 'upgrade' ? 'reason'
               and (jsonb_typeof(p_beat -> 'upgrade' -> 'reason') is distinct from 'string'
                    or (p_beat -> 'upgrade' ->> 'reason') not in ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat')))
           or ((p_beat -> 'upgrade' ->> 'state') = 'rolled_back' and not (p_beat -> 'upgrade' ? 'reason')) then
            return false;
        end if;
    end if;
    -- Optional gate toolchain status block (spawn-node-proto `GateToolchainBeat`).
    if p_beat ? 'gate_toolchain' and p_beat -> 'gate_toolchain' <> 'null'::jsonb then
        v := p_beat -> 'gate_toolchain';
        if jsonb_typeof(v) is distinct from 'object'
           or jsonb_typeof(v -> 'state') is distinct from 'string'
           or (v ->> 'state') not in ('ready', 'syncing', 'failed')
           or (v ? 'version' and v -> 'version' <> 'null'::jsonb
               and (jsonb_typeof(v -> 'version') is distinct from 'string'
                    or (v ->> 'version') !~ '^[A-Za-z0-9._-]{1,64}$'))
           or (v ? 'sha256' and v -> 'sha256' <> 'null'::jsonb
               and (jsonb_typeof(v -> 'sha256') is distinct from 'string'
                    or (v ->> 'sha256') !~ '^[0-9a-f]{64}$'))
           or (v ? 'seq' and v -> 'seq' <> 'null'::jsonb
               and (jsonb_typeof(v -> 'seq') is distinct from 'number'
                    or (v ->> 'seq') !~ '^[0-9]{1,16}$'
                    or (v ->> 'seq')::numeric not between 1 and c_max))
           or (v ? 'probe_sha256' and v -> 'probe_sha256' <> 'null'::jsonb
               and (jsonb_typeof(v -> 'probe_sha256') is distinct from 'string'
                    or (v ->> 'probe_sha256') !~ '^[0-9a-f]{64}$'))
           or (v ? 'reason' and v -> 'reason' <> 'null'::jsonb
               and (jsonb_typeof(v -> 'reason') is distinct from 'string'
                    or (v ->> 'reason') not in ('download_failed', 'hash_mismatch', 'extract_failed', 'probe_failed', 'drift_detected')))
           or ((v ->> 'state') = 'failed' and (not (v ? 'reason') or v -> 'reason' = 'null'::jsonb))
           or (v ? 'attempts'
               and (jsonb_typeof(v -> 'attempts') is distinct from 'number'
                    or (v ->> 'attempts') !~ '^[0-9]{1,5}$'
                    or (v ->> 'attempts')::numeric not between 0 and 10000)) then
            return false;
        end if;
    end if;
    return true;
end $$;

-- Whether `p_cost` fits within `p_avail`, pool by pool (a pool the node does not report has nothing free).
create or replace function spawn_node_fits(p_avail jsonb, p_cost jsonb) returns boolean language sql immutable as $$
    select coalesce(bool_and(coalesce((p_avail ->> c.key)::bigint, 0) >= c.value::bigint), true)
      from jsonb_each_text(p_cost) c $$;

-- What a beat says is free: every pool of `capacities`, `tmpfs_mb` (L0, the RAM tier) and `scratch_mb` (L1, the data disks).
create or replace function spawn_node_avail(p_beat jsonb) returns jsonb language sql immutable as $$
    select coalesce(jsonb_object_agg(c.key, coalesce((c.value ->> 'free')::bigint, 0)), '{}'::jsonb) || jsonb_build_object(
                'tmpfs_mb',   coalesce((p_beat #>> '{tmpfs_budget_mb,free}')::bigint, 0),
                'scratch_mb', coalesce((p_beat #>> '{scratch_budget_mb,free}')::bigint, 0))
      from jsonb_each(case when jsonb_typeof(p_beat -> 'capacities') = 'object'
                           then p_beat -> 'capacities' else '{}'::jsonb end) c $$;

-- Whether a beat takes grants: not draining, and no `unready_reasons` (a reason this side does not know still means unready).
create or replace function spawn_node_ready(p_beat jsonb) returns boolean language sql immutable as $$
    select coalesce(p_beat ->> 'state', 'idle') <> 'draining' and case when not (p_beat ? 'unready_reasons') then true
                when jsonb_typeof(p_beat -> 'unready_reasons') = 'array'
                then jsonb_array_length(p_beat -> 'unready_reasons') = 0
                else false end $$;

-- Effective holds for placement: the explicit `spec.holds` map wins for every key.
create or replace function spawn_node_effective_holds(p_spec jsonb) returns jsonb language sql immutable as $$
    with spec as (
        select coalesce(p_spec -> 'holds', '{}'::jsonb) as holds, case when jsonb_typeof(p_spec -> 'labels') = 'array'
                    then p_spec -> 'labels' else '[]'::jsonb end as labels), derived as (
        select (select case
                        when bool_or(label in ('linux')) and bool_or(label in ('darwin', 'macos')) then null
                        when bool_or(label in ('linux')) then 'linux'
                        when bool_or(label in ('darwin', 'macos')) then 'macos'
                        else null
                    end
               from spec, jsonb_array_elements_text(spec.labels) as label) as os, (select case
                        when bool_or(label in ('x86_64', 'amd64')) and bool_or(label in ('aarch64', 'arm64')) then null
                        when bool_or(label in ('x86_64', 'amd64')) then 'x86_64'
                        when bool_or(label in ('aarch64', 'arm64')) then 'aarch64'
                        else null
                    end
               from spec, jsonb_array_elements_text(spec.labels) as label) as arch)
    select spec.holds || case when not (spec.holds ? 'os') and derived.os is not null
                   then jsonb_build_object('os', derived.os) else '{}'::jsonb end
           || case when not (spec.holds ? 'arch') and derived.arch is not null
                   then jsonb_build_object('arch', derived.arch) else '{}'::jsonb end
      from spec cross join derived
$$;

-- Null when the node `p_name` (its `p_spec`, what its beat says is free `p_avail`, its warm bases and 1-minute load) may not run.
create or replace function spawn_node_admits(p_name text, p_spec jsonb, p_job spawn_remote_jobs)
returns boolean language sql immutable as $$
    select (p_job.kind <> 'agent' or coalesce(
               -- #400 engine identifier grammar.
               (p_job.spec #>> '{inputs,engine}') ~ '^[a-z0-9][a-z0-9_-]{0,31}$'
           -- Model admission: a node that advertises the models its engine runs (`spec.engine_models.<engine>`, an array) takes only the.
           and case
                   when coalesce(p_job.spec #>> '{inputs,model}', '') = '' then true
                   when jsonb_typeof(p_spec -> 'engine_models' -> (p_job.spec #>> '{inputs,engine}'))
                        is distinct from 'array' then true
                   else jsonb_array_length(p_spec -> 'engine_models' -> (p_job.spec #>> '{inputs,engine}')) = 0
                        or (p_spec -> 'engine_models' -> (p_job.spec #>> '{inputs,engine}')) ? (p_job.spec #>> '{inputs,model}')
               end and coalesce(p_spec #>> '{versions,spawn-hc}', '') <> ''
           and coalesce(p_spec #>> '{versions,agent-runtime}', '') = '2'
           -- Phase 2A: a job carrying a task's context pack goes only to a node that unpacks one.
           and (p_job.spec #>> '{inputs,context_digest}' is null or coalesce(p_spec #>> '{versions,context-pack}', '') = '1')
           -- An unattended native-session job goes only to a node that captures and restores one (`native-resume-claude`).
           and (not (p_job.spec -> 'inputs' ? 'native_resume')
                or coalesce(p_spec #>> '{versions,native-resume-claude}', '') = '1') and coalesce((p_spec -> 'capacities_total'
                         ->> ('agent_' || (p_job.spec #>> '{inputs,engine}')))::bigint, 0) > 0
           and case when p_job.attended_on is null then coalesce(p_spec #>> '{versions,agent-jail}', '') <> ''
                         and coalesce(p_spec -> 'labels', '[]'::jsonb) ? 'sandbox:namespace'
                    else p_job.attended_on = p_name end, false))
       and (p_job.kind not in ('gate', 'gate_shadow')
            or jsonb_typeof(p_spec -> 'capacities_total') is distinct from 'object'
            or coalesce((p_spec -> 'capacities_total' ->> 'gate_sandbox')::bigint, 0) > 0)
       and (not (p_job.requires ? 'os')
            or (spawn_node_effective_holds(p_spec) ->> 'os') is not distinct from (p_job.requires ->> 'os'))
       and (not (p_job.requires ? 'arch') or (spawn_node_effective_holds(p_spec) ->> 'arch')
               is not distinct from (p_job.requires ->> 'arch'))
       and (not (p_job.requires ? 'pg') or (spawn_node_effective_holds(p_spec) ->> 'pg')
               is not distinct from (p_job.requires ->> 'pg'))
       -- Every job kind: a node advertises each of the job's required labels.
       and (cardinality(p_job.required_labels) = 0 or (jsonb_typeof(p_spec -> 'labels') = 'array'
                and (p_spec -> 'labels') ?& p_job.required_labels))
$$;

create or replace function spawn_node_place(p_name text, p_spec jsonb, p_avail jsonb, p_warm text[], p_load1 bigint,
    p_job spawn_remote_jobs, out o_cost jsonb, out o_rank bigint[]) language plpgsql immutable as $$
declare
    v_engine    text := p_job.spec #>> '{inputs,engine}';
    v_pool      text := case when p_job.kind = 'agent' then 'agent_' || v_engine else 'gate_sandbox' end;
    v_total     bigint := greatest(coalesce((p_spec -> 'capacities_total' ->> v_pool)::bigint, 0), 1);
    v_cores     bigint := greatest(coalesce((p_spec #>> '{resources_total,cores}')::bigint, 1), 1);
    v_gate_cap  bigint := case when jsonb_typeof(p_spec -> 'gate_cap_mb') = 'number'
                                    and (p_spec ->> 'gate_cap_mb') ~ '^[1-9][0-9]{0,17}$'
                               then (p_spec ->> 'gate_cap_mb')::bigint end;
    v_headroom  bigint := coalesce(case when jsonb_typeof(p_spec -> 'l0_headroom_mb') = 'number'
                                             and (p_spec ->> 'l0_headroom_mb') ~ '^[0-9]{1,18}$'
                                        then (p_spec ->> 'l0_headroom_mb')::bigint end, 4096);
    v_l0_req    bigint := case when jsonb_typeof(p_job.cost -> 'tmpfs_mb') = 'number'
                                    and not (p_job.cost ? 'scratch_mb')
                                    and (p_job.cost ->> 'tmpfs_mb') ~ '^[1-9][0-9]{0,17}$'
                               then (p_job.cost ->> 'tmpfs_mb')::bigint end;
    v_l0_usable bigint := case when v_l0_req is null then null
                               when v_l0_req > v_headroom then v_l0_req - v_headroom
                               else v_l0_req end;
    v_l0_cap_ok boolean := p_job.kind not in ('gate', 'gate_shadow')
                           or v_gate_cap is null or v_l0_usable is null
                           or v_l0_usable <= v_gate_cap;
begin
    if not coalesce(p_job.requires <@ spawn_node_effective_holds(p_spec), false) then
        return;
    end if;
    if not spawn_node_admits(p_name, p_spec, p_job) then
        return;
    end if;
    o_cost := p_job.cost;
    if not (v_l0_cap_ok and spawn_node_fits(p_avail, o_cost)) then      -- W1: spill L0 -> L1
        -- Only a positive L0 charge, never onto an L1 one (a zero L0 key must not replace it).
        if not coalesce(case when jsonb_typeof(o_cost -> 'tmpfs_mb') = 'number' and not (o_cost ? 'scratch_mb')
                             then (o_cost ->> 'tmpfs_mb')::numeric > 0 end, false) then
            o_cost := null;
            return;
        end if;
        o_cost := (o_cost - 'tmpfs_mb') || jsonb_build_object('scratch_mb', o_cost -> 'tmpfs_mb');
        if not spawn_node_fits(p_avail, o_cost) then
            o_cost := null;
            return;
        end if;
    end if;
    o_rank := array[ case when o_cost ? 'scratch_mb' then 1 else 0 end,               -- L0 before L1
        case when p_job.base_commit is null or p_job.base_commit = any(p_warm) then 0 else 1 end,
        -least(1000 * coalesce((p_avail ->> v_pool)::bigint, 0) / v_total,  -- slot headroom (per mille)
               greatest(0, 1000 - coalesce(p_load1, 0) / v_cores)),         -- CPU headroom (per mille)
        -coalesce((p_avail ->> 'tmpfs_mb')::bigint, 0)];                 -- most L0 left
end $$;

create or replace function spawn_node_gw_beat(p_node_id text, p_boot_id text, p_seq bigint, p_beat jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_ttl_ms bigint := 30000;
    v_grace_ms bigint := 30000;
    c_max_grants constant integer := 2;
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
    v_auth record;
    v_new_boot boolean := false;
    v_held jsonb;
    v_pending jsonb;
    v_keep text[];
    v_lost_jobs text[] := '{}';
    v_dropped_jobs text[] := '{}';
    c_max_grant_lost_per_node constant integer := 3;
    v_renewed jsonb := '[]'::jsonb;
    v_fenced jsonb := '[]'::jsonb;
    v_acked jsonb;
    v_need_spec boolean;
    v_avail jsonb;
    v_job spawn_remote_jobs;
    v_held_row record;
    v_cost jsonb;
    v_rank bigint[];
    v_warm text[];
    v_load1 bigint;
    c_defer_ms constant bigint := 10000;
    c_fresh_ms constant bigint := 15000;
    -- Sub-degraded fault strikes decay by 1 per 30 min of healthy ready heartbeats so a stale strike never starves a node.
    c_strike_decay_ms constant bigint := 1800000;
    v_strike_dirty boolean := false;
    -- R2: an offer reservation (and an `upgrading` beat) stays authoritative for this long.
    c_offer_ttl_ms constant bigint := 180000;
    -- Issue #467: the per-node unacknowledged-offer COOLDOWN is deliberately longer than the 180 s reservation TTL (15 min).
    c_offer_cooldown_ms constant bigint := 900000;
    v_session text;
    v_driver text;
    v_grants jsonb := '[]'::jsonb;
    v_granted integer := 0;
    v_need_sync jsonb := '{}'::jsonb;
    v_facts jsonb := '[]'::jsonb;
    v_release jsonb;
    v_rel spawn_node_release;
    -- R3 P1#1: progress-gated offer liveness and the release-scoped per-node cooldown map (node_id -> expiry_ms).
    v_progress boolean := false;
    v_rolled_back boolean := false;
    v_holder_progress boolean := false;
    v_cooldowns jsonb := '{}'::jsonb;
    -- Control-plane gate toolchain auto-push & failure recovery.
    c_tc_sync_ttl_ms constant bigint := 600000;
    v_tc spawn_node_gate_toolchain;
    v_tc_platform text;
    v_tc_asset jsonb;
    v_tc_beat jsonb;
    v_tc_healthy boolean := false;
    v_tc_prev_healthy boolean := false;
    v_tc_entry jsonb;
    v_tc_beat_seq bigint;
    v_tc_beat_attempts bigint;
    v_tc_prev_fseq bigint;
    v_tc_prev_fatt bigint;
    v_tc_attempts bigint;
    v_tc_delay_ms bigint;
    v_tc_syncing_since bigint;
    v_tc_skip_offer boolean := false;
    v_tc_offer jsonb;
begin
    perform spawn_lock_migrate_shared();
    select coalesce(p.lease_ttl_ms, 30000), coalesce(p.grace_ms, 30000) into v_ttl_ms, v_grace_ms
      from (values (1)) as d(id)
      left join spawn_node_failover_policy p on p.id = d.id;
    -- Steady-state fast path: skip global session_control L3 when no control event,
    -- grant, fence, release offer, strike decay, or toolchain update is needed.
    if p_boot_id ~ '^[0-9a-f]{32}$' and p_seq >= 1 and jsonb_typeof(p_beat) = 'object' and spawn_node_beat_valid(p_beat)
       and coalesce(jsonb_array_length(case when jsonb_typeof(p_beat -> 'lease_results_pending') = 'array'
                                            then p_beat -> 'lease_results_pending' end), 0) = 0 then
        v_held := case when jsonb_typeof(p_beat -> 'leases') = 'array' then p_beat -> 'leases' else '[]'::jsonb end;
        select * into v_n from spawn_node_state where node_id = p_node_id;
        if found and v_n.status = 'active' and v_n.boot_id = p_boot_id and p_seq > v_n.beat_seq
           and not v_n.lost_recorded and v_n.spec_sha256 is not distinct from (p_beat ->> 'spec_sha256')
           and coalesce(v_n.beat -> 'unready_reasons', '[]'::jsonb) is not distinct from coalesce(p_beat -> 'unready_reasons', '[]'::jsonb)
           and (coalesce(v_n.beat ->> 'state', '') = 'draining') is not distinct from (coalesce(p_beat ->> 'state', '') = 'draining')
           and (v_n.drained or v_n.degraded or not spawn_node_ready(p_beat)
                or (((v_n.host_fault_strikes = 0 or (v_n.host_fault_strike_at_ms is not null and v_now - v_n.host_fault_strike_at_ms < c_strike_decay_ms))
                     and (v_n.gate_fault_strikes = 0 or (v_n.gate_fault_strike_at_ms is not null and v_now - v_n.gate_fault_strike_at_ms < c_strike_decay_ms)))
                    and not exists (select 1 from spawn_remote_jobs j where j.state = 'queued' and j.cell_id = v_n.cell_id)))
           and not exists (select 1 from spawn_remote_jobs j
                where j.node_id = p_node_id and j.state in ('leased', 'result_pending')
                  and not (j.state = 'leased' and exists (select 1 from jsonb_array_elements(v_held) r
                                where r ->> 'job_id' = j.job_id and r ->> 'lease_epoch' = j.lease_epoch::text))) then
            select * into v_rel from spawn_node_release r where r.id = 1;
            v_tc_platform := spawn_node_platform(v_n.spec -> 'labels');
            select * into v_tc from spawn_node_gate_toolchain where id = 1;
            if (v_rel.id is null or (v_rel.offer_node_id is distinct from p_node_id
                    and coalesce(p_beat -> 'upgrade' ->> 'state', '') not in ('upgrading', 'rolled_back')
                    and spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha)
                    and (v_rel.offer_node_id is null or v_rel.offer_seq is distinct from v_rel.seq
                         or v_rel.offer_at_ms is null or v_now - v_rel.offer_at_ms < c_offer_ttl_ms)))
               and (v_tc_platform is null or v_tc.id is null or not (v_tc.assets ? v_tc_platform)
                    or (case when (v_n.spec -> 'capacities_total' ->> 'gate_sandbox') ~ '^[0-9]{1,18}$'
                             then (v_n.spec -> 'capacities_total' ->> 'gate_sandbox')::bigint else 0 end) <= 0
                    or (spawn_node_tc_healthy(p_beat, v_tc.version, v_tc.assets -> v_tc_platform ->> 'sha256')
                        and spawn_node_tc_healthy(v_n.beat, v_tc.version, v_tc.assets -> v_tc_platform ->> 'sha256')
                        and not (v_tc.backoff ? p_node_id))) then
                v_warm := coalesce(array(select jsonb_array_elements_text(case when jsonb_typeof(p_beat -> 'warm_bases') = 'array'
                                   then p_beat -> 'warm_bases' else '[]'::jsonb end)), '{}');
                update spawn_node_state
                   set beat_seq = p_seq, seq_hi = greatest(seq_hi, p_seq), last_beat_ms = v_now, beat = p_beat, warm_bases = v_warm
                 where name = v_n.name and node_id = p_node_id and status = 'active' and boot_id = p_boot_id and beat_seq = v_n.beat_seq
                   and not lost_recorded and spec_sha256 is not distinct from (p_beat ->> 'spec_sha256')
                   and drained = v_n.drained and degraded = v_n.degraded
                   and host_fault_strikes = v_n.host_fault_strikes and gate_fault_strikes = v_n.gate_fault_strikes;
                if found then
                    if jsonb_array_length(v_held) > 0 then
                        for v_held_row in
                            select distinct r ->> 'job_id' as job_id, r ->> 'lease_epoch' as lease_epoch, r -> 'lease_epoch' as lease_epoch_json
                              from jsonb_array_elements(v_held) r
                             order by 1, 2
                        loop
                            update spawn_remote_jobs j
                               set state = 'leased', lease_expires_ms = v_now + v_ttl_ms, grace_until_ms = null,
                                   grant_seq = null, grant_lost_counts = j.grant_lost_counts - p_node_id
                             where j.job_id = v_held_row.job_id and j.node_id = p_node_id
                               and j.lease_epoch::text = v_held_row.lease_epoch
                               and (j.state = 'leased' or (j.state = 'result_pending' and j.boot_id = p_boot_id
                                    and (j.grace_until_ms is null or j.grace_until_ms >= v_now)))
                            returning j.job_id, j.lease_epoch into v_job.job_id, v_job.lease_epoch;
                            if found then
                                v_renewed := v_renewed || jsonb_build_array(jsonb_build_object('job_id', v_job.job_id, 'lease_epoch', v_job.lease_epoch));
                            else
                                v_fenced := v_fenced || jsonb_build_array(jsonb_build_object('job_id', v_held_row.job_id, 'lease_epoch', v_held_row.lease_epoch_json, 'reason', 'not_held'));
                            end if;
                        end loop;
                    end if;
                    return jsonb_build_object('ok', true, 'pubkey', encode(v_n.pubkey, 'base64'), 'name', v_n.name,
                        'server_time_ms', v_now, 'next_beat_ms', 5000, 'lease_ttl_s', v_ttl_ms / 1000, 'need_spec', false,
                        'need_sync', '{}'::jsonb, 'renewed', v_renewed, 'fenced', v_fenced, 'acked_results', '[]'::jsonb,
                        'grants', '[]'::jsonb, 'drain', v_n.drained);
                end if;
            end if;
        end if;
    end if;
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select * into v_auth
      from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, true, false,
               p_boot_id is null or p_boot_id !~ '^[0-9a-f]{32}$' or p_seq is null or p_seq < 1
               or jsonb_typeof(p_beat) is distinct from 'object' or not spawn_node_beat_valid(p_beat));
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    v_load1 := (p_beat ->> 'load1_milli')::bigint;
    v_warm := coalesce(array(select jsonb_array_elements_text(case when jsonb_typeof(p_beat -> 'warm_bases') = 'array'
                       then p_beat -> 'warm_bases' else '[]'::jsonb end)), '{}');
    -- A boot id's first 16 hex digits are the node's persistent boot counter.
    if v_n.boot_id is null or left(p_boot_id, 16) > left(v_n.boot_id, 16) then
        v_new_boot := true;
    elsif p_boot_id <> v_n.boot_id then
        return spawn_node_gw_err('stale_boot', v_now, v_pub);
    elsif p_seq <= v_n.beat_seq then
        return spawn_node_gw_err('replay', v_now, v_pub);
    end if;
    v_held := case when jsonb_typeof(p_beat -> 'leases') = 'array' then p_beat -> 'leases'
                   else '[]'::jsonb end;
    v_pending := case when jsonb_typeof(p_beat -> 'lease_results_pending') = 'array'
                      then p_beat -> 'lease_results_pending' else '[]'::jsonb end;
    -- A pending upload can extend live grace, never reopen it between sweeps.
    update spawn_remote_jobs j set state = 'result_pending', grace_until_ms = case
               when j.state = 'leased' then v_now + v_grace_ms
               else greatest(coalesce(j.grace_until_ms, v_now + v_grace_ms), least(v_now + v_grace_ms,
                       coalesce(j.lease_expires_ms, v_now) + greatest(v_grace_ms, 180000)))
           end
     where j.node_id = p_node_id and j.state in ('leased', 'result_pending')
       and (j.grace_until_ms is null or j.grace_until_ms >= v_now)
       and exists (select 1 from jsonb_array_elements(v_pending) r
                    where r ->> 'job_id' = j.job_id and r ->> 'lease_epoch' = j.lease_epoch::text);
    -- Gateway-restart reconciliation (Stream A4 Scenario 6): never resurrect a lease whose grace already expired.
    update spawn_remote_jobs j set state = 'leased', lease_expires_ms = v_now + v_ttl_ms, grace_until_ms = null
     where j.node_id = p_node_id and j.boot_id = p_boot_id and j.state = 'result_pending'
       and (j.grace_until_ms is null or j.grace_until_ms >= v_now)
       and exists (select 1 from jsonb_array_elements(v_held) r
                    where r ->> 'job_id' = j.job_id and r ->> 'lease_epoch' = j.lease_epoch::text);
    if v_new_boot then
        -- The process that held them is gone: fenced at once, no TTL wait.
        v_facts := v_facts || spawn_node_fence(p_node_id, v_n.name, array['leased'], null, null, 'boot_id_changed', false);
    else
        -- Split unheld leased jobs into: (1) unconfirmed grants (grant_seq is not null -> grant_lost, refund attempt),
        -- and (2) previously confirmed leases later dropped/self-fenced (grant_seq is null -> lease_dropped, no refund).
        select coalesce(array_agg(j.job_id), '{}') into v_keep
          from spawn_remote_jobs j
         where j.node_id = p_node_id and j.state = 'leased' and exists (select 1 from jsonb_array_elements(v_held) r
                        where r ->> 'job_id' = j.job_id and r ->> 'lease_epoch' = j.lease_epoch::text);
        update spawn_remote_jobs j set grant_seq = null, grant_lost_counts = j.grant_lost_counts - p_node_id
         where j.node_id = p_node_id and j.state = 'leased' and j.job_id = any(v_keep)
           and (j.grant_seq is not null or j.grant_lost_counts ? p_node_id);
        select coalesce(array_agg(j.job_id), '{}') into v_lost_jobs
          from spawn_remote_jobs j
         where j.node_id = p_node_id and j.state = 'leased' and j.grant_seq is not null
           and not (j.job_id = any(v_keep));
        select coalesce(array_agg(j.job_id), '{}') into v_dropped_jobs
          from spawn_remote_jobs j
         where j.node_id = p_node_id and j.state = 'leased' and j.grant_seq is null
           and not (j.job_id = any(v_keep));
        if cardinality(v_lost_jobs) > 0 then
            -- A missing grant answer is refunded, never a host fault.
            update spawn_remote_jobs j set grant_lost_counts = jsonb_set(j.grant_lost_counts, array[p_node_id],
                       to_jsonb(coalesce((j.grant_lost_counts ->> p_node_id)::integer, 0) + 1), true), excluded_nodes = case
                       when (coalesce((j.grant_lost_counts ->> p_node_id)::integer, 0) + 1) >= c_max_grant_lost_per_node
                            and not (p_node_id = any(j.excluded_nodes)) then array_append(j.excluded_nodes, p_node_id)
                       else j.excluded_nodes end
             where j.job_id = any(v_lost_jobs);
            v_facts := v_facts || spawn_node_fence(p_node_id, v_n.name, array['leased'], v_keep, v_lost_jobs, 'grant_lost', true);
        end if;
        if cardinality(v_dropped_jobs) > 0 then
            v_facts := v_facts || spawn_node_fence(p_node_id, v_n.name, array['leased'], v_keep, v_dropped_jobs, 'lease_dropped', false);
        end if;
    end if;
    with renewed as (
        update spawn_remote_jobs j set lease_expires_ms = v_now + v_ttl_ms
         where j.node_id = p_node_id and j.state = 'leased' and exists (select 1 from jsonb_array_elements(v_held) r
                        where r ->> 'job_id' = j.job_id and r ->> 'lease_epoch' = j.lease_epoch::text)
        returning j.job_id, j.lease_epoch)
    select coalesce(jsonb_agg(jsonb_build_object('job_id', job_id, 'lease_epoch', lease_epoch) order by job_id), '[]'::jsonb)
      into v_renewed from renewed;
    -- What the node holds and the ledger does not: it must stop and drop it.
    -- Held leases must still be 'leased' (so completed or past-grace leases are fenced immediately);
    -- Pending results have the same deadline. Already committed results are answered via v_acked.
    select coalesce(jsonb_agg(jsonb_build_object('job_id', u.r ->> 'job_id', 'lease_epoch', u.r -> 'lease_epoch',
                                                 'reason', 'not_held')), '[]'::jsonb) into v_fenced
      from (
          select r from jsonb_array_elements(v_held) r
           where not exists (select 1 from spawn_remote_jobs j
                              where j.job_id = r ->> 'job_id' and j.node_id = p_node_id
                                and j.lease_epoch::text = r ->> 'lease_epoch' and j.state = 'leased')
          union all
          select r from jsonb_array_elements(v_pending) r
           where not exists (select 1 from spawn_remote_jobs j
                              where j.job_id = r ->> 'job_id' and j.node_id = p_node_id
                                and j.lease_epoch::text = r ->> 'lease_epoch'
                                and j.state in ('leased', 'result_pending', 'completed')
                                and (j.grace_until_ms is null or j.grace_until_ms >= v_now))
      ) u;
    select coalesce(jsonb_agg(jsonb_build_object('job_id', r ->> 'job_id', 'lease_epoch', r -> 'lease_epoch')), '[]'::jsonb)
      into v_acked
      from jsonb_array_elements(v_pending) r
     where exists (select 1 from spawn_remote_jobs j
                    where j.job_id = r ->> 'job_id' and j.node_id = p_node_id
                      and j.lease_epoch::text = r ->> 'lease_epoch' and j.state = 'completed');
    v_need_spec := v_n.spec_sha256 is distinct from (p_beat ->> 'spec_sha256');
    -- Grants: at most two an answer, each within what the node says is free (L0, or spilled to L1), to a ready node.
    if not v_n.drained and not v_n.degraded and not v_need_spec and spawn_node_ready(p_beat) then
        if v_n.host_fault_strikes > 0 then
            if v_n.host_fault_strike_at_ms is null then
                v_n.host_fault_strike_at_ms := v_now;
                v_strike_dirty := true;
            elsif v_now - v_n.host_fault_strike_at_ms >= c_strike_decay_ms then
                v_n.host_fault_strikes := v_n.host_fault_strikes - 1;
                v_n.host_fault_strike_at_ms := case when v_n.host_fault_strikes > 0 then v_now else null end;
                v_strike_dirty := true;
            end if;
        end if;
        if v_n.gate_fault_strikes > 0 then
            if v_n.gate_fault_strike_at_ms is null then
                v_n.gate_fault_strike_at_ms := v_now;
                v_strike_dirty := true;
            elsif v_now - v_n.gate_fault_strike_at_ms >= c_strike_decay_ms then
                v_n.gate_fault_strikes := v_n.gate_fault_strikes - 1;
                v_n.gate_fault_strike_at_ms := case when v_n.gate_fault_strikes > 0 then v_now else null end;
                v_strike_dirty := true;
            end if;
        end if;
        if v_strike_dirty then
            update spawn_node_state
               set host_fault_strikes = v_n.host_fault_strikes,
                   host_fault_strike_at_ms = v_n.host_fault_strike_at_ms,
                   gate_fault_strikes = v_n.gate_fault_strikes,
                   gate_fault_strike_at_ms = v_n.gate_fault_strike_at_ms
             where name = v_n.name;
        end if;
        v_avail := spawn_node_avail(p_beat);
        for v_job in
            select j.* from spawn_remote_jobs j
             where j.state = 'queued' and j.cell_id = v_n.cell_id and exists (select 1 from spawn_remote_queue q
                            where q.job_id = j.job_id and q.cancelled_reason is null)
               and not (j.job_id = any(v_lost_jobs || v_dropped_jobs))
               and not (p_node_id = any(j.excluded_nodes))
               -- PR #400 recovery/pin dispatch.
               and (j.spec ->> 'target_node_id' is null or j.spec ->> 'target_node_id' = p_node_id)
               -- AR-5B/AR-5C generalized engine capability + sandbox gate (includes the #400 engine-identifier grammar predicate).
               and spawn_node_admits(v_n.name, v_n.spec, j) order by j.priority desc, j.enqueued_at_ms
             for update skip locked limit 32
        loop
            exit when v_granted >= c_max_grants;
            if not (v_job.requires <@ spawn_node_effective_holds(v_n.spec)) then
                -- need_registry_sync and its kin: never leased until held.
                if v_need_sync = '{}'::jsonb then
                    v_need_sync := v_job.requires - 'os' - 'arch' - 'pg';
                end if;
                continue;
            end if;
            select p.o_cost, p.o_rank into v_cost, v_rank
              from spawn_node_place(v_n.name, v_n.spec, v_avail, v_warm, v_load1, v_job) p;
            continue when v_cost is null;
            -- Leave the job, for a short while, to a node that ranks strictly better (fewer kind-scoped strikes first).
            if v_now - v_job.enqueued_at_ms < c_defer_ms and exists (
                   select 1 from spawn_node_state o
                    cross join lateral spawn_node_place(o.name, o.spec, spawn_node_avail(o.beat), o.warm_bases,
                                                        (o.beat ->> 'load1_milli')::bigint, v_job) q
                    where o.cell_id = v_n.cell_id and o.status = 'active' and o.node_id <> p_node_id
                      and not o.drained and not o.degraded and o.last_beat_ms >= v_now - c_fresh_ms
                      and o.spec_sha256 is not distinct from (o.beat ->> 'spec_sha256')
                      and spawn_node_ready(o.beat) and not (o.node_id = any(v_job.excluded_nodes))
                      and (v_job.spec ->> 'target_node_id' is null or v_job.spec ->> 'target_node_id' = o.node_id)
                      and q.o_rank is not null
                      and (array[case when v_job.kind in ('gate', 'gate_shadow') then o.gate_fault_strikes::bigint
                                      else o.host_fault_strikes::bigint end] || q.o_rank)
                        < (array[case when v_job.kind in ('gate', 'gate_shadow') then v_n.gate_fault_strikes::bigint
                                      else v_n.host_fault_strikes::bigint end] || v_rank)) then
                continue;
            end if;
            select coalesce(jsonb_object_agg(a.key, a.value::bigint - coalesce((v_cost ->> a.key)::bigint, 0)), '{}'::jsonb)
              into v_avail from jsonb_each_text(v_avail) a;
            -- Negotiate on the actual holder, including after re-placement. Keep the queued spec portable.
            v_driver := null;
            if v_job.kind='agent' and v_n.spec #>> '{versions,structured-driver}'='1'
                and jsonb_typeof(v_job.spec #> '{inputs,workspace}')='object'
                and coalesce(v_job.spec #>> '{inputs,initial_prompt}','')<>'' then
                select session_id into v_session from mission_tasks where id=v_job.task_id and state='delivered';
                if v_session is not null then
                    v_driver := case v_job.spec #>> '{inputs,engine}' when 'claude' then 'claude_stream'
                        when 'codex' then 'codex_appserver' when 'agy' then 'acp' end;
                end if;
            end if;
            update spawn_remote_jobs j set state = 'leased', node_id = p_node_id, boot_id = p_boot_id,
                   runtime_phase=case when v_driver is not null then 'starting' end, runtime_turn=null, runtime_detail=null,
                   holders = case when p_node_id = any(j.holders) then j.holders
                                  else array_append(j.holders, p_node_id) end,
                   lease_epoch = j.lease_epoch + 1, lease_expires_ms = v_now + v_ttl_ms,
                   leased_at_ms = v_now, grant_seq = p_seq, attempts = j.attempts + 1, grace_until_ms = null
             where j.job_id = v_job.job_id
            returning j.* into v_job;
            if v_driver is not null then
                v_job.spec := jsonb_set(v_job.spec,'{inputs}',(v_job.spec->'inputs') ||
                    jsonb_build_object('structured_driver',true,'driver_kind',v_driver,'session_id',v_session));
            end if;
            v_granted := v_granted + 1;
            -- The grant carries the chosen cost: the node routes by its key (`tmpfs_mb` L0, `scratch_mb` L1).
            v_grants := v_grants || jsonb_build_object(
                'job_id', v_job.job_id, 'lease_epoch', v_job.lease_epoch, 'kind', v_job.kind,
                'cost', v_cost, 'spec', v_job.spec, 'attempt', v_job.attempts, 'needs_baseline', v_job.base_commit is not null
                    and not (v_job.base_commit = any(v_warm)));
        end loop;
    end if;
    update spawn_node_state set boot_id = p_boot_id, boot_seen_ms = case when v_new_boot then v_now else boot_seen_ms end,
           beat_seq = p_seq, seq_hi = greatest(seq_hi, p_seq), last_beat_ms = v_now, beat = p_beat, lost_recorded = false,
           warm_bases = v_warm
     where name = v_n.name;
    -- Issue #350 R2/R3 offer rule with an ATOMIC fleet slot + persistent rollback circuit-breaker.
    v_progress := coalesce(jsonb_typeof(p_beat -> 'upgrade') = 'object' and (p_beat -> 'upgrade' ->> 'state') = 'upgrading'
        and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$', false);
    v_rolled_back := coalesce(jsonb_typeof(p_beat -> 'upgrade') = 'object' and (p_beat -> 'upgrade' ->> 'state') = 'rolled_back'
        and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$', false);
    select * into v_rel from spawn_node_release r where r.id = 1;
    if found and (v_rel.offer_node_id is distinct from p_node_id
            and not (case when v_progress then (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq else false end)
            and not (case when v_rolled_back then (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq else false end)
            and spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha) and (v_rel.offer_node_id is null
                 or v_rel.offer_seq is distinct from v_rel.seq or v_rel.offer_at_ms is null
                 or v_now - v_rel.offer_at_ms < c_offer_ttl_ms)) is not true then
        select * into v_rel from spawn_node_release r where r.id = 1 for update;
        if found then
        -- Persist any matching `rolled_back` report on the singleton release row so a subsequent
        -- restart / beat overwrite on the failing node can never re-enable rollout of the bad seq.
        if v_rolled_back and (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq then
            update spawn_node_release r set rolled_back = true,
                   offer_node_id = case when r.offer_node_id = p_node_id and r.offer_seq = r.seq then null else r.offer_node_id end,
                   offer_seq = case when r.offer_node_id = p_node_id and r.offer_seq = r.seq then null else r.offer_seq end,
                   offer_at_ms = case when r.offer_node_id = p_node_id and r.offer_seq = r.seq then null else r.offer_at_ms end
             where r.id = 1;
            v_rel.rolled_back := true;
            if v_rel.offer_node_id = p_node_id and v_rel.offer_seq = v_rel.seq then
                v_rel.offer_node_id := null;
                v_rel.offer_seq := null;
                v_rel.offer_at_ms := null;
            end if;
        end if;
        -- Reconcile a slot held by THIS node against the progress its just-persisted beat reports.
        if v_rel.offer_node_id = p_node_id and v_rel.offer_seq = v_rel.seq then
            if spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha) then
                update spawn_node_release r set offer_node_id = null, offer_seq = null, offer_at_ms = null
                 where r.id = 1;
                v_rel.offer_node_id := null;
                v_rel.offer_seq := null;
                v_rel.offer_at_ms := null;
            end if;
        end if;
        -- R3 P1#1: does THIS beat report active matching upgrade progress for the live seq? The exact wire state is.
        v_progress := jsonb_typeof(p_beat -> 'upgrade') = 'object' and (p_beat -> 'upgrade' ->> 'state') = 'upgrading'
            and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$' and (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq;
        -- R3 P1#1: an aged current-seq slot whose holder has no FRESH matching upgrading progress expires into a release-scoped per-node.
        if v_rel.offer_node_id is not null and v_rel.offer_seq = v_rel.seq and v_rel.offer_at_ms is not null
           and v_now - v_rel.offer_at_ms >= c_offer_ttl_ms then
            select exists (
                select 1 from spawn_node_state o
                 where o.node_id = v_rel.offer_node_id and o.status = 'active' and not o.lost_recorded
                   and o.beat -> 'upgrade' ->> 'state' = 'upgrading' and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                   and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq and o.last_beat_ms >= v_now - c_offer_ttl_ms
            ) into v_holder_progress;
            if not v_holder_progress then
                select coalesce(jsonb_object_agg(k, val), '{}'::jsonb) into v_cooldowns
                  from jsonb_each(coalesce(v_rel.offer_cooldowns, '{}'::jsonb)) e(k, val)
                 where (val #>> '{}') ~ '^[0-9]+$' and (val #>> '{}')::bigint > v_now;
                v_cooldowns := v_cooldowns || jsonb_build_object(v_rel.offer_node_id, v_now + c_offer_cooldown_ms);
                update spawn_node_release r set offer_node_id = null, offer_seq = null, offer_at_ms = null,
                       offer_cooldowns = v_cooldowns
                 where r.id = 1;
                v_rel.offer_node_id := null;
                v_rel.offer_seq := null;
                v_rel.offer_at_ms := null;
                v_rel.offer_cooldowns := v_cooldowns;
            end if;
        end if;
        -- R3 P1#1: a matching `upgrading` beat is real upgrade progress.
        if v_progress then
            select coalesce(jsonb_object_agg(k, val), '{}'::jsonb) into v_cooldowns
              from jsonb_each(v_rel.offer_cooldowns) e(k, val)
             where k <> p_node_id;
            update spawn_node_release r set offer_at_ms = case
                       when r.offer_node_id = p_node_id and r.offer_seq = r.seq then v_now else r.offer_at_ms end,
                   offer_cooldowns = v_cooldowns
             where r.id = 1;
            v_rel.offer_cooldowns := v_cooldowns;
            if v_rel.offer_node_id = p_node_id and v_rel.offer_seq = v_rel.seq then
                v_rel.offer_at_ms := v_now;
            end if;
        end if;
        -- Evaluate the offer.
        select jsonb_build_object('seq', v_rel.seq, 'tag', v_rel.tag, 'build_sha', v_rel.build_sha, 'assets', v_rel.assets)
          into v_release
          from (select 1) as guard
         where not v_rel.rolled_back
           and v_rel.assets ? spawn_node_platform(v_n.spec -> 'labels')
           and not spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha)
           and not exists (select 1 from spawn_node_state o
                            where o.beat -> 'upgrade' ->> 'state' = 'upgrading' and o.status = 'active' and not o.lost_recorded
                              and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                              and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq
                              and o.last_beat_ms >= v_now - c_offer_ttl_ms) and not exists (select 1 from spawn_node_state o
                            where o.beat -> 'upgrade' ->> 'state' = 'rolled_back'
                              and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                              and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq)
           and not exists (select 1 from spawn_node_release h
                            where h.id = 1 and h.offer_node_id is not null and h.offer_seq = h.seq
                              and h.offer_at_ms >= v_now - c_offer_ttl_ms and h.offer_node_id <> p_node_id
                              and exists (select 1 from spawn_node_state o
                                            where o.node_id = h.offer_node_id and o.status = 'active' and not o.lost_recorded
                                              and o.last_beat_ms >= v_now - c_offer_ttl_ms)) and (v_progress
                or not (coalesce(v_rel.offer_cooldowns ->> p_node_id, '') ~ '^[0-9]+$'
                        and (v_rel.offer_cooldowns ->> p_node_id)::bigint > v_now));
        -- Atomic claim / same-holder re-offer.
        if v_release is not null then
            if v_rel.offer_node_id is distinct from p_node_id or v_rel.offer_seq is distinct from v_rel.seq then
                -- Fresh claim (an empty slot, an expired-and-cooled slot, a lost/revoked-cleared slot or a new seq).
                update spawn_node_release set offer_node_id = p_node_id, offer_seq = v_rel.seq, offer_at_ms = v_now,
                       offer_cooldowns = v_rel.offer_cooldowns - p_node_id
                 where id = 1;
                v_rel.offer_node_id := p_node_id;
                v_rel.offer_seq := v_rel.seq;
                v_rel.offer_at_ms := v_now;
                v_rel.offer_cooldowns := v_rel.offer_cooldowns - p_node_id;
            else
                -- Same holder + same seq on an ordinary beat.
                null;
            end if;
        end if;
        end if;
    end if;
    -- Control-plane gate toolchain auto-push, failure detection, and backoff-paced re-push.
    v_tc_platform := spawn_node_platform(v_n.spec -> 'labels');
    if v_tc_platform is not null
       and (case when (v_n.spec -> 'capacities_total' ->> 'gate_sandbox') ~ '^[0-9]{1,18}$'
                 then (v_n.spec -> 'capacities_total' ->> 'gate_sandbox')::bigint else 0 end) > 0 then
        select * into v_tc from spawn_node_gate_toolchain where id = 1;
        if found and v_tc.assets ? v_tc_platform then
            v_tc_asset := v_tc.assets -> v_tc_platform;
            v_tc_beat := case when jsonb_typeof(p_beat -> 'gate_toolchain') = 'object'
                              then p_beat -> 'gate_toolchain' end;
            v_tc_healthy := spawn_node_tc_healthy(p_beat, v_tc.version, v_tc_asset ->> 'sha256');
            v_tc_prev_healthy := spawn_node_tc_healthy(v_n.beat, v_tc.version, v_tc_asset ->> 'sha256');
            if not (v_tc_healthy and not (v_tc.backoff ? p_node_id)) then
                select * into v_tc from spawn_node_gate_toolchain where id = 1 for update;
                if found and v_tc.assets ? v_tc_platform then
                    v_tc_asset := v_tc.assets -> v_tc_platform;
                    v_tc_healthy := spawn_node_tc_healthy(p_beat, v_tc.version, v_tc_asset ->> 'sha256');
                    v_tc_prev_healthy := spawn_node_tc_healthy(v_n.beat, v_tc.version, v_tc_asset ->> 'sha256');
                    if v_tc_healthy then
                        if v_tc.backoff ? p_node_id then
                            update spawn_node_gate_toolchain set backoff = backoff - p_node_id where id = 1;
                        end if;
                    else
                        v_tc_entry := coalesce(v_tc.backoff -> p_node_id, '{}'::jsonb);
                        v_tc_beat_seq := case when (v_tc_beat ->> 'seq') ~ '^[0-9]{1,16}$'
                                              then (v_tc_beat ->> 'seq')::bigint end;
                        v_tc_beat_attempts := case when (v_tc_beat ->> 'attempts') ~ '^[0-9]{1,5}$'
                                                   then (v_tc_beat ->> 'attempts')::bigint else 0 end;
                        v_tc_skip_offer := false;
                        if v_tc_beat is not null and (v_tc_beat ->> 'state') = 'syncing'
                           and v_tc_beat_seq = v_tc.seq then
                            v_tc_syncing_since := case when (v_tc_entry ->> 'syncing_since_ms') ~ '^[0-9]{1,18}$'
                                                       then (v_tc_entry ->> 'syncing_since_ms')::bigint end;
                            if v_tc_syncing_since is null then
                                v_tc_syncing_since := v_now;
                                v_tc_entry := v_tc_entry || jsonb_build_object('syncing_since_ms', v_now);
                                update spawn_node_gate_toolchain
                                   set backoff = jsonb_set(backoff, array[p_node_id], v_tc_entry, true)
                                 where id = 1;
                            end if;
                            if v_now - v_tc_syncing_since < c_tc_sync_ttl_ms then
                                v_tc_skip_offer := true;
                            end if;
                        elsif v_tc_beat is not null and (v_tc_beat ->> 'state') = 'failed'
                           and v_tc_beat_seq = v_tc.seq then
                            v_tc_prev_fseq := case when (v_tc_entry ->> 'last_failed_seq') ~ '^[0-9]{1,16}$'
                                                   then (v_tc_entry ->> 'last_failed_seq')::bigint end;
                            v_tc_prev_fatt := case when (v_tc_entry ->> 'last_failed_attempts') ~ '^[0-9]{1,10}$'
                                                   then (v_tc_entry ->> 'last_failed_attempts')::bigint end;
                            if v_tc_prev_fseq is null
                               or (v_tc_entry ? 'syncing_since_ms')
                               or coalesce(v_tc_beat_seq, 0) > v_tc_prev_fseq
                               or (coalesce(v_tc_beat_seq, 0) = v_tc_prev_fseq
                                   and v_tc_beat_attempts > coalesce(v_tc_prev_fatt, -1)) then
                                v_tc_attempts := coalesce(case when (v_tc_entry ->> 'attempts') ~ '^[0-9]{1,10}$'
                                                               then (v_tc_entry ->> 'attempts')::bigint end, 0) + 1;
                                v_tc_delay_ms := least(1800000::bigint,
                                    30000::bigint * power(2::numeric, least(v_tc_attempts - 1, 6))::bigint);
                                v_tc_entry := (v_tc_entry - 'syncing_since_ms') || jsonb_build_object(
                                    'attempts', v_tc_attempts,
                                    'next_offer_ms', v_now + v_tc_delay_ms,
                                    'last_reason', v_tc_beat ->> 'reason',
                                    'last_failed_seq', coalesce(v_tc_beat_seq, 0),
                                    'last_failed_attempts', v_tc_beat_attempts);
                                update spawn_node_gate_toolchain
                                   set backoff = jsonb_set(backoff, array[p_node_id], v_tc_entry, true)
                                 where id = 1;
                                v_facts := v_facts || jsonb_build_array(jsonb_build_object(
                                    'name', v_n.name, 'type', 'node.gate_toolchain_failed',
                                    'fields', jsonb_build_object(
                                        'node_id', p_node_id, 'seq', v_tc.seq, 'version', v_tc.version,
                                        'reason', v_tc_beat ->> 'reason', 'attempts', v_tc_attempts,
                                        'next_offer_ms', v_now + v_tc_delay_ms)));
                            end if;
                        end if;
                        if not v_tc_skip_offer
                           and v_now >= coalesce(case when (v_tc_entry ->> 'next_offer_ms') ~ '^[0-9]{1,18}$'
                                                      then (v_tc_entry ->> 'next_offer_ms')::bigint end, 0) then
                            if v_tc_entry ? 'syncing_since_ms' then
                                v_tc_entry := v_tc_entry - 'syncing_since_ms';
                                update spawn_node_gate_toolchain
                                   set backoff = jsonb_set(backoff, array[p_node_id], v_tc_entry, true)
                                 where id = 1;
                            end if;
                            v_tc_offer := jsonb_build_object(
                                'seq', v_tc.seq, 'version', v_tc.version,
                                'url', v_tc_asset ->> 'url', 'sha256', v_tc_asset ->> 'sha256',
                                'size', (v_tc_asset ->> 'size')::bigint);
                        end if;
                    end if;
                else
                    v_tc_healthy := false;
                end if;
            end if;
            if v_tc_healthy and not v_tc_prev_healthy then
                v_facts := v_facts || jsonb_build_array(jsonb_build_object(
                    'name', v_n.name, 'type', 'node.gate_toolchain_ready',
                    'fields', jsonb_build_object(
                        'node_id', p_node_id, 'seq', v_tc.seq, 'version', v_tc.version,
                        'sha256', v_tc_asset ->> 'sha256', 'probe_sha256', v_tc_beat -> 'probe_sha256')));
            end if;
        end if;
    end if;
    -- Rows are done: the recorded transitions, under the append lock, last.
    if v_n.lost_recorded then
        v_facts := v_facts || jsonb_build_array(jsonb_build_object('name', v_n.name, 'type', 'node.back',
            'fields', jsonb_build_object('node_id', p_node_id, 'down_ms', v_now - v_n.last_beat_ms)));
    end if;
    -- Readiness, recorded only when it changes.
    if coalesce(v_n.beat -> 'unready_reasons', '[]'::jsonb) is distinct from coalesce(p_beat -> 'unready_reasons', '[]'::jsonb)
       or (coalesce(v_n.beat ->> 'state', '') = 'draining')
           is distinct from (coalesce(p_beat ->> 'state', '') = 'draining') then
        v_facts := v_facts || jsonb_build_array(jsonb_build_object('name', v_n.name,
            'type', case when spawn_node_ready(p_beat) then 'node.ready' else 'node.unready' end, 'fields', jsonb_build_object(
                'node_id', p_node_id, 'unready_reasons', coalesce(p_beat -> 'unready_reasons', '[]'::jsonb),
                'mem_avail_bytes', p_beat -> 'mem_avail_bytes',
                'ephemeral_ram_budget_bytes', p_beat -> 'ephemeral_ram_budget_bytes')));
    end if;
    select v_facts || coalesce(jsonb_agg(jsonb_build_object('name', v_n.name, 'type', 'remote_job.leased',
               'fields', jsonb_build_object('job_id', g ->> 'job_id', 'lease_epoch', g -> 'lease_epoch',
                                            'kind', g ->> 'kind', 'node_id', p_node_id, 'cost', g -> 'cost'),
               'key', 'remote_job:' || (g ->> 'job_id') || ':' || (g ->> 'lease_epoch') || ':leased')), '[]'::jsonb)
      into v_facts from jsonb_array_elements(v_grants) g;
    perform spawn_node_events(v_facts);
    return jsonb_build_object('ok', true, 'pubkey', v_pub, 'name', v_n.name, 'server_time_ms', v_now,
        -- 5 s busy or idle: an idle node must lease newly queued work well inside the 30 s default queue wait, even with ±20% node.
        'next_beat_ms', 5000, 'lease_ttl_s', v_ttl_ms / 1000, 'need_spec', v_need_spec, 'need_sync', v_need_sync,
        'renewed', v_renewed, 'fenced', v_fenced, 'acked_results', v_acked, 'grants', v_grants, 'drain', v_n.drained)
        -- Absent key (not a null) when no offer: the golden heartbeat answer and old-node parsers stay byte/shape stable.
        || case when v_release is not null then jsonb_build_object('release', v_release)
                else '{}'::jsonb end
        || case when v_tc_offer is not null then jsonb_build_object('gate_toolchain', v_tc_offer)
                else '{}'::jsonb end;
end $$;

-- 3 of 4. POST /node/v1/spec: the node's labels, totals and what it holds.
create or replace function spawn_node_gw_spec(p_node_id text, p_boot_id text, p_spec_sha256 text, p_spec jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
    v_auth record;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select * into v_auth
      from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, true, false,
               p_spec_sha256 is null or p_spec_sha256 !~ '^[0-9a-f]{64}$'
               or jsonb_typeof(p_spec) is distinct from 'object' or octet_length(p_spec::text) > 65536);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    if v_n.boot_id is distinct from p_boot_id then
        return spawn_node_gw_err('beat_first', v_now, v_pub);
    end if;
    if v_n.spec_sha256 is not distinct from p_spec_sha256 then
        return jsonb_build_object('ok', true, 'changed', false, 'pubkey', v_pub, 'server_time_ms', v_now);
    end if;
    update spawn_node_state set spec_sha256 = p_spec_sha256, spec = p_spec, spec_at_ms = v_now
     where name = v_n.name;
    perform spawn_node_events(jsonb_build_array(jsonb_build_object('name', v_n.name, 'type', 'node.spec_registered',
        'fields', jsonb_build_object('node_id', p_node_id, 'spec_sha256', p_spec_sha256,
                                     'holds', p_spec -> 'holds', 'labels', p_spec -> 'labels'),
        'key', 'node:' || p_node_id || ':spec:' || p_spec_sha256 || ':' || v_n.boot_id)));
    return jsonb_build_object('ok', true, 'changed', true, 'pubkey', v_pub, 'server_time_ms', v_now);
end $$;

-- 4 of 4. POST /node/v1/jobs/<job_id>/result: the fenced completion.
create or replace function spawn_node_gw_result(p_node_id text, p_job_id text, p_lease_epoch bigint, p_result jsonb
) returns boolean language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_done boolean;
    v_name text;
    v_boot text;
    v_kind text;
begin
    if jsonb_typeof(p_result) is distinct from 'object' or coalesce(p_result ->> 'result_sha256', '') !~ '^[0-9a-f]{64}$'
       or coalesce(p_result ->> 'log_sha256', '') !~ '^[0-9a-f]{64}$'
       or coalesce(p_result ->> 'log_bytes', '') !~ '^[0-9]{1,8}$'
       or coalesce(p_result ->> 'exit_code', '0') !~ '^-?[0-9]{1,9}$'
       -- The epoch the result names, when it names one, is the call's.
       or (p_result ? 'lease_epoch' and (jsonb_typeof(p_result -> 'lease_epoch') is distinct from 'number'
                or (p_result ->> 'lease_epoch') <> p_lease_epoch::text)) then
        return false;
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select n.name, n.boot_id into v_name, v_boot from spawn_node_state n
     where n.node_id = p_node_id and n.status = 'active'
       for share;
    if v_name is null then
        return false;
    end if;
    update spawn_remote_jobs set state = 'completed', finished_at_ms = v_now, exit_code = (p_result ->> 'exit_code')::integer,
           -- Stamped with its epoch, named or not (an IPC result may omit it): collection, GC and a retry read it there.
           result = p_result || jsonb_build_object('lease_epoch', p_lease_epoch), result_sha256 = p_result ->> 'result_sha256',
           log_sha256 = p_result ->> 'log_sha256', log_bytes = (p_result ->> 'log_bytes')::bigint,
           runtime_phase = case when runtime_phase is not null then 'done' else null end,
           lease_expires_ms = null, grace_until_ms = null
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state in ('leased', 'result_pending') and node_id = p_node_id
       -- The upload may outlast grace even after a successful preflight.
       and (grace_until_ms is null or grace_until_ms >= spawn_now_ms())
       -- Active leases require the current boot incarnation.
       and (state <> 'leased' or boot_id = v_boot) and (not (p_result ? 'boot_id') or p_result ->> 'boot_id' = v_boot
            or (state = 'result_pending' and p_result ->> 'boot_id' = boot_id))
       and (not (p_result ? 'node_id') or p_result ->> 'node_id' = p_node_id)
       -- An agent's return (its bundle and report) comes from an agent job only.
       and (kind = 'agent' or not (p_result ? 'agent_return'))
    returning true, kind into v_done, v_kind;
    if v_done then
        perform spawn_node_events(jsonb_build_array(jsonb_build_object('name', v_name, 'type', 'remote_job.completed',
            'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', p_lease_epoch, 'kind', v_kind, 'node_id', p_node_id,
                                         'exit_code', p_result -> 'exit_code', 'seconds', p_result -> 'seconds',
                                         'result_sha256', p_result ->> 'result_sha256'),
            'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':completed')));
        return true;
    end if;
    -- A retry of the result stored (its answer lost).
    return spawn_node_gw_result_preflight(p_node_id, p_job_id, p_lease_epoch, p_result ->> 'result_sha256') = 'acked';
end $$;

-- What a result of node `p_node_id` for `p_job_id` at `p_lease_epoch`, its metadata line hashing to `p_result_sha256`, comes to, read.
create or replace function spawn_node_gw_result_preflight(
    p_node_id text, p_job_id text, p_lease_epoch bigint, p_result_sha256 text
) returns text language sql stable security definer as $$
    select case
             when not exists (select 1 from spawn_node_state n
                               where n.node_id = p_node_id and n.status = 'active') then 'fenced'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id and coalesce(j.result ->> 'lease_epoch', j.lease_epoch::text)
                                 = p_lease_epoch::text and j.node_id = p_node_id and j.state = 'completed'
                             and j.result_sha256 = p_result_sha256) then 'acked'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id and j.lease_epoch = p_lease_epoch and j.node_id = p_node_id
                             and (j.state <> 'leased' or j.boot_id = (select n.boot_id from spawn_node_state n
                                                   where n.node_id = p_node_id)) and j.state in ('leased', 'result_pending')
                             and (j.grace_until_ms is null or j.grace_until_ms >= spawn_now_ms()))
               then 'accept'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id and coalesce(j.result ->> 'lease_epoch', j.lease_epoch::text)
                                 = p_lease_epoch::text and j.node_id = p_node_id and j.state = 'completed') then 'conflict'
             else 'fenced'
           end $$;

-- 5 of 5. POST /node/v1/agent-events: local-fusion incremental agent.observed ingest pushed by an active enrolled spawn-node host.
create or replace function spawn_node_gw_agent_events(p_node_id text, p_boot_id text, p_terminal text, p_payload jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
    v_auth record;
    v_address text;
    v_slug text;
    v_hash16 text;
    v_agent text;
    v_session text;
    v_events jsonb;
    v_ev jsonb;
    v_key text;
    v_kind jsonb;
    v_detail jsonb;
    v_ev_kind jsonb;
    v_received integer;
    v_inserted_count integer := 0;
    v_dedup_count integer := 0;
    v_ev_id bigint;
    v_inserted boolean;
    v_latest_id bigint := null;
    v_execution text;
    v_usage jsonb;
    v_usage_inserted integer := 0;
    v_usage_dropped integer := 0;
begin
    perform spawn_lock_migrate_shared();
    select * into v_auth from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, false);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    if coalesce(p_terminal, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$' then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_address := v_n.name || '/' || p_terminal;
    if coalesce(v_n.name, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$' or octet_length(v_address) > 256 then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    -- The job this terminal runs (an agent's terminal is its job), when this node holds it or ever held it.
    select 'exec_' || j.job_id into v_execution from spawn_remote_jobs j
     where j.job_id = p_terminal and j.kind = 'agent' and (j.node_id = p_node_id or p_node_id = any(j.holders)
            or p_node_id = any(j.excluded_nodes));
    if p_payload is null or jsonb_typeof(p_payload) is distinct from 'object' then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_events := p_payload -> 'events';
    if v_events is null or jsonb_typeof(v_events) is distinct from 'array' or jsonb_array_length(v_events) > 200 then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_received := jsonb_array_length(v_events);
    -- The usage entries: at most 200 `model.usage` events, each with the members spawn_cost_record reads.
    v_usage := coalesce(p_payload -> 'usage', '[]'::jsonb);
    if jsonb_typeof(v_usage) is distinct from 'array' or jsonb_array_length(v_usage) > 200 then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    for v_ev in select value from jsonb_array_elements(v_usage) loop
        v_key := v_ev ->> 'source_event_id';
        v_detail := v_ev #> '{kind,detail}';
        if jsonb_typeof(v_ev) is distinct from 'object' or jsonb_typeof(v_ev -> 'source_event_id') is distinct from 'string'
           or coalesce(v_key, '') = '' or octet_length(v_key) > 256 or v_key ~ '[\x01-\x1f\x7f-\x9f]'
           or jsonb_typeof(v_ev -> 'kind') is distinct from 'object' or coalesce(v_ev #>> '{kind,name}', '') <> 'model.usage'
           or jsonb_typeof(v_detail) is distinct from 'object'
           or jsonb_typeof(v_detail -> 'message_id') is distinct from 'string' or coalesce(v_detail ->> 'message_id', '') = ''
           or octet_length(v_detail ->> 'message_id') > 256 or (v_detail ->> 'message_id') ~ '[\x01-\x1f\x7f-\x9f]'
           or jsonb_typeof(v_detail -> 'model') is distinct from 'string' or coalesce(v_detail ->> 'model', '') = ''
           or octet_length(v_detail ->> 'model') > 256 or (v_detail ->> 'model') ~ '[\x01-\x1f\x7f-\x9f]'
           or exists (select 1 from unnest(array['at_ms', 'input_tokens', 'output_tokens',
                                                 'cache_write_tokens', 'cache_read_tokens']) m
                       where jsonb_typeof(v_detail -> m) is distinct from 'number'
                          or (v_detail -> m)::text !~ '^[0-9]{1,16}$') then
            return spawn_node_gw_err('bad_request', v_now, v_pub);
        end if;
    end loop;
    for v_ev in select value from jsonb_array_elements(v_events) loop
        v_key := case when jsonb_typeof(v_ev) = 'object' then v_ev ->> 'source_event_id' end;
        v_kind := case when jsonb_typeof(v_ev) = 'object' then v_ev -> 'kind' end;
        if jsonb_typeof(v_ev) is distinct from 'object'
           or coalesce(v_key, '') = '' or octet_length(v_key) > 256 or v_key ~ '[\x01-\x1f\x7f-\x9f]'
           or v_kind is null or jsonb_typeof(v_kind) is distinct from 'object'
           or coalesce(v_kind ->> 'name', '') <> 'agent.observed'
           or jsonb_typeof(v_kind -> 'detail') is distinct from 'object' then
            return spawn_node_gw_err('bad_request', v_now, v_pub);
        end if;
    end loop;
    v_slug := coalesce(nullif(lower(regexp_replace(left(v_address, 16), '[^A-Za-z0-9_-]', '_', 'g')), ''), 'term');
    v_hash16 := left(encode(sha256(convert_to(v_address, 'UTF8')), 'hex'), 16);
    v_agent := 'agent_term_' || v_slug || '_' || v_hash16;
    v_session := 'session_term_' || v_slug || '_' || v_hash16;
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    for v_ev in select value from jsonb_array_elements(v_events) loop
        v_detail := ((v_ev -> 'kind' -> 'detail') - 'managed_session_id') || jsonb_build_object('terminal_address', v_address);
        v_ev_kind := jsonb_set(v_ev -> 'kind', '{detail}', v_detail, true);
        select a.out_id, a.out_inserted into v_ev_id, v_inserted
          from spawn_append_trusted(v_agent, v_session, v_execution, 'observer', v_ev ->> 'source_event_id', v_ev_kind) a;
        if v_inserted then
            v_inserted_count := v_inserted_count + 1;
        else
            v_dedup_count := v_dedup_count + 1;
        end if;
        if v_latest_id is null or v_ev_id > v_latest_id then
            v_latest_id := v_ev_id;
        end if;
    end loop;
    if v_execution is null then
        v_usage_dropped := jsonb_array_length(v_usage);
    else
        for v_ev in select value from jsonb_array_elements(v_usage) loop
            select a.out_inserted into v_inserted
              from spawn_append_trusted(v_agent, v_session, v_execution, 'usage', v_ev ->> 'source_event_id',
                       jsonb_set(v_ev -> 'kind', '{detail,message_id}', to_jsonb('remote:' || p_terminal || ':'
                                          || (v_ev #>> '{kind,detail,message_id}')))) a;
            if v_inserted then
                v_usage_inserted := v_usage_inserted + 1;
            end if;
        end loop;
    end if;
    return jsonb_build_object('ok', true, 'pubkey', v_pub, 'server_time_ms', v_now, 'terminal_address', v_address,
        'agent_id', v_agent, 'session_id', v_session, 'received', v_received, 'inserted', v_inserted_count,
        'deduplicated', v_dedup_count, 'latest_event_id', v_latest_id, 'execution_id', v_execution,
        'usage_inserted', v_usage_inserted, 'usage_dropped', v_usage_dropped);
end $$;

-- 6 of 7. CAS sync authorization (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/...`).
create or replace function spawn_node_gw_cas_auth(
    p_node_id text, p_boot_id text, p_job_id text, p_lease_epoch bigint, p_write boolean
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_j spawn_remote_jobs;
    v_pub text;
    v_auth record;
    v_job_ids text[];
    v_roots jsonb := '[]'::jsonb;
begin
    perform spawn_lock_migrate_shared();
    select * into v_auth
      from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, false, true,
               coalesce(p_job_id, '') = '' or p_lease_epoch is null or p_lease_epoch <= 0 or p_write is null);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    select j.* into v_j from spawn_remote_jobs j where j.job_id = p_job_id;
    if not found or v_j.node_id is distinct from p_node_id or v_j.boot_id is distinct from p_boot_id
       or v_j.grace_until_ms < spawn_now_ms()
       or v_j.lease_epoch is distinct from p_lease_epoch or v_j.state not in ('leased', 'result_pending') then
        return spawn_node_gw_err('lease_fenced', v_now, v_pub);
    end if;
    -- PR#399 R2 P1 #5: the job-scoped CAS grant roots (this job plus its recovered parent job, if any).
    v_job_ids := array[p_job_id, v_j.spec ->> 'recovered_from_job_id'];
    select coalesce(jsonb_agg(distinct d), '[]'::jsonb) into v_roots
      from (
        select d from (
            select unnest(array[ j.spec ->> 'base_snapshot', j.spec ->> 'snapshot', j.spec #>> '{workspace,snapshot}',
                j.spec #>> '{checkpoint,snapshot_digest}', j.spec #>> '{checkpoint,context_bundle_digest}',
                j.spec #>> '{checkpoint,transcript_tail_digest}', j.spec #>> '{inputs,base_snapshot}',
                j.spec #>> '{inputs,snapshot}', j.spec #>> '{inputs,workspace,snapshot}',
                j.spec #>> '{inputs,checkpoint,snapshot_digest}', j.spec #>> '{inputs,checkpoint,context_bundle_digest}',
                j.spec #>> '{inputs,checkpoint,transcript_tail_digest}' ]) as d
              from spawn_remote_jobs j where j.job_id = any(v_job_ids)) spec_roots
         where d ~ '^sha256:[0-9a-f]{64}$'
        union
        select s.id
          from spawn_remote_jobs j
          join spawn_snapshots s on s.git_oid = coalesce(nullif(btrim(j.spec ->> 'base_commit'), ''), j.base_commit)
         where j.job_id = any(v_job_ids)
           and coalesce(nullif(btrim(j.spec ->> 'base_commit'), ''), j.base_commit) ~ '^[0-9a-f]{40}$'
        union
        select unnest(array[c.snapshot_digest, c.tree_digest, c.parent_snapshot_digest,
                            c.context_bundle_digest, c.transcript_tail_digest])
          from spawn_remote_checkpoints c where c.job_id = any(v_job_ids)) authorized(d);
    -- PR#399 R5 P1-3: canonical projected git OIDs for the authorized roots that already have a ledger row.
    return jsonb_build_object('ok', true, 'pubkey', v_pub, 'server_time_ms', v_now, 'authorized_roots', v_roots,
        'known_snapshot_oids', coalesce((
            select jsonb_object_agg(s.id, s.git_oid)
              from spawn_snapshots s
             where s.git_oid ~ '^[0-9a-f]{40}$' and s.id in (select jsonb_array_elements_text(v_roots))), '{}'::jsonb));
end $$;

-- 7 of 7. POST /node/v1/jobs/<job_id>/checkpoint.
create or replace function spawn_node_gw_checkpoint(
    p_node_id text, p_boot_id text, p_job_id text, p_lease_epoch bigint, p_checkpoint jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_j spawn_remote_jobs;
    v_existing spawn_remote_checkpoints;
    v_pub text;
    v_auth record;
    v_turn_seq bigint;
    v_max_seq bigint;
    v_snapshot text;
    v_tree text;
    v_parent text;
    v_bundle text;
    v_tail text;
    v_native text;
    v_src_ev text;
    v_idem text;
    v_reason text;
    v_summary text;
    v_delta bigint;
    v_project text;
    v_old_snapshot text;
    v_ref_seq bigint;
    v_git_oid text;
    -- PR#399 R6 P1-3: optional exact parent-digest list of the projected Git commit and the canonical snapshot id the ref ledger must.
    v_snapshot_parents jsonb;
    v_parents text[];
    v_ref_snapshot text;
    v_inserted_snapshot text;
    -- Scalar projections of an existing spawn_snapshots row.
    v_existing_id text;
    v_existing_git_oid text;
    v_existing_tree text;
    v_existing_parents text[];
    -- PR#399 R7 P1-1: the canonical row's lifecycle state.
    v_existing_state text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select * into v_auth
      from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, false, true,
               coalesce(p_job_id, '') = '' or p_lease_epoch is null or p_lease_epoch <= 0);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    if p_checkpoint is null or jsonb_typeof(p_checkpoint) is distinct from 'object'
       or coalesce(p_checkpoint ->> 'turn_seq', '') !~ '^[0-9]{1,16}$' then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_turn_seq := (p_checkpoint ->> 'turn_seq')::bigint;
    v_snapshot := p_checkpoint ->> 'snapshot_digest';
    v_tree := p_checkpoint ->> 'tree_digest';
    v_parent := p_checkpoint ->> 'parent_snapshot_digest';
    v_bundle := p_checkpoint ->> 'context_bundle_digest';
    v_tail := p_checkpoint ->> 'transcript_tail_digest';
    v_native := p_checkpoint ->> 'native_session_id';
    v_src_ev := p_checkpoint ->> 'source_event_id';
    v_idem := p_checkpoint ->> 'idempotency_key';
    v_reason := coalesce(p_checkpoint ->> 'reason', 'turn_end');
    v_summary := p_checkpoint ->> 'summary';
    -- PR#399 R5 P1-3 / R6 P1-4: the gateway projects the canonical Git OID 1:1 with CasMerkleStore and carries it on every checkpoint.
    v_git_oid := nullif(btrim(p_checkpoint ->> 'git_oid'), '');
    -- R6 P1-3: optional JSON array of the checkpoint commit's exact parent snapshot digests (the gateway ClosureGraph parents).
    v_snapshot_parents := p_checkpoint -> 'snapshot_parents';
    if v_turn_seq < 1 or coalesce(v_snapshot, '') !~ '^sha256:[0-9a-f]{64}$' or coalesce(v_tree, '') !~ '^sha256:[0-9a-f]{64}$'
       or (v_parent is not null and v_parent !~ '^sha256:[0-9a-f]{64}$')
       or (v_bundle is not null and v_bundle !~ '^sha256:[0-9a-f]{64}$')
       or (v_tail is not null and v_tail !~ '^sha256:[0-9a-f]{64}$') or coalesce(v_git_oid, '') !~ '^[0-9a-f]{40}$'
       or coalesce(v_src_ev, '') = '' or octet_length(v_src_ev) > 256 or coalesce(v_idem, '') = '' or octet_length(v_idem) > 256
       or v_reason not in ('periodic', 'pre_drain', 'preempt', 'turn_end', 'final', 'manual') then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    -- Validate the optional parents array shape element-by-element before any ledger write.
    if v_snapshot_parents is not null and v_snapshot_parents <> 'null'::jsonb then
        if jsonb_typeof(v_snapshot_parents) <> 'array' or exists (
               select 1
                 from jsonb_array_elements(v_snapshot_parents) as e
                where jsonb_typeof(e) <> 'string' or (e #>> '{}') !~ '^sha256:[0-9a-f]{64}$') then
            return spawn_node_gw_err('bad_request', v_now, v_pub);
        end if;
        select coalesce(array_agg(value #>> '{}' order by ordinality), '{}'::text[]) into v_parents
          from jsonb_array_elements(v_snapshot_parents) with ordinality as e(value, ordinality);
    else
        v_parents := case when v_parent is null then '{}'::text[] else array[v_parent] end;
    end if;
    if p_checkpoint ? 'delta_bytes' and (p_checkpoint -> 'delta_bytes') <> 'null'::jsonb then
        if coalesce(p_checkpoint ->> 'delta_bytes', '') !~ '^[0-9]{1,16}$' then
            return spawn_node_gw_err('bad_request', v_now, v_pub);
        end if;
        v_delta := (p_checkpoint ->> 'delta_bytes')::bigint;
    end if;
    select j.* into v_j from spawn_remote_jobs j where j.job_id = p_job_id for update;
    if not found or v_j.node_id is distinct from p_node_id or v_j.boot_id is distinct from p_boot_id
       or v_j.grace_until_ms < spawn_now_ms()
       or v_j.lease_epoch is distinct from p_lease_epoch or v_j.state not in ('leased', 'result_pending') then
        return spawn_node_gw_err('lease_fenced', v_now, v_pub);
    end if;
    v_project := coalesce(nullif(btrim(v_j.spec #>> '{inputs,workspace,repo}'), ''),
        nullif(btrim(v_j.spec -> 'workspace' ->> 'repo'), ''), '_remote_checkpoints');
    select c.* into v_existing
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id and c.idempotency_key = v_idem;
    if found then
        -- PR#399 R2 P1 #6: an idempotency key identifies one exact checkpoint submission.
        if v_existing.lease_epoch is not distinct from p_lease_epoch and v_existing.turn_seq is not distinct from v_turn_seq
           and v_existing.snapshot_digest is not distinct from v_snapshot and v_existing.tree_digest is not distinct from v_tree
           and v_existing.parent_snapshot_digest is not distinct from v_parent
           and v_existing.context_bundle_digest is not distinct from v_bundle
           and v_existing.transcript_tail_digest is not distinct from v_tail
           and v_existing.native_session_id is not distinct from v_native
           and v_existing.source_event_id is not distinct from v_src_ev and v_existing.reason is not distinct from v_reason
           and v_existing.summary is not distinct from v_summary and v_existing.delta_bytes is not distinct from v_delta then
            select s.id into v_ref_snapshot from spawn_snapshots s where s.id = v_existing.snapshot_digest;
            if not found then
                select s.id into v_ref_snapshot from spawn_snapshots s where s.git_oid = v_git_oid;
            end if;
            select l.seq, l.old_snapshot, l.new_snapshot into v_ref_seq, v_old_snapshot, v_ref_snapshot
              from spawn_ref_log l
             where l.project = v_project and l.name = 'remote-ckpt/' || p_job_id
               and l.new_snapshot = v_ref_snapshot and l.at_ms = v_existing.recorded_at_ms
               and l.reason = 'remote_checkpoint'
             order by l.seq desc limit 1;
            if not found then
                return spawn_node_gw_err('unavailable', v_now, v_pub);
            end if;
            return jsonb_build_object('ok', true, 'dedup', true, 'recorded_at_ms', v_existing.recorded_at_ms,
                'pubkey', v_pub, 'server_time_ms', v_now,
                'ref_seq', v_ref_seq, 'ref_project', v_project, 'ref_name', 'remote-ckpt/' || p_job_id, 'old_snapshot', v_old_snapshot,
                'ref_snapshot', v_ref_snapshot, 'git_oid', v_git_oid);
        end if;
        return spawn_node_gw_err('idempotency_conflict', v_now, v_pub);
    end if;
    select coalesce(max(c.turn_seq), 0) into v_max_seq
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id and c.lease_epoch = p_lease_epoch;
    if v_turn_seq <= v_max_seq then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    insert into spawn_remote_checkpoints (job_id, lease_epoch, turn_seq, node_id, snapshot_digest, tree_digest,
        parent_snapshot_digest, context_bundle_digest, transcript_tail_digest,
        native_session_id, source_event_id, idempotency_key, reason, summary, delta_bytes, recorded_at_ms) values (
        p_job_id, p_lease_epoch, v_turn_seq, p_node_id, v_snapshot, v_tree, v_parent, v_bundle, v_tail,
        v_native, v_src_ev, v_idem, v_reason, v_summary, v_delta, v_now);
    -- PR#399 R6 P1-3: canonicalize the checkpoint snapshot row with the same three-step rule as `spawn_snapshot_record`.
    perform pg_advisory_xact_lock(1399957360);
    insert into spawn_snapshots (id, git_oid, tree, parents, project, state, created_at_ms) values (v_snapshot, v_git_oid,
        v_tree, v_parents, v_project, 'live', v_now)
    on conflict do nothing
    returning id into v_inserted_snapshot;
    if v_inserted_snapshot is not null then
        v_ref_snapshot := v_inserted_snapshot;
    else
        select id, git_oid, tree, parents, state into v_existing_id, v_existing_git_oid, v_existing_tree, v_existing_parents,
               v_existing_state
          from spawn_snapshots
         where id = v_snapshot;
        if found then
            if v_existing_git_oid = v_git_oid and v_existing_tree = v_tree
               and v_existing_parents is not distinct from v_parents then
                if v_existing_state <> 'live' then
                    raise exception 'snapshot % is %, not live', v_existing_id, v_existing_state using errcode = '55000';
                end if;
                v_ref_snapshot := v_existing_id;
            else
                raise exception 'checkpoint snapshot % is recorded already with different content',
                    v_snapshot using errcode = '23505';
            end if;
        else
            select id, tree, parents, state into v_existing_id, v_existing_tree, v_existing_parents, v_existing_state
              from spawn_snapshots
             where git_oid = v_git_oid;
            if found then
                if v_existing_tree = v_tree and v_existing_parents is not distinct from v_parents then
                    if v_existing_state <> 'live' then
                        raise exception 'snapshot % is %, not live', v_existing_id, v_existing_state using errcode = '55000';
                    end if;
                    v_ref_snapshot := v_existing_id;
                else
                    raise exception 'git_oid % is recorded already as snapshot % with different content',
                        v_git_oid, v_existing_id using errcode = '23505';
                end if;
            else
                raise exception 'checkpoint snapshot % conflicts with a row that is not visible',
                    v_snapshot using errcode = '23505';
            end if;
        end if;
    end if;
    select s.snapshot into v_old_snapshot
      from spawn_refs s
     where s.project = v_project and s.name = 'remote-ckpt/' || p_job_id;
    insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
    values (v_project, 'remote-ckpt/' || p_job_id, 'wip', v_ref_snapshot, v_now)
    on conflict (project, name) do update set snapshot = excluded.snapshot, kind = excluded.kind,
           updated_at_ms = excluded.updated_at_ms;
    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms) values (
        v_project, 'remote-ckpt/' || p_job_id, 'wip', v_old_snapshot, v_ref_snapshot, 'remote_checkpoint', v_now)
    returning seq into v_ref_seq;
    perform spawn_node_events(jsonb_build_array(jsonb_build_object('name', v_n.name, 'type', 'remote_job.checkpointed',
        'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', p_lease_epoch, 'turn_seq', v_turn_seq,
            'snapshot_digest', v_snapshot, 'tree_digest', v_tree, 'reason', v_reason),
        'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':ckpt:' || v_turn_seq)));
    return jsonb_build_object('ok', true, 'dedup', false, 'recorded_at_ms', v_now, 'pubkey', v_pub, 'server_time_ms', v_now,
        -- PR#399 R3 F2b: the gateway holds the unified refs-journal lock across this commit and appends the matching `refs.journal`.
        'ref_seq', v_ref_seq, 'ref_project', v_project, 'ref_name', 'remote-ckpt/' || p_job_id, 'old_snapshot', v_old_snapshot,
        -- R6 P1-3: the canonical spawn_snapshots id the ref row and log actually name.
        'ref_snapshot', v_ref_snapshot, 'git_oid', v_git_oid);
end $$;

-- 8 of 8. POST /node/v1/raw-sessions/segments (immutable SRW1 ciphertext metadata index).
create or replace function spawn_node_gw_raw_session_segment(
    p_node_id text, p_boot_id text, p_meta jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
    v_auth record;
    v_cell_id text;
    v_source_kind text;
    v_engine text;
    v_artifact_kind text;
    v_session_key text;
    v_logical_path text;
    v_job_id text;
    v_lease_epoch bigint;
    v_spawn_session_id text;
    v_native_session_id text;
    v_generation bigint;
    v_byte_offset bigint;
    v_plain_bytes bigint;
    v_plain_sha256 text;
    v_ciphertext_bytes bigint;
    v_ciphertext_sha256 text;
    v_recipient_key_id text;
    v_storage_backend text;
    v_storage_key text;
    v_captured_at_ms bigint;
    v_id bigint;
    v_dedup boolean := false;
begin
    perform spawn_lock_migrate_shared();
    select * into v_auth from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, false);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_n := v_auth.out_node; v_pub := v_auth.out_pub;
    if p_meta is null or jsonb_typeof(p_meta) is distinct from 'object' then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_cell_id := p_meta ->> 'cell_id';
    v_source_kind := p_meta ->> 'source_kind';
    v_engine := p_meta ->> 'engine';
    v_artifact_kind := p_meta ->> 'artifact_kind';
    v_session_key := p_meta ->> 'session_key';
    v_logical_path := p_meta ->> 'logical_path';
    v_job_id := nullif(btrim(p_meta ->> 'job_id'), '');
    v_spawn_session_id := nullif(btrim(p_meta ->> 'spawn_session_id'), '');
    v_native_session_id := nullif(btrim(p_meta ->> 'native_session_id'), '');
    v_plain_sha256 := p_meta ->> 'plain_sha256';
    v_ciphertext_sha256 := p_meta ->> 'ciphertext_sha256';
    v_recipient_key_id := p_meta ->> 'recipient_key_id';
    v_storage_backend := p_meta ->> 'storage_backend';
    v_storage_key := p_meta ->> 'storage_key';
    if coalesce(v_cell_id, '') = '' or octet_length(v_cell_id) > 64
       or v_source_kind not in ('spawn_remote_job', 'spawn_bridge', 'guardian', 't3_code', 'claude_cli', 'codex_cli', 'agy_cli', 'gemini_cli', 'pa_wal', 'pa_phone', 'other')
       or coalesce(v_engine, '') = '' or octet_length(v_engine) > 32
       or v_artifact_kind not in ('native_transcript', 'wire_log', 'prompt_brief', 'pa_wal', 'pa_phone_trace', 'session_sidecar')
       or coalesce(v_session_key, '') = '' or octet_length(v_session_key) > 256
       or coalesce(v_logical_path, '') = '' or octet_length(v_logical_path) > 512
       or coalesce(v_plain_sha256, '') !~ '^[0-9a-f]{64}$'
       or coalesce(v_ciphertext_sha256, '') !~ '^[0-9a-f]{64}$'
       or coalesce(v_recipient_key_id, '') !~ '^[0-9a-f]{16}$'
       or v_storage_backend not in ('s3', 'local')
       or coalesce(v_storage_key, '') = '' or octet_length(v_storage_key) > 512
       or coalesce(p_meta ->> 'generation', '') !~ '^[0-9]{1,16}$'
       or coalesce(p_meta ->> 'byte_offset', '') !~ '^[0-9]{1,16}$'
       or coalesce(p_meta ->> 'plain_bytes', '') !~ '^[0-9]{1,16}$'
       or coalesce(p_meta ->> 'ciphertext_bytes', '') !~ '^[0-9]{1,16}$'
       or coalesce(p_meta ->> 'captured_at_ms', '') !~ '^[0-9]{1,16}$' then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    if p_meta ? 'lease_epoch' and (p_meta -> 'lease_epoch') <> 'null'::jsonb then
        if coalesce(p_meta ->> 'lease_epoch', '') !~ '^[0-9]{1,16}$' then
            return spawn_node_gw_err('bad_request', v_now, v_pub);
        end if;
        v_lease_epoch := (p_meta ->> 'lease_epoch')::bigint;
    end if;
    v_generation := (p_meta ->> 'generation')::bigint;
    v_byte_offset := (p_meta ->> 'byte_offset')::bigint;
    v_plain_bytes := (p_meta ->> 'plain_bytes')::bigint;
    v_ciphertext_bytes := (p_meta ->> 'ciphertext_bytes')::bigint;
    v_captured_at_ms := (p_meta ->> 'captured_at_ms')::bigint;
    if v_plain_bytes <= 0 or v_ciphertext_bytes < 52 or v_captured_at_ms <= 0 then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    insert into spawn_raw_session_segments (
        node_id, node_name, cell_id, source_kind, engine, artifact_kind, session_key, logical_path,
        job_id, lease_epoch, spawn_session_id, native_session_id, generation, byte_offset,
        plain_bytes, plain_sha256, ciphertext_bytes, ciphertext_sha256, recipient_key_id,
        storage_backend, storage_key, captured_at_ms, ingested_at_ms
    ) values (
        p_node_id, v_n.name, v_cell_id, v_source_kind, v_engine, v_artifact_kind, v_session_key, v_logical_path,
        v_job_id, v_lease_epoch, v_spawn_session_id, v_native_session_id, v_generation, v_byte_offset,
        v_plain_bytes, v_plain_sha256, v_ciphertext_bytes, v_ciphertext_sha256, v_recipient_key_id,
        v_storage_backend, v_storage_key, v_captured_at_ms, v_now
    )
    on conflict (node_id, session_key, generation, byte_offset, plain_sha256) do nothing
    returning id into v_id;
    if v_id is null then
        v_dedup := true;
        select s.id, s.storage_backend, s.storage_key
          into v_id, v_storage_backend, v_storage_key
          from spawn_raw_session_segments s
         where s.node_id = p_node_id and s.session_key = v_session_key
           and s.generation = v_generation and s.byte_offset = v_byte_offset
           and s.plain_sha256 = v_plain_sha256;
    end if;
    return jsonb_build_object(
        'ok', true, 'pubkey', v_pub, 'server_time_ms', v_now, 'node_name', v_n.name,
        'segment_id', v_id, 'dedup', v_dedup,
        'storage_backend', v_storage_backend, 'storage_key', v_storage_key
    );
end $$;

-- Owner side (never granted to the gateway).
create or replace function spawn_node_sweep() returns jsonb language plpgsql security definer as $$
declare
    v_lost_ms bigint := 30000;
    v_grace_ms bigint := 30000;
    -- Stream A4 Scenario 6 (N252 2026-12-06 12:14:39 incident).
    c_restart_grace_ms constant bigint := 60000;
    c_restart_cohort_min constant integer := 3;
    v_now bigint := spawn_now_ms();
    v_nodes text[];
    v_action_nodes text[];
    v_defer text[] := '{}';
    v_active_total bigint := 0;
    v_cohort_count integer := 0;
    v_cohort_detail jsonb := '[]'::jsonb;
    v_cohort_event jsonb := '[]'::jsonb;
    v_waiting integer;
    v_fenced integer := 0;
    v_cancelled integer := 0;
    v_lost jsonb;
    v_facts jsonb := '[]'::jsonb;
    v_term_facts jsonb := '[]'::jsonb;
    v_some jsonb;
    v_restart_grace integer := 0;
    v_n record;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sweeps the nodes; % may not', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select coalesce(p.lost_ms, 30000), coalesce(p.grace_ms, 30000) into v_lost_ms, v_grace_ms
      from (values (1)) as d(id)
      left join spawn_node_failover_policy p on p.id = d.id;
    select coalesce(array_agg(x.node_id order by x.name), '{}') into v_nodes
      from (select n.name, n.node_id from spawn_node_state n
             where n.node_id is not null and (exists (select 1 from spawn_remote_jobs j
                             where j.node_id = n.node_id and ((j.state = 'leased' and j.lease_expires_ms < v_now)
                                    or (j.state = 'result_pending' and j.grace_until_ms < v_now)))
                    or (n.status = 'active' and not n.lost_recorded and n.last_beat_ms < v_now - v_lost_ms)) order by n.name
               for update of n) x;
    -- The correlated restart cohort.
    select count(*), coalesce(jsonb_agg(jsonb_build_object('node_id', n.node_id, 'name', n.name,
               'last_seen_ms', n.last_beat_ms, 'silent_ms', v_now - n.last_beat_ms) order by n.name), '[]'::jsonb)
      into v_cohort_count, v_cohort_detail
      from spawn_node_state n
     where n.node_id = any(v_nodes) and n.status = 'active' and not n.lost_recorded and n.last_beat_ms < v_now - v_lost_ms
       and n.last_beat_ms >= v_now - (v_lost_ms + c_restart_grace_ms);
    select count(*) into v_active_total
      from spawn_node_state n where n.node_id is not null and n.status = 'active';
    if v_cohort_count >= c_restart_cohort_min and v_cohort_count * 2 >= greatest(v_active_total, 1) then
        select coalesce(array_agg(n.node_id order by n.name), '{}') into v_defer
          from spawn_node_state n
         where n.node_id = any(v_nodes) and n.status = 'active' and not n.lost_recorded and n.last_beat_ms < v_now - v_lost_ms
           and n.last_beat_ms >= v_now - (v_lost_ms + c_restart_grace_ms);
        v_restart_grace := cardinality(v_defer);
        v_cohort_event := jsonb_build_array(jsonb_build_object('name', 'control-plane', 'type', 'node.restart_grace',
            'fields', jsonb_build_object('cohort', v_restart_grace, 'active_nodes', v_active_total,
                'lost_ms', v_lost_ms, 'restart_grace_ms', c_restart_grace_ms, 'nodes', v_cohort_detail)));
    end if;
    -- Deferred cohort nodes take no action this pass; every other candidate follows the ordinary level-triggered sweep.
    v_action_nodes := array(select unnest(v_nodes) except select unnest(v_defer));
    with exp as (
        select job_id from spawn_remote_jobs
         where state = 'leased' and lease_expires_ms < v_now and node_id = any(v_action_nodes)
         order by job_id for update)
    update spawn_remote_jobs j set state = 'result_pending', grace_until_ms = v_now + v_grace_ms
      from exp where j.job_id = exp.job_id;
    get diagnostics v_waiting = row_count;
    for v_n in
        select n.name, n.node_id, array(select j.job_id from spawn_remote_jobs j
                      where j.node_id = n.node_id and j.state = 'result_pending' and j.grace_until_ms < v_now) as late
          from spawn_node_state n
         where n.node_id = any(v_action_nodes) order by n.name
    loop
        continue when cardinality(v_n.late) = 0;
        v_some := spawn_node_fence(v_n.node_id, v_n.name, array['result_pending'], null, v_n.late, 'lease_expired', false);
        v_fenced := v_fenced + jsonb_array_length(v_some);
        v_facts := v_facts || v_some;
    end loop;
    -- Recheck state under the row lock. A concurrent grant wins outright.
    with cancelled as (
        update spawn_remote_jobs j set state = 'cancelled', finished_at_ms = v_now, lease_epoch = j.lease_epoch + 1,
               runtime_phase = case when j.runtime_phase is not null then 'done' else null end,
               result = jsonb_build_object('cancelled_reason', q.cancelled_reason)
          from spawn_remote_queue q
         where j.job_id = q.job_id and j.kind = 'agent' and j.state = 'queued' and q.cancelled_reason is not null
        returning j.job_id, j.kind, j.lease_epoch, j.task_id, j.mission_id, j.result)
    select coalesce(jsonb_agg(jsonb_build_object('name', 'control-plane', 'type', 'remote_job.cancelled',
               'fields', (to_jsonb(c) - 'result') || c.result,
               'key', 'remote_job:' || c.job_id || ':' || c.lease_epoch || ':cancelled')
               order by c.job_id), '[]'::jsonb) into v_some from cancelled c;
    v_cancelled := jsonb_array_length(v_some);
    v_facts := v_facts || v_some;
    -- Fence leased/result_pending agent jobs whose task or mission is terminal (respecting return locks).
    with term as (
        select j2.job_id, case when t.state in ('landed','accepted','reported','landing','cancelled','failed','rejected')
                               then 'task_terminal' else 'mission_terminal' end as cancel_reason
          from spawn_remote_jobs j2 left join mission_tasks t on t.id = j2.task_id
          left join mission_missions m on m.id = coalesce(j2.mission_id, t.mission_id)
         where j2.kind = 'agent' and j2.state in ('leased', 'result_pending')
           and (t.state in ('landed','accepted','reported','landing','cancelled','failed','rejected')
                or m.state in ('done','dropped','cancelled','aborted'))
           and not exists (select 1 from spawn_remote_return_locks l where l.task_id = j2.task_id)
         order by j2.job_id for update of j2),
    terminal as (
        update spawn_remote_jobs j set state = 'cancelled', finished_at_ms = v_now, lease_epoch = j.lease_epoch + 1,
               node_id = null, boot_id = null, lease_expires_ms = null, grace_until_ms = null, grant_seq = null,
               runtime_phase = case when j.runtime_phase is not null then 'done' else null end,
               result = coalesce(j.result, '{}'::jsonb) || jsonb_build_object('cancelled_reason', term.cancel_reason)
          from term
         where j.job_id = term.job_id returning j.job_id, j.lease_epoch, j.result)
    select coalesce(jsonb_agg(jsonb_build_object('name', 'control-plane', 'type', 'remote_job.lease_fenced',
               'fields', jsonb_build_object('job_id', t.job_id, 'lease_epoch', t.lease_epoch, 'next', 'cancelled',
                                            'reason', t.result ->> 'cancelled_reason', 'kind', 'agent'),
               'key', 'remote_job:' || t.job_id || ':' || t.lease_epoch || ':fenced') order by t.job_id), '[]'::jsonb)
      into v_term_facts from terminal t;
    v_cancelled := v_cancelled + jsonb_array_length(v_term_facts);
    v_facts := v_facts || v_term_facts;
    with lost as (
        update spawn_node_state n set lost_recorded = true
         where n.node_id = any(v_action_nodes) and n.status = 'active' and not n.lost_recorded
           and n.last_beat_ms < v_now - v_lost_ms
        returning n.name, n.node_id, n.last_beat_ms)
    select coalesce(jsonb_agg(jsonb_build_object('name', l.name, 'type', 'node.lost',
               'fields', jsonb_build_object('node_id', l.node_id, 'last_seen_ms', l.last_beat_ms,
                                            'silent_ms', v_now - l.last_beat_ms)) order by l.name), '[]'::jsonb)
      into v_lost from lost l;
    -- R2 P1#1/P1#2: a node recorded lost (or already revoked) can no longer hold the atomic offer slot.
    update spawn_node_release r set offer_node_id = null, offer_seq = null, offer_at_ms = null
     where r.id = 1 and r.offer_node_id is not null and exists (select 1 from spawn_node_state n
                     where n.node_id = r.offer_node_id and (n.status = 'revoked' or n.lost_recorded));
    perform spawn_node_events(v_facts || v_lost || v_cohort_event);
    return jsonb_build_object('waiting', v_waiting, 'fenced', v_fenced, 'cancelled', v_cancelled,
                              'lost', jsonb_array_length(v_lost), 'restart_grace', v_restart_grace);
end $$;

-- Stream A4 Scenario 6: the exact admission blocker for a Queued AGENT job with `attempts = 0` that has sat past its.
create or replace function spawn_queue_blocker_eligible(n spawn_node_state, j spawn_remote_jobs
) returns boolean language sql immutable as $$
    select n.node_id is not null and n.status = 'active' and coalesce(n.cell_id, 'c0') = coalesce(j.cell_id, 'c0')
       and not n.drained and not n.degraded and not n.lost_recorded and not (n.node_id = any(j.excluded_nodes))
       and (j.spec ->> 'target_node_id' is null or n.node_id = j.spec ->> 'target_node_id')
$$;

create or replace function spawn_remote_queue_blockers() returns jsonb language plpgsql stable security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_out jsonb := '[]'::jsonb;
    v_job spawn_remote_jobs;
    v_cell text;
    v_active integer;
    v_runnable integer;
    v_eligible integer;
    v_engine text;
    v_model text;
    v_has boolean;
    v_blocker jsonb;
    v_detail text;
    v_key text;
    v_want text;
    v_label text;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads queue admission blockers; % may not', session_user using errcode = '42501';
    end if;
    for v_job in
        select * from spawn_remote_jobs j
         where j.state = 'queued' and j.kind = 'agent' and j.attempts = 0 and j.queue_deadline_ms is not null
           and j.queue_deadline_ms <= v_now and exists (select 1 from spawn_remote_queue q
                        where q.job_id = j.job_id and q.cancelled_reason is null) order by j.enqueued_at_ms, j.job_id
    loop
        v_cell := coalesce(v_job.cell_id, 'c0');
        v_engine := coalesce(v_job.spec #>> '{inputs,engine}', 'claude');
        v_model := coalesce(v_job.spec #>> '{inputs,model}', '');
        v_blocker := null;
        v_detail := null;
        select count(*) into v_active
          from spawn_node_state n
         where n.node_id is not null and n.status = 'active' and coalesce(n.cell_id, 'c0') = v_cell;
        select count(*) into v_runnable
          from spawn_node_state n
         where n.node_id is not null and n.status = 'active' and coalesce(n.cell_id, 'c0') = v_cell
           and not n.drained and not n.degraded and not n.lost_recorded;
        -- Nodes the grant path could actually pick for THIS job: runnable, not fault/grant-lost-excluded, and honouring the recovery pin.
        select count(*) into v_eligible
          from spawn_node_state n
         where spawn_queue_blocker_eligible(n, v_job);
        if v_active = 0 then
            v_blocker := jsonb_build_object('kind', 'no_active_nodes');
            v_detail := format('no active node in cell %s can take the job', v_cell);
        elsif v_runnable = 0 then
            v_blocker := jsonb_build_object('kind', 'host_fault_or_drained');
            v_detail := format('all %s active node(s) in cell %s are drained, degraded or recorded lost', v_active, v_cell);
        elsif v_job.attended_on is not null and not exists (select 1 from spawn_node_state n
                               where n.name = v_job.attended_on and n.status = 'active' and coalesce(n.cell_id, 'c0') = v_cell
                                 and not n.drained and not n.degraded and not n.lost_recorded) then
            -- Owner decision 5A: an attended job runs on its operator's named node alone.
            v_blocker := jsonb_build_object('kind', 'host_fault_or_drained');
            v_detail := format('attended job is pinned to node %s, which is absent or not runnable in cell %s',
                v_job.attended_on, v_cell);
        end if;
        -- Every runnable node is barred for this job: fault/grant_lost exclusion or a recovery target pin that names no runnable node.
        if v_blocker is null and v_eligible = 0 then
            v_blocker := jsonb_build_object('kind', 'host_fault_or_drained');
            v_detail := format('all %s runnable node(s) in cell %s are excluded for this job (fault, grant_lost or target pin)',
                v_runnable, v_cell);
        end if;
        -- Version capabilities, in the same precedence order as `spawn_node_admits`.
        if v_blocker is null then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job)
                              and coalesce(n.spec #>> '{versions,spawn-hc}', '') <> '') into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'missing_version_capability',
                                               'capability', 'spawn-hc', 'required', 'present');
                v_detail := 'no runnable node advertises versions["spawn-hc"] (the agent probe); upgrade the nodes to a spawn-node that runs agents';
            end if;
        end if;
        if v_blocker is null then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job) and n.spec #>> '{versions,agent-runtime}' = '2')
              into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'missing_version_capability',
                                               'capability', 'agent-runtime', 'required', '2');
                v_detail := 'no runnable node advertises versions["agent-runtime"]="2"; older nodes read no inputs.workspace and return no agent bundle';
            end if;
        end if;
        if v_blocker is null and v_job.spec #>> '{inputs,context_digest}' is not null then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job) and n.spec #>> '{versions,context-pack}' = '1')
              into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'missing_version_capability',
                                               'capability', 'context-pack', 'required', '1');
                v_detail := 'job carries inputs.context_digest (a task context pack) but no runnable node advertises versions["context-pack"]="1"; upgrade the active nodes to a Phase 2A spawn-node that unpacks context packs, or deliver the task without one';
            end if;
        end if;
        if v_blocker is null and v_job.attended_on is null then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job)
                              and coalesce(n.spec #>> '{versions,agent-jail}', '') <> ''
                              and coalesce(n.spec -> 'labels', '[]'::jsonb) ? 'sandbox:namespace') into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'missing_version_capability', 'capability', 'agent-jail',
                                               'required', 'namespace-sandbox');
                v_detail := 'unattended agent job needs a namespace-jailed node (versions["agent-jail"] and the sandbox:namespace label); the current nodes run attended-only or lack the jail probe';
            end if;
        end if;
        if v_blocker is null then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job) and coalesce((n.spec -> 'capacities_total'
                                            ->> ('agent_' || v_engine))::bigint, 0) > 0) into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'insufficient_capacity', 'resource', 'agent_' || v_engine);
                v_detail := format('no runnable node advertises a positive agent_%s capacity pool', v_engine);
            end if;
        end if;
        -- Engine-model admission, exactly the predicate `spawn_node_admits` applies.
        if v_blocker is null and v_model <> '' then
            select exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job) and case
                                      when jsonb_typeof(n.spec -> 'engine_models' -> v_engine)
                                           is distinct from 'array' then true
                                      else jsonb_array_length(n.spec -> 'engine_models' -> v_engine) = 0
                                           or (n.spec -> 'engine_models' -> v_engine) ? v_model
                                  end) into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'missing_hold', 'key', 'engine_model',
                                               'required', v_engine || '/' || v_model);
                v_detail := format('no eligible runnable node serves %s model %s (engine_models admission)', v_engine, v_model);
            end if;
        end if;
        -- Explicit requires (os/arch and any custom holds) through the same effective-holds derivation `spawn_node_admits` uses.
        if v_blocker is null then
            for v_key, v_want in
                select key, value from jsonb_each_text(coalesce(v_job.requires, '{}'::jsonb))
            loop
                select exists (select 1 from spawn_node_state n
                                where spawn_queue_blocker_eligible(n, v_job) and spawn_node_effective_holds(n.spec) ->> v_key
                                      is not distinct from v_want) into v_has;
                if not v_has then
                    v_blocker := jsonb_build_object('kind', 'missing_hold', 'key', v_key, 'required', v_want);
                    v_detail := format('no runnable node holds %s=%s (explicit holds or derived labels)', v_key, v_want);
                    exit;
                end if;
            end loop;
        end if;
        -- The job's required labels (its mission's `node_labels`).
        if v_blocker is null and cardinality(v_job.required_labels) > 0 and not exists (select 1 from spawn_node_state n
                            where spawn_queue_blocker_eligible(n, v_job) and jsonb_typeof(n.spec -> 'labels') = 'array'
                              and (n.spec -> 'labels') ?& v_job.required_labels) then
            select l into v_label
              from unnest(v_job.required_labels) with ordinality as r(l, i)
             where not exists (select 1 from spawn_node_state n
                                where spawn_queue_blocker_eligible(n, v_job) and jsonb_typeof(n.spec -> 'labels') = 'array'
                                  and (n.spec -> 'labels') ? r.l) order by i limit 1;
            if v_label is not null then
                v_blocker := jsonb_build_object('kind', 'missing_label', 'label', v_label);
                v_detail := format('no runnable node advertises required label %s', v_label);
            else
                v_blocker := jsonb_build_object('kind', 'missing_label', 'label', array_to_string(v_job.required_labels, ','));
                v_detail := format('no runnable node advertises every required label %s',
                                   array_to_string(v_job.required_labels, ', '));
            end if;
        end if;
        -- Every static gate passes but no node can place the job from its latest beat's FREE capacity.
        if v_blocker is null then
            -- `spawn_node_place` returns the `(o_cost, o_rank)` composite.
            select exists (select 1
                             from spawn_node_state n
                             cross join lateral spawn_node_place(n.name, n.spec, spawn_node_avail(n.beat), n.warm_bases,
                                 coalesce((n.beat ->> 'load1_milli')::bigint, 0), v_job) p
                            where spawn_queue_blocker_eligible(n, v_job) and p.o_cost is not null) into v_has;
            if not v_has then
                v_blocker := jsonb_build_object('kind', 'insufficient_capacity', 'resource', 'live-free-capacity');
                v_detail := 'every eligible node reports its agent slots or tmpfs/scratch budget full on its latest beat; wait for a slot or add capacity';
            end if;
        end if;
        v_out := v_out || jsonb_build_array(jsonb_build_object('job_id', v_job.job_id, 'task_id', v_job.task_id,
            'mission_id', v_job.mission_id, 'cell_id', v_cell, 'kind', v_job.kind, 'attempts', v_job.attempts,
            'enqueued_at_ms', v_job.enqueued_at_ms, 'queue_deadline_ms', v_job.queue_deadline_ms, 'now_ms', v_now,
            'active_nodes', v_active, 'runnable_nodes', v_runnable,
            'blocker', coalesce(v_blocker, jsonb_build_object('kind', 'ready')), 'detail', v_detail));
    end loop;
    return v_out;
end $$;

-- `spawn node enroll-token <name>`: a one-time token's digest, good at most 10 minutes. Returns when it expires.
create or replace function spawn_node_enroll_token(p_name text, p_cell text, p_token_sha256 bytea, p_ttl_ms bigint
) returns bigint language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner enrolls a node; % may not', session_user using errcode = '42501';
    end if;
    if octet_length(p_token_sha256) is distinct from 32 or p_ttl_ms is null or p_ttl_ms not between 1000 and 600000 then
        raise exception 'an enrollment token is 32 bytes of SHA-256, good for at most 10 minutes' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- The name, held (as spawn_node_admin and spawn_remote_job_enqueue hold it).
    perform pg_advisory_xact_lock(1399957403, hashtext(current_schema() || '/' || p_name));
    -- A name the P1 records hold joined is another node's (spawn_node_record).
    if exists (select 1 from spawn_node_latest('node.joined', p_name, 0) j
                where not exists (select 1 from spawn_node_latest('node.removed', p_name, j.seq))) then
        raise exception 'node % is joined by `spawn node add` (spawn node remove first)', p_name using errcode = '23505';
    end if;
    insert into spawn_node_state (name, cell_id, enroll_token_sha256, enroll_expires_ms)
    values (p_name, coalesce(p_cell, 'c0'), p_token_sha256, v_now + p_ttl_ms)
    on conflict (name) do update set enroll_token_sha256 = excluded.enroll_token_sha256,
           enroll_expires_ms = excluded.enroll_expires_ms, cell_id = excluded.cell_id
     where spawn_node_state.status <> 'revoked';
    if not found then
        raise exception 'node % is revoked: enroll it under another name', p_name using errcode = '55000';
    end if;
    return v_now + p_ttl_ms;
end $$;

-- `spawn node drain|undrain|revoke <name>` of a v1 node.
create or replace function spawn_node_strand_attended(p_name text) returns jsonb language plpgsql security definer as $$
declare
    v_facts jsonb;
begin
    perform spawn_lock_migrate_shared();
    with dead as (
        update spawn_remote_jobs j set lease_epoch = j.lease_epoch + 1, state = 'dead_letter',
               node_id = null, boot_id = null, lease_expires_ms = null,
               grace_until_ms = null, grant_seq = null, finished_at_ms = spawn_now_ms(),
               runtime_phase = case when j.runtime_phase is not null then 'done' else null end
         where j.kind = 'agent' and j.attended_on = p_name and j.state in ('queued', 'leased', 'result_pending')
        returning j.job_id, j.lease_epoch, j.state, j.kind)
    select coalesce(jsonb_agg(jsonb_build_object('name', p_name, 'type', 'remote_job.lease_fenced',
               'fields', jsonb_build_object('job_id', d.job_id, 'lease_epoch', d.lease_epoch, 'reason', 'attended_node_revoked',
                                            'next', d.state, 'kind', d.kind),
               'key', 'remote_job:' || d.job_id || ':' || d.lease_epoch || ':fenced') order by d.job_id), '[]'::jsonb)
      into v_facts from dead d;
    return v_facts;
end $$;

create or replace function spawn_node_admin(p_name text, p_action text) returns boolean language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_facts jsonb := '[]'::jsonb;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner changes a node; % may not', session_user using errcode = '42501';
    end if;
    if p_action is null or p_action not in ('drain', 'undrain', 'revoke') then
        raise exception 'a node is drained, undrained or revoked, not %', p_action using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- The name, held: an attended job queued for it (spawn_remote_job_enqueue) commits wholly before or after this.
    perform pg_advisory_xact_lock(1399957403, hashtext(current_schema() || '/' || p_name));
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    select * into v_n from spawn_node_state where name = p_name for update;
    if not found then
        raise exception 'no node is named %', p_name using errcode = 'P0002';
    end if;
    if p_action = 'drain' then
        if v_n.drained then return false; end if;
        update spawn_node_state set drained = true where name = p_name;
    elsif p_action = 'undrain' then
        if not v_n.drained and not v_n.degraded then return false; end if;
        update spawn_node_state set drained = false, degraded = false,
                                    host_fault_strikes = 0, host_fault_strike_at_ms = null,
                                    gate_fault_strikes = 0, gate_fault_strike_at_ms = null,
                                    degraded_at_ms = null, degraded_build_sha = null, degraded_spec_sha256 = null
         where name = p_name;
    else
        if v_n.status = 'revoked' then return false; end if;
        update spawn_node_state set status = 'revoked', revoked_at_ms = v_now, enroll_token_sha256 = null,
               enroll_expires_ms = null
         where name = p_name;
        -- R2 P1#2: the revoked node's atomic offer slot is released at once; a revoked node also returns `revoked` from every later beat.
        update spawn_node_release r set offer_node_id = null, offer_seq = null, offer_at_ms = null
         where r.id = 1 and r.offer_node_id = v_n.node_id;
        -- An attended agent job runs on this node alone (spawn_node_admits), and a revoked name never comes back.
        v_facts := spawn_node_strand_attended(p_name);
        if v_n.node_id is not null then
            v_facts := v_facts || spawn_node_fence(v_n.node_id, p_name, array['leased', 'result_pending'],
                                                   null, null, 'revoked', false);
        end if;
    end if;
    perform spawn_node_events(v_facts || jsonb_build_array(jsonb_build_object('name', p_name,
        'type', case p_action when 'drain' then 'node.drained' when 'undrain' then 'node.undrained'
                              else 'node.revoked' end, 'fields', jsonb_build_object('node_id', v_n.node_id))));
    return true;
end $$;

-- Controlled, auditable self-recovery of degraded nodes (PR self-heal 2026-12-05, production n252).
create or replace function spawn_node_auto_undegrade(p_cooldown_ms bigint default 900000)
returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_rec spawn_node_state;
    v_recovered jsonb := '[]'::jsonb;
    v_facts jsonb := '[]'::jsonb;
    v_reason text;
    v_build text;
    v_spec text;
    v_lost_after boolean;
    c_fresh_ms bigint := 90000;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner auto-recovers degraded nodes; % may not', session_user using errcode = '42501';
    end if;
    if p_cooldown_ms is null or p_cooldown_ms < 0 then
        raise exception 'the degraded-node cooldown is a non-negative number of milliseconds' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    for v_rec in select * from spawn_node_state where degraded = true order by name for update loop
        v_reason := null;
        -- Only an enrolled, not admin-drained node with a fresh ready beat is a candidate.
        continue when v_rec.status <> 'active' or v_rec.drained;
        continue when v_rec.last_beat_ms is null or v_now - v_rec.last_beat_ms > c_fresh_ms;
        continue when not spawn_node_ready(v_rec.beat);
        v_build := v_rec.beat ->> 'build_sha';
        v_spec := v_rec.beat ->> 'spec_sha256';
        if v_rec.degraded_build_sha is not null and v_build is not null
           and not spawn_build_sha_same(v_build, v_rec.degraded_build_sha) then
            v_reason := 'build_changed';
        elsif v_rec.degraded_spec_sha256 is not null and v_spec is not null
              and v_spec is distinct from v_rec.degraded_spec_sha256 then
            v_reason := 'spec_changed';
        elsif v_rec.degraded_at_ms is not null and v_now - v_rec.degraded_at_ms >= p_cooldown_ms then
            -- Continuous online across the cooldown: a recorded loss after the degradation (a lost+back episode) breaks the healthy run.
            select exists (
                select 1 from spawn_events e
                 where e.session_id = 'session_control' and e.event_name = 'node.recorded'
                   and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.lost'
                   and e.kind -> 'detail' -> 'record' ->> 'name' = v_rec.name and e.recorded_at_ms > v_rec.degraded_at_ms
            ) into v_lost_after;
            if not coalesce(v_lost_after, false) then
                v_reason := 'cooldown';
            end if;
        end if;
        continue when v_reason is null;
        update spawn_node_state set degraded = false,
               host_fault_strikes = 0, host_fault_strike_at_ms = null,
               gate_fault_strikes = 0, gate_fault_strike_at_ms = null,
               degraded_at_ms = null, degraded_build_sha = null,
               degraded_spec_sha256 = null, auto_undegrade_count = auto_undegrade_count + 1, last_auto_undegrade_ms = v_now
         where name = v_rec.name;
        v_facts := v_facts || jsonb_build_object('name', v_rec.name, 'type', 'node.auto_undegraded',
            'fields', jsonb_build_object('node_id', v_rec.node_id, 'reason', v_reason, 'build_sha', v_build,
                'spec_sha256', v_spec, 'degraded_at_ms', v_rec.degraded_at_ms, 'cooldown_ms', p_cooldown_ms,
                'auto_undegrade_count', v_rec.auto_undegrade_count + 1), 'key', 'node:' || coalesce(v_rec.node_id, v_rec.name)
                   || ':auto_undegraded:' || v_now);
        v_recovered := v_recovered || jsonb_build_object('name', v_rec.name, 'node_id', v_rec.node_id, 'reason', v_reason);
    end loop;
    perform spawn_node_events(v_facts);
    return jsonb_build_object('ok', true, 'recovered', v_recovered, 'count', jsonb_array_length(v_recovered));
end $$;

-- Whether `p_target` is a gateway path as `spawn_core::node_proto:.
create or replace function spawn_node_target_ok(p_target text) returns boolean language sql immutable as $$
    select coalesce(p_target ~ '^/node/v1/[A-Za-z0-9._:/-]{1,220}(\?[A-Za-z0-9._=&-]{1,200})?$'
                    and split_part(substr(p_target, 10), '?', 1) !~ '^/|//|(^|/)\.\.?(/|$)', false) $$;

-- The integrator's enqueue.
create or replace function spawn_remote_agent_job_problem(p_job jsonb) returns text language plpgsql immutable as $$
declare
    v_inputs jsonb := p_job #> '{spec,inputs}';
    v_engine text := p_job #>> '{spec,inputs,engine}';
    v_repo text := p_job #>> '{spec,inputs,workspace,repo}';
    v_cost jsonb := coalesce(p_job -> 'cost', '{}'::jsonb);
    v_l0 boolean := coalesce(case when jsonb_typeof(v_cost -> 'tmpfs_mb') = 'number'
                                  then (v_cost ->> 'tmpfs_mb')::numeric > 0 end, false);
    v_l1 boolean := coalesce(case when jsonb_typeof(v_cost -> 'scratch_mb') = 'number'
                                  then (v_cost ->> 'scratch_mb')::numeric > 0 end, false);
    v_unattended boolean := p_job ->> 'attended_on' is null;
    v_mode text := p_job #>> '{spec,inputs,prompt_mode}';
    v_env jsonb := coalesce(nullif(p_job #> '{spec,env}', 'null'::jsonb), '{}'::jsonb);
    v_requires jsonb := coalesce(nullif(p_job #> '{spec,requires}', 'null'::jsonb), '{}'::jsonb);
    v_artifacts jsonb := coalesce(nullif(p_job #> '{spec,artifact_urls}', 'null'::jsonb), '[]'::jsonb);
    c_env constant text[] := array['LANG', 'TERM', 'NO_COLOR', 'SPAWN_AGENT_MODEL',
                                   'SPAWN_EXECUTION_ID', 'SPAWN_SESSION_ID', 'SPAWN_TASK_ID',
                                   'SPAWN_MISSION_ID', 'CLAUDE_MODEL', 'ANTHROPIC_MODEL', 'OPENAI_MODEL'];
begin
    if coalesce(p_job ->> 'job_id', '') !~ '^[a-z0-9][a-z0-9_-]{7,63}$' then
        return 'job_id';
    end if;
    if jsonb_typeof(v_inputs) is distinct from 'object' or jsonb_typeof(v_inputs -> 'engine') is distinct from 'string'
       or coalesce(v_engine, '') !~ '^[a-z0-9][a-z0-9_-]{0,31}$' then
        return 'engine';
    end if;
    if jsonb_typeof(v_inputs -> 'terminal') is distinct from 'string'
       or (v_inputs ->> 'terminal') is distinct from (p_job ->> 'job_id') then
        return 'terminal';
    end if;
    if jsonb_typeof(v_inputs -> 'workspace') is distinct from 'object'
       or jsonb_typeof(v_inputs #> '{workspace,repo}') is distinct from 'string'
       or jsonb_typeof(v_inputs #> '{workspace,base}') is distinct from 'string'
       or coalesce(v_repo, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$' or strpos(v_repo, '..') > 0
       or coalesce(v_inputs #>> '{workspace,base}', '') !~ '^[0-9a-f]{40}$' then
        return 'workspace';
    end if;
    if coalesce(v_inputs ->> 'working_dir', '') <> '' then
        return 'working_dir';
    end if;
    if coalesce(jsonb_typeof(v_inputs -> 'prompt_mode'), 'null') <> 'null'
       and (jsonb_typeof(v_inputs -> 'prompt_mode') <> 'string' or v_mode not in ('interactive', 'oneshot', 'resume')) then
        return 'prompt_mode';
    end if;
    if (case when v_mode = 'resume' then jsonb_typeof(v_inputs -> 'resume_native_session_id') is distinct from 'string'
                  or v_inputs ->> 'resume_native_session_id' = ''
             else coalesce(jsonb_typeof(v_inputs -> 'resume_native_session_id'), 'null') <> 'null' end) then
        return 'resume_native_session_id';
    end if;
    -- An unattended session's native-session capture/restore (`native_resume`, spawn-node `NativeResumeSpec`).
    if coalesce(jsonb_typeof(v_inputs -> 'native_resume'), 'null') <> 'null' then
        if jsonb_typeof(v_inputs -> 'native_resume') <> 'object'
           or coalesce(v_inputs #>> '{native_resume,scope}', '') !~ '^[A-Za-z0-9._:/-]{1,128}$' or v_mode <> 'oneshot'
           or coalesce(jsonb_typeof(v_inputs -> 'resume_native_session_id'), 'null') <> 'null'
           or (case when coalesce(jsonb_typeof(v_inputs #> '{native_resume,session_id}'), 'null') = 'null'
                    then coalesce(jsonb_typeof(v_inputs #> '{native_resume,content_sha256}'), 'null') <> 'null'
                         or coalesce(jsonb_typeof(v_inputs #> '{native_resume,source_job_id}'), 'null') <> 'null'
                         or coalesce(jsonb_typeof(v_inputs #> '{native_resume,source_lease_epoch}'), 'null') <> 'null'
                    else jsonb_typeof(v_inputs #> '{native_resume,session_id}') <> 'string'
                         or v_inputs #>> '{native_resume,session_id}' !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$'
                         or strpos(v_inputs #>> '{native_resume,session_id}', '..') > 0
                         or coalesce(v_inputs #>> '{native_resume,content_sha256}', '') !~ '^sha256:[0-9a-f]{64}$'
                         or (coalesce(jsonb_typeof(v_inputs #> '{native_resume,source_job_id}'), 'null') <> 'null'
                             and (jsonb_typeof(v_inputs #> '{native_resume,source_job_id}') <> 'string'
                                  or v_inputs #>> '{native_resume,source_job_id}' !~ '^[A-Za-z0-9._-]{1,128}$'))
                         or (coalesce(jsonb_typeof(v_inputs #> '{native_resume,source_lease_epoch}'), 'null') <> 'null'
                             and (jsonb_typeof(v_inputs #> '{native_resume,source_lease_epoch}') <> 'number'
                                  or v_inputs #>> '{native_resume,source_lease_epoch}' !~ '^[0-9]{1,19}$'))
                end) or exists (select 1 from jsonb_object_keys(v_inputs -> 'native_resume') as k
                       where k not in ('scope', 'session_id', 'content_sha256', 'source_job_id', 'source_lease_epoch')) then
            return 'native_resume';
        end if;
    end if;
    -- Only an agent's members (Go `AgentGrantInputs`): a gate's (`repo`, `candidate`, ...) or any other is no agent's input.
    if exists (select 1 from jsonb_object_keys(v_inputs) as k
                where k not in ('engine', 'terminal', 'workspace', 'working_dir',
                                'prompt_mode', 'resume_native_session_id', 'initial_prompt',
                                'model', 'execution_profile', 'session_id', 'herdr_session',
                                'turn_timeout_s', 'context_digest', 'native_resume',
                                'structured_driver', 'driver_kind'))
       or exists (select 1 from unnest(array['initial_prompt', 'model', 'execution_profile', 'session_id', 'herdr_session', 'working_dir']) as f
                where coalesce(jsonb_typeof(v_inputs -> f), 'null') not in ('null', 'string'))
       or (coalesce(jsonb_typeof(v_inputs -> 'execution_profile'), 'null') = 'string'
           and (v_inputs ->> 'execution_profile') !~ '^[a-z0-9][a-z0-9_-]{0,63}$')
       or exists (select 1 from (values (v_inputs -> 'turn_timeout_s'), (p_job #> '{spec,timeout_s}')) t(v)
                   where case when coalesce(jsonb_typeof(t.v), 'null') = 'null' then false
                              when jsonb_typeof(t.v) <> 'number' or t.v::text !~ '^[0-9]{1,16}$' then true
                              else t.v::text::numeric >= 9007199254740992 end) then
        return 'inputs';
    end if;
    if (case when jsonb_typeof(v_env) <> 'object' then true
             else exists (select 1 from jsonb_each(v_env) e
                           where not (e.key = any(c_env)) or jsonb_typeof(e.value) <> 'string')
             end) then
        return 'env';
    end if;
    if (case when jsonb_typeof(v_requires) <> 'object' then true
             else exists (select 1 from jsonb_each(v_requires) h
                           where h.key in ('registry', 'web_lock', 'toolchain', 'pg')
                             and jsonb_typeof(h.value) not in ('null', 'string'))
             end) then
        return 'requires';
    end if;
    if (case when jsonb_typeof(v_artifacts) <> 'array' then true
             else exists (select 1 from jsonb_array_elements(v_artifacts) a
                           where case when jsonb_typeof(a) <> 'object' then true
                                      else coalesce(a ->> 'role', '') not in
                                               ('delta_bundle', 'baseline_bundle', 'controller_pack', 'context_pack')
                                           or jsonb_typeof(a -> 'role') is distinct from 'string'
                                           or jsonb_typeof(a -> 'digest') is distinct from 'string'
                                           or (a ->> 'digest') !~ '^sha256:[0-9a-f]{64}$'
                                           or (case when jsonb_typeof(a -> 'size') = 'number'
                                                         and (a -> 'size')::text ~ '^[0-9]{1,16}$'
                                                    then (a -> 'size')::text::numeric >= 9007199254740992
                                                    else true end) or jsonb_typeof(a -> 'url') is distinct from 'string'
                                           or not (case when left(a ->> 'url', 1) = '/' then spawn_node_target_ok(a ->> 'url')
                                                        else left(a ->> 'url', 8) = 'https://' end)
                                      end)
             end) then
        return 'artifact_urls';
    end if;
    -- A context pack and the digest the inputs name come together, once.
    if coalesce(jsonb_typeof(v_inputs -> 'context_digest'), 'null') <> 'null'
       and (jsonb_typeof(v_inputs -> 'context_digest') <> 'string'
            or (v_inputs ->> 'context_digest') !~ '^sha256:[0-9a-f]{64}$') then
        return 'context_digest';
    end if;
    if (select count(*) from jsonb_array_elements(v_artifacts) a
         where a ->> 'role' = 'context_pack') <> (case when v_inputs ->> 'context_digest' is null then 0 else 1 end)
       or exists (select 1 from jsonb_array_elements(v_artifacts) a
                   where a ->> 'role' = 'context_pack' and ((a ->> 'digest') is distinct from (v_inputs ->> 'context_digest')
                          or (a ->> 'size')::numeric not between 1 and 67108864)) then
        return 'context_pack';
    end if;
    if octet_length(v_inputs::text) + octet_length(v_env::text) + octet_length(v_cost::text)
       + octet_length(v_requires::text) + octet_length(v_artifacts::text) + 512 > 32768 then
        return 'size';
    end if;
    if (v_cost -> ('agent_' || v_engine)) is distinct from '1'::jsonb then
        return 'engine slot';
    end if;
    if v_l0 and v_l1 or exists (select 1 from unnest(array['tmpfs_mb', 'scratch_mb']) as k
                   where v_cost ? k and case when jsonb_typeof(v_cost -> k) = 'number'
                                   and (v_cost -> k)::text ~ '^[1-9][0-9]{0,15}$'
                              then (v_cost -> k)::text::numeric >= 9007199254740992
                              else true end) then
        return 'tier';
    end if;
    -- Every pool's charge as the grant's `cost` (u64) reads it, and one a placement casts to bigint: a positive integer below 2^53.
    if (case when jsonb_typeof(v_cost) <> 'object' then true
             else exists (select 1 from jsonb_each(v_cost) e
                           where case when jsonb_typeof(e.value) = 'number' and e.value::text ~ '^[1-9][0-9]{0,15}$'
                                      then e.value::text::numeric >= 9007199254740992
                                      else true end)
             end) then
        return 'cost';
    end if;
    if v_unattended <> (coalesce(v_mode, '') = 'oneshot') then
        return 'prompt_mode';
    end if;
    if v_unattended and (v_engine not in ('claude', 'codex', 'agy') or not (v_l0 or v_l1)) then
        return 'unattended';
    end if;
    if not v_unattended and v_l0 then
        return 'attended tier';
    end if;
    return null;
end $$;

create or replace function spawn_remote_job_enqueue(p_job jsonb) returns text language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_problem text;
    v_required_labels text[] := '{}';
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner queues a remote job; % may not', session_user using errcode = '42501';
    end if;
    if p_job ->> 'kind' = 'agent' then
        v_problem := spawn_remote_agent_job_problem(p_job);
        if v_problem is not null then
            raise exception 'agent job %: its % is not runtime 2''s', p_job ->> 'job_id', v_problem using errcode = '22023';
        end if;
    end if;
    if p_job ? 'required_labels' and jsonb_typeof(p_job -> 'required_labels') <> 'null' then
        if jsonb_typeof(p_job -> 'required_labels') <> 'array'
           or exists (select 1 from jsonb_array_elements(p_job -> 'required_labels') e
                       where jsonb_typeof(e) <> 'string') then
            raise exception 'remote job %: required_labels is a JSON array of strings, not %',
                p_job ->> 'job_id', p_job -> 'required_labels' using errcode = '22023';
        end if;
        v_required_labels := spawn_valid_node_labels(array(select jsonb_array_elements_text(p_job -> 'required_labels')));
    end if;
    perform spawn_lock_migrate_shared();
    -- An attended job for a revoked node would never run: refused.
    if p_job ->> 'attended_on' is not null then
        perform pg_advisory_xact_lock(1399957403, hashtext(current_schema() || '/' || (p_job ->> 'attended_on')));
        if exists (select 1 from spawn_node_state n
                    where n.name = p_job ->> 'attended_on' and n.status = 'revoked') then
            raise exception 'agent job %: node % is revoked; an attended job runs on it alone',
                p_job ->> 'job_id', p_job ->> 'attended_on' using errcode = '22023';
        end if;
    end if;
    insert into spawn_remote_jobs (job_id, kind, cell_id, priority, judging_id, mission_id, task_id,
                                   spec, requires, cost, base_commit, max_attempts,
                                   enqueued_at_ms, queue_deadline_ms, attended_on, required_labels)
    values (p_job ->> 'job_id', p_job ->> 'kind', coalesce(p_job ->> 'cell_id', 'c0'),
            coalesce((p_job ->> 'priority')::integer, 0), p_job ->> 'judging_id',
            (p_job ->> 'mission_id')::bigint, (p_job ->> 'task_id')::bigint,
            p_job -> 'spec', coalesce(p_job -> 'requires', '{}'::jsonb),
            coalesce(p_job -> 'cost', '{}'::jsonb), p_job ->> 'base_commit',
            coalesce((p_job ->> 'max_attempts')::integer, 2), v_now,
            v_now + coalesce((p_job ->> 'queue_wait_ms')::bigint, 30000), p_job ->> 'attended_on', v_required_labels);
    return p_job ->> 'job_id';
end $$;

-- FALLBACK_LOCAL: the integrator takes back a job no node holds, at the epoch it read.
create or replace function spawn_remote_job_take_local(p_job_id text, p_lease_epoch bigint)
returns boolean language plpgsql security definer as $$
declare
    v_done boolean;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner takes a remote job back; % may not', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    update spawn_remote_jobs set state = 'fallback_local', lease_epoch = lease_epoch + 1, finished_at_ms = spawn_now_ms(),
           runtime_phase = case when runtime_phase is not null then 'done' else null end
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'queued'
    returning true into v_done;
    return coalesce(v_done, false);
end $$;

-- Parse a verdict text the node uploaded as a JSON string (`result->>'verdict_raw'`);
-- malformed or absent text reads as NULL so one bad row cannot fail a node-health reading.
create or replace function spawn_jsonb_or_null(p_text text) returns jsonb
language plpgsql immutable as $$
begin
    if p_text is null or btrim(p_text) = '' then
        return null;
    end if;
    return p_text::jsonb;
exception
    when invalid_text_representation then
        return null;
end $$;

-- The integrator's reading of a completed job (spawn-cli gate/decision.rs `decide`) when it is the node's fault.
create or replace function spawn_remote_job_fault(
    p_job_id text, p_lease_epoch bigint, p_evidence text, p_strike boolean, p_next text
) returns jsonb language plpgsql security definer as $$
declare
    v_j spawn_remote_jobs;
    v_n spawn_node_state;
    v_poison boolean;
    v_strikes integer;
    v_next text := p_next;
    v_spill boolean;
    v_max_attempts integer;
    v_lock_mission bigint;
    v_now bigint := spawn_now_ms();
    c_drain_refund_cap constant integer := 6;
    v_drain boolean := false;
    v_refund boolean := false;
    v_eff_attempts integer;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner judges a remote job; % may not', session_user using errcode = '42501';
    end if;
    if p_next is null or p_next not in ('queued', 'fallback_local', 'dead_letter', 'keep') then
        raise exception 'a faulted job is queued, fallback_local, dead_letter or kept, not %', p_next using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    select j.* into v_j from spawn_remote_jobs j
     where j.job_id = p_job_id and j.lease_epoch = p_lease_epoch and j.state = 'completed';
    if not found then
        return jsonb_build_object('ok', false);
    end if;
    if v_j.kind = 'agent' and v_j.task_id is not null then
        select k.mission_id into v_lock_mission from mission_tasks k where k.id = v_j.task_id;
        perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    end if;
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    -- Every node the judging may change, first, in name order.
    perform 1 from spawn_node_state n
     where n.node_id = v_j.node_id or n.node_id = any(v_j.fault_nodes) order by n.name
       for update;
    select * into v_n from spawn_node_state where node_id = v_j.node_id;
    select * into v_j from spawn_remote_jobs
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'completed' for update;
    if not found or v_j.node_id = any(v_j.excluded_nodes) then
        return jsonb_build_object('ok', false);
    end if;
    if exists (select 1 from spawn_remote_return_locks l
                where l.task_id = v_j.task_id and l.job_id = v_j.job_id and l.lease_epoch = v_j.lease_epoch) then
        return jsonb_build_object('ok', false, 'reserved', true);
    end if;
    v_spill := p_evidence = 'tmpfs_budget_exceeded' and p_next = 'queued'
               and coalesce(case when jsonb_typeof(v_j.cost -> 'tmpfs_mb') = 'number' and not (v_j.cost ? 'scratch_mb')
                                 then (v_j.cost ->> 'tmpfs_mb')::numeric > 0 end, false);
    v_max_attempts := v_j.max_attempts + case when v_spill then 1 else 0 end;
    -- Graceful cooperative drain (see the function header): refund the claim's attempt, bounded by c_drain_refund_cap refunds per job.
    v_drain := p_evidence = 'agent_drained' and p_next = 'queued' and not coalesce(p_strike, false);
    v_refund := v_drain and v_j.drain_refunds < c_drain_refund_cap;
    v_eff_attempts := v_j.attempts - case when v_refund then 1 else 0 end;
    v_poison := coalesce(p_strike, false) and cardinality(v_j.fault_nodes) >= 1 and not (v_j.node_id = any(v_j.fault_nodes));
    if v_poison then
        -- A prior fault on a gate job counted a gate strike; an agent/other job a host strike.
        update spawn_node_state n set
               gate_fault_strikes = case when v_j.kind in ('gate', 'gate_shadow')
                                         then greatest(n.gate_fault_strikes - 1, 0) else n.gate_fault_strikes end,
               gate_fault_strike_at_ms = case when v_j.kind in ('gate', 'gate_shadow') and n.gate_fault_strikes <= 1
                                              then null else n.gate_fault_strike_at_ms end,
               host_fault_strikes = case when v_j.kind not in ('gate', 'gate_shadow')
                                         then greatest(n.host_fault_strikes - 1, 0) else n.host_fault_strikes end,
               host_fault_strike_at_ms = case when v_j.kind not in ('gate', 'gate_shadow') and n.host_fault_strikes <= 1
                                              then null else n.host_fault_strike_at_ms end
         where n.node_id = any(v_j.fault_nodes) and n.node_id <> v_j.node_id;
        v_next := case when v_j.kind = 'gate' then 'fallback_local'
                       when v_j.kind = 'gate_shadow' then 'keep' else 'dead_letter' end;
    elsif coalesce(p_strike, false) and v_n.name is not null then
        -- Gate and agent strikes live in separate counters so a healthy unrelated job cannot erase a streak.
        v_strikes := case when v_j.kind in ('gate', 'gate_shadow')
                          then v_n.gate_fault_strikes + 1 else v_n.host_fault_strikes + 1 end;
        update spawn_node_state set
               gate_fault_strikes = case when v_j.kind in ('gate', 'gate_shadow') then v_strikes else gate_fault_strikes end,
               gate_fault_strike_at_ms = case when v_j.kind in ('gate', 'gate_shadow') then v_now else gate_fault_strike_at_ms end,
               host_fault_strikes = case when v_j.kind not in ('gate', 'gate_shadow') then v_strikes else host_fault_strikes end,
               host_fault_strike_at_ms = case when v_j.kind not in ('gate', 'gate_shadow') then v_now else host_fault_strike_at_ms end,
               degraded = degraded or v_strikes >= 3,
               -- Snapshot the degradation episode only on the false -> true flip, so auto-undegrade can tell a changed build/spec from a.
               degraded_at_ms = case when not degraded and v_strikes >= 3 then v_now else degraded_at_ms end,
               degraded_build_sha = case when not degraded and v_strikes >= 3
                                          then beat ->> 'build_sha' else degraded_build_sha end,
               degraded_spec_sha256 = case when not degraded and v_strikes >= 3
                                            then spec_sha256 else degraded_spec_sha256 end
         where name = v_n.name
        returning case when v_j.kind in ('gate', 'gate_shadow') then gate_fault_strikes
                       else host_fault_strikes end into v_strikes;
    end if;
    if v_next = 'queued' and v_eff_attempts >= v_max_attempts then
        v_next := case when v_j.kind = 'gate' then 'fallback_local'
                       when v_j.kind = 'gate_shadow' then 'keep' else 'dead_letter' end;
    end if;
    -- An attended job runs on its operator's node alone (spawn_node_admits).
    if v_next = 'queued' and not v_spill and not v_drain and (v_j.attended_on is not null
            or (v_j.spec ->> 'target_node_id') = v_j.node_id) then
        v_next := 'dead_letter';
    end if;
    -- A labelled job (its mission's `node_labels`.
    if v_next = 'queued' and not v_spill and not v_drain and cardinality(v_j.required_labels) > 0 and not exists (
           select 1 from spawn_node_state n
            where n.node_id is not null and n.status = 'active' and coalesce(n.cell_id, 'c0') = v_j.cell_id
              and not (n.node_id = any(array_append(v_j.excluded_nodes, v_j.node_id)))
              and jsonb_typeof(n.spec -> 'labels') = 'array' and (n.spec -> 'labels') ?& v_j.required_labels) then
        v_next := case when v_j.kind = 'gate' then 'fallback_local'
                       when v_j.kind = 'gate_shadow' then 'keep'
                       else 'dead_letter' end;
    end if;
    -- An agent job with no other node that admits it (engine capacity, models, labels, OS/arch,
    -- jail, native-resume) must not requeue onto a queue that can never drain: the sole
    -- agent_claude node's faults otherwise wait out queue_deadline and vanish as cancelled,
    -- bypassing dead_letter -> recovery.rs. Fail fast to dead_letter for immediate failover/alert.
    if v_next = 'queued' and not v_spill and not v_drain and v_j.kind = 'agent' and not exists (
           select 1 from spawn_node_state n
            where n.node_id is not null and n.status = 'active' and not n.drained and not n.degraded
              and coalesce(n.cell_id, 'c0') = v_j.cell_id
              and not (n.node_id = any(array_append(v_j.excluded_nodes, v_j.node_id)))
              and spawn_node_admits(n.name, n.spec, v_j)) then
        v_next := 'dead_letter';
    end if;
    -- A spill is a requeue on L1, the node not excluded.
    v_spill := v_spill and v_next = 'queued';
    update spawn_remote_jobs set queue_deadline_ms = case when v_next = 'queued' and queue_deadline_ms is not null
                                    then greatest(queue_deadline_ms, spawn_now_ms()) else queue_deadline_ms end,
           fault_nodes = case when coalesce(p_strike, false) then array_append(fault_nodes, v_j.node_id) else fault_nodes end,
           cost = case when v_spill then (cost - 'tmpfs_mb') || jsonb_build_object('scratch_mb', cost -> 'tmpfs_mb')
                       else cost end, max_attempts = case when v_spill then v_max_attempts else max_attempts end,
           excluded_nodes = case when v_spill then excluded_nodes
                                 -- A refunded graceful drain requeues with the node still eligible (it returns after its upgrade).
                                 when v_drain and v_next = 'queued' then excluded_nodes
                                 else array_append(excluded_nodes, v_j.node_id) end,
           -- A graceful drain refunds the attempt its claim consumed; the cap stops the refund after c_drain_refund_cap drains per job.
           attempts = case when v_refund then greatest(attempts - 1, 0) else attempts end,
           drain_refunds = case when v_refund then drain_refunds + 1 else drain_refunds end,
           -- A fresh requeue with the node still eligible (an L0 spill, or a refunded graceful drain that keeps the draining node).
           finished_at_ms = case when v_spill or (v_drain and v_next = 'queued') then null else finished_at_ms end,
           exit_code = case when v_spill or (v_drain and v_next = 'queued') then null else exit_code end,
           result = case when v_spill or (v_drain and v_next = 'queued') then null else result end,
           result_sha256 = case when v_spill or (v_drain and v_next = 'queued') then null else result_sha256 end,
           log_sha256 = case when v_spill or (v_drain and v_next = 'queued') then null else log_sha256 end,
           log_bytes = case when v_spill or (v_drain and v_next = 'queued') then null else log_bytes end,
           state = case when v_next = 'keep' then state else v_next end, lease_epoch = lease_epoch + 1,
           node_id = case when v_next = 'queued' then null else node_id end,
           boot_id = case when v_next = 'queued' then null else boot_id end, grant_seq = null
     where job_id = p_job_id;
    perform spawn_node_events(jsonb_build_array(jsonb_build_object(
        'name', coalesce(v_n.name, 'unknown'), 'type', 'remote_job.host_fault',
        'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', p_lease_epoch, 'kind', v_j.kind, 'node_id', v_j.node_id,
                                     'evidence', p_evidence, 'exit_code', v_j.exit_code,
                                     'strike', coalesce(p_strike, false) and not v_poison, 'strikes', v_strikes,
                                     'degraded', coalesce(v_strikes, 0) >= 3, 'poison', v_poison,
                                     'next', v_next, 'spill', v_spill, 'drain', v_drain, 'drain_refund', v_refund,
                                     'drain_refunds', v_j.drain_refunds + case when v_refund then 1 else 0 end),
        'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':host_fault')));
    return jsonb_build_object('ok', true, 'next', v_next, 'poison', v_poison,
                              'strikes', v_strikes, 'degraded', coalesce(v_strikes, 0) >= 3);
end $$;

-- The integrator's reading of a completed job whose node gave a verdict on the job's own inputs, believed or not.
create or replace function spawn_remote_job_valid(p_job_id text, p_lease_epoch bigint)
returns jsonb language plpgsql security definer as $$
declare
    v_j spawn_remote_jobs;
    v_n spawn_node_state;
    v_lock_mission bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner judges a remote job; % may not', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    select j.* into v_j from spawn_remote_jobs j
     where j.job_id = p_job_id and j.lease_epoch = p_lease_epoch and j.state = 'completed';
    if not found then
        return jsonb_build_object('ok', false);
    end if;
    if v_j.kind = 'agent' and v_j.task_id is not null then
        select k.mission_id into v_lock_mission from mission_tasks k where k.id = v_j.task_id;
        perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    end if;
    perform 1 from spawn_node_state n
     where n.node_id = v_j.node_id order by n.name
       for update;
    select * into v_n from spawn_node_state where node_id = v_j.node_id;
    select * into v_j from spawn_remote_jobs
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'completed' for update;
    if not found or v_j.node_id = any(v_j.excluded_nodes) then
        return jsonb_build_object('ok', false);
    end if;
    if exists (select 1 from spawn_remote_return_locks l
                where l.task_id = v_j.task_id and l.job_id = v_j.job_id and l.lease_epoch = v_j.lease_epoch) then
        return jsonb_build_object('ok', false, 'reserved', true);
    end if;
    update spawn_remote_jobs set lease_epoch = lease_epoch + 1, finished_at_ms = coalesce(finished_at_ms, spawn_now_ms())
     where job_id = p_job_id;
    if v_n.name is not null then
        -- A successful job clears only its own kind's streak: agent successes must not wipe gate strikes.
        if v_j.kind in ('gate', 'gate_shadow') then
            update spawn_node_state set gate_fault_strikes = 0, gate_fault_strike_at_ms = null where name = v_n.name;
        else
            update spawn_node_state set host_fault_strikes = 0, host_fault_strike_at_ms = null where name = v_n.name;
        end if;
    end if;
    return jsonb_build_object('ok', true,
                              'prior_strikes', coalesce(greatest(v_n.host_fault_strikes, v_n.gate_fault_strikes), 0),
                              'strikes', 0);
end $$;

-- Owner-only latest durable checkpoint lookup for a remote agent job.
create or replace function spawn_remote_job_latest_checkpoint(p_job_id text)
returns jsonb language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads remote job checkpoints; % may not', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    return (
        select to_jsonb(c)
          from spawn_remote_checkpoints c
         where c.job_id = p_job_id order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc limit 1);
end $$;

-- Owner-only atomic task recovery.
create or replace function spawn_remote_job_recover(
    p_job_id text, p_new_job_id text, p_target_node_id text, p_recovery_spec jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_old spawn_remote_jobs;
    v_ckpt spawn_remote_checkpoints;
    v_target spawn_node_state;
    v_existing spawn_remote_jobs;
    v_origin_node text;
    v_origin_name text := 'control';
    v_event_name text := 'control';
    v_fenced_epoch bigint;
    v_spec jsonb;
    v_cost jsonb;
    v_problem text;
    v_effective_target text;
    -- R5-1 (PR#400): the caller's opt-in to refuse fencing a lease that is still live under the FOR UPDATE lock.
    v_require_lease_expired boolean := false;
    -- R4-3: the resolved destination node id for the exclusion/append logic.
    v_dest_node text;
    v_excluded text[];
    v_cand spawn_remote_jobs;
    v_facts jsonb := '[]'::jsonb;
    -- R10 (PR#495 R6 P1): the chain behind `p_job_id`, walked back before anything is fenced.
    v_cur text;
    v_prev text;
    v_root text;
    v_seen text[];
    v_depth integer := 0;
    v_fan bigint;
    v_delivery_event_id bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner recovers remote jobs; % may not', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    -- R2-1: the successor id uses the runtime-2 job-id grammar (the same predicate `spawn_remote_agent_job_problem` applies to `job_id`).
    if coalesce(p_new_job_id, '') !~ '^[a-z0-9][a-z0-9_-]{7,63}$'
       or (p_recovery_spec is not null and jsonb_typeof(p_recovery_spec) is distinct from 'object') then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    -- R3-2: the explicit target parameter, when present, is a non-empty id.
    if p_target_node_id is not null and p_target_node_id = '' then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    -- R5-1: `require_lease_expired` is a caller opt-in, not part of the persisted successor spec.
    if (p_recovery_spec ? 'require_lease_expired' and jsonb_typeof(p_recovery_spec -> 'require_lease_expired') not in ('null', 'boolean'))
       or (p_recovery_spec ? 'checkpoint_turn_seq' and jsonb_typeof(p_recovery_spec -> 'checkpoint_turn_seq') <> 'null' and (jsonb_typeof(p_recovery_spec -> 'checkpoint_turn_seq') <> 'number' or (p_recovery_spec ->> 'checkpoint_turn_seq') !~ '^[1-9][0-9]*$'))
       or (p_recovery_spec ? 'checkpoint_lease_epoch' and jsonb_typeof(p_recovery_spec -> 'checkpoint_lease_epoch') <> 'null' and (jsonb_typeof(p_recovery_spec -> 'checkpoint_lease_epoch') <> 'number' or (p_recovery_spec ->> 'checkpoint_lease_epoch') !~ '^[1-9][0-9]*$')) then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    v_require_lease_expired := coalesce((p_recovery_spec ->> 'require_lease_expired')::boolean, false);
    select j.* into v_old from spawn_remote_jobs j where j.job_id = p_job_id for update;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'unknown_job');
    end if;
    -- R6-1A (PR#400 R6 P1): re-sample the ledger clock ONLY AFTER the FOR UPDATE row lock is acquired.
    v_now := spawn_now_ms();
    -- R2-5: a job that already reached its successful terminal state is not recovered.
    if v_old.state in ('completed', 'succeeded') then
        return jsonb_build_object('ok', false, 'error', 'already_succeeded');
    end if;
    -- R2-5/R3-5: single-successor idempotency.
    select j.* into v_existing
      from spawn_remote_jobs j
     where (j.spec ->> 'recovered_from_job_id') = p_job_id limit 1;
    if found then
        select c.* into v_ckpt
          from spawn_remote_checkpoints c
         where c.job_id = p_job_id order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc limit 1;
        return jsonb_build_object('ok', true, 'dedup', true, 'old_job_id', p_job_id, 'new_job_id', v_existing.job_id,
            'fenced_epoch', v_old.lease_epoch, 'checkpoint', to_jsonb(v_ckpt),
            'target_node_id', v_existing.spec ->> 'target_node_id',
            'recovery_plan', coalesce(v_existing.spec -> 'recovery_plan', 'null'::jsonb));
    end if;
    -- R10 (PR#495 R6 P1): a recovery chain is bounded, acyclic, single, and made of job ids nothing else ever used.
    if p_new_job_id = p_job_id then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'recovery_cycle');
    end if;
    -- A successor's id was never used.
    if exists (select 1 from spawn_remote_jobs j where j.job_id = p_new_job_id) or exists (select 1 from spawn_events e
                   where e.session_id = 'session_control' and e.event_name = 'node.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued'
                     and ((e.kind -> 'detail' -> 'record' ->> 'old_job_id') = p_new_job_id
                          or (e.kind -> 'detail' -> 'record' ->> 'new_job_id') = p_new_job_id))
       or exists (select 1 from spawn_events e
                   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
                     and (e.kind -> 'detail' -> 'record' ->> 'remote_job') = p_new_job_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'job_id_reused');
    end if;
    -- R11 (PR#495 R7 P1): this job was recovered once already.
    if exists (select 1 from spawn_events e
                where e.session_id = 'session_control' and e.event_name = 'node.recorded'
                  and e.kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued'
                  and (e.kind -> 'detail' -> 'record' ->> 'old_job_id') = p_job_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'already_recovered');
    end if;
    -- Back along the chain to the job the delivery named.
    v_cur := p_job_id;
    v_seen := array[p_job_id];
    loop
        select count(distinct prev.old_job_id), min(prev.old_job_id) into v_fan, v_prev
          from (
              select j.spec ->> 'recovered_from_job_id' as old_job_id
                from spawn_remote_jobs j
               where j.job_id = v_cur and (j.spec ->> 'recovered_from_job_id') is not null
              union
              select e.kind -> 'detail' -> 'record' ->> 'old_job_id'
                from spawn_events e
               where e.session_id = 'session_control' and e.event_name = 'node.recorded'
                 and e.kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued'
                 and (e.kind -> 'detail' -> 'record' ->> 'new_job_id') = v_cur and (v_old.task_id is null
                      or (e.kind -> 'detail' -> 'record' ->> 'task_id') is null
                      or (e.kind -> 'detail' -> 'record' ->> 'task_id') = v_old.task_id::text)) prev
         where prev.old_job_id is not null;
        if v_fan > 1 then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'recovery_ambiguous');
        end if;
        exit when v_prev is null;
        if v_prev = any(v_seen) or p_new_job_id = any(v_seen) then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'recovery_cycle');
        end if;
        v_depth := v_depth + 1;
        -- 64 hops already behind this job would make the successor the 65th, one past what the reader walks: refused, nothing written.
        if v_depth >= 64 then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'recovery_depth');
        end if;
        v_seen := array_append(v_seen, v_prev);
        v_cur := v_prev;
    end loop;
    v_root := v_cur;
    if v_old.task_id is not null then
        select e.id into v_delivery_event_id
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
           and e.kind -> 'detail' -> 'record' ->> 'id' = v_old.task_id::text
           and (e.kind -> 'detail' -> 'record' ->> 'remote_job') = v_root order by e.id desc limit 1;
    end if;
    -- R2-1: only a runtime-2 agent job whose spec carries an object `inputs` can be copied into a valid successor.
    if v_old.kind is distinct from 'agent' or jsonb_typeof(v_old.spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    -- R12 (PR#495 R8 P1): this job is the one the delivery is now.
    if v_delivery_event_id is not null and spawn_task_remote_job(v_old.task_id) is distinct from p_job_id then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'recovery_ambiguous');
    end if;
    select c.* into v_ckpt
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id
       and (nullif(p_recovery_spec ->> 'checkpoint_turn_seq', '') is null or c.turn_seq = (p_recovery_spec ->> 'checkpoint_turn_seq')::bigint) and (nullif(p_recovery_spec ->> 'checkpoint_lease_epoch', '') is null or c.lease_epoch = (p_recovery_spec ->> 'checkpoint_lease_epoch')::bigint)
     order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc limit 1;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'no_checkpoint');
    end if;
    -- R5-1 (P1): never fence a lease a heartbeat has just renewed.
    if v_require_lease_expired and v_old.state = 'leased' and v_old.lease_expires_ms > v_now and v_old.node_id = v_ckpt.node_id
       and v_old.lease_epoch = v_ckpt.lease_epoch then
        return jsonb_build_object('ok', false, 'error', 'lease_still_live', 'node_id', v_old.node_id,
            'lease_epoch', v_old.lease_epoch, 'turn_seq', v_ckpt.turn_seq, 'native_session_id', v_ckpt.native_session_id);
    end if;
    -- R3-1: build the merged successor spec and rewrite `inputs.terminal` to the NEW job id BEFORE any fencing or other write, then.
    v_spec := coalesce(v_old.spec, '{}'::jsonb) || coalesce(p_recovery_spec, '{}'::jsonb) || jsonb_build_object(
                  'recovered_from_job_id', p_job_id, 'checkpoint', to_jsonb(v_ckpt));
    -- R5-1: the guard flag is control-plane only.
    v_spec := v_spec - 'require_lease_expired' - 'checkpoint_turn_seq' - 'checkpoint_lease_epoch';
    if jsonb_typeof(v_spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'inputs');
    end if;
    -- `create_if_missing = true` keeps a spec whose inputs object exists well-formed.
    v_spec := jsonb_set(v_spec, '{inputs,terminal}', to_jsonb(p_new_job_id), true);
    if jsonb_typeof(v_spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'inputs');
    end if;
    -- Phase 2A: a successor carries its predecessor's context pack.
    if (v_old.spec #>> '{inputs,context_digest}') is not null and (v_spec #>> '{inputs,context_digest}')
           is distinct from (v_old.spec #>> '{inputs,context_digest}') then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'context_digest');
    end if;
    if v_old.task_id is not null and (v_spec #>> '{inputs,context_digest}') is null
       and exists (select 1 from coord_contracts c where c.task = v_old.task_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'context_digest');
    end if;
    v_cost := case when (v_spec #>> '{inputs,engine}') is not null and (v_spec #>> '{inputs,engine}') is distinct from (v_old.spec #>> '{inputs,engine}') then (coalesce(v_old.cost, '{}'::jsonb) - ('agent_' || coalesce(v_old.spec #>> '{inputs,engine}', ''))) || jsonb_build_object('agent_' || (v_spec #>> '{inputs,engine}'), 1) else coalesce(v_old.cost, '{}'::jsonb) end;
    v_problem := spawn_remote_agent_job_problem(jsonb_build_object('job_id', p_new_job_id, 'kind', 'agent', 'spec', v_spec,
        'cost', v_cost, 'attended_on', v_old.attended_on));
    if v_problem is not null then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', v_problem);
    end if;
    -- And the pack itself is the predecessor's, whole.
    if (v_old.spec #>> '{inputs,context_digest}') is not null and (select coalesce(jsonb_agg(a order by a), '[]'::jsonb)
              from jsonb_array_elements(case when jsonb_typeof(v_spec -> 'artifact_urls') = 'array'
                            then v_spec -> 'artifact_urls' else '[]'::jsonb end) a
             where a ->> 'role' = 'context_pack') is distinct from (select coalesce(jsonb_agg(a order by a), '[]'::jsonb)
              from jsonb_array_elements(case when jsonb_typeof(v_old.spec -> 'artifact_urls') = 'array'
                            then v_old.spec -> 'artifact_urls' else '[]'::jsonb end) a
             where a ->> 'role' = 'context_pack') then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'context_pack');
    end if;
    -- R3-2: the pin carried inside `p_recovery_spec` must be a JSON string (or JSON null) and non-empty.
    if p_recovery_spec ? 'target_node_id' then
        if jsonb_typeof(p_recovery_spec -> 'target_node_id') not in ('null', 'string')
           or (jsonb_typeof(p_recovery_spec -> 'target_node_id') = 'string'
               and (p_recovery_spec ->> 'target_node_id') = '') then
            return jsonb_build_object('ok', false, 'error', 'bad_request');
        end if;
        if p_target_node_id is not null and (p_recovery_spec ->> 'target_node_id') is not null
           and p_target_node_id is distinct from (p_recovery_spec ->> 'target_node_id') then
            return jsonb_build_object('ok', false, 'error', 'bad_request');
        end if;
    end if;
    v_effective_target := coalesce(p_target_node_id, p_recovery_spec ->> 'target_node_id');
    if v_effective_target is not null then
        v_spec := v_spec || jsonb_build_object('target_node_id', v_effective_target);
    else
        v_spec := v_spec - 'target_node_id';
    end if;
    -- Final contract check on the normalized spec.
    v_problem := spawn_remote_agent_job_problem(jsonb_build_object('job_id', p_new_job_id, 'kind', 'agent', 'spec', v_spec,
        'cost', v_cost, 'attended_on', v_old.attended_on));
    if v_problem is not null then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', v_problem);
    end if;
    -- R3-3/R4-3: the exclusion set is fixed BEFORE the fence.
    if v_effective_target is null and v_old.attended_on is not null then
        select n.* into v_target from spawn_node_state n where n.name = v_old.attended_on;
    end if;
    v_dest_node := coalesce(v_effective_target, case when v_old.attended_on is not null then v_target.node_id end);
    v_excluded := coalesce(v_old.excluded_nodes, '{}');
    v_origin_node := v_old.node_id;
    -- A pin naming a node the old job already excludes (a prior host fault) is refused pre-write with zero mutation.
    if v_effective_target is not null and v_effective_target = any(v_excluded) then
        return jsonb_build_object('ok', false, 'error', 'ineligible_target');
    end if;
    -- Append the origin to the successor's exclusion set only when the destination is a DIFFERENT node and the origin is not already.
    if v_origin_node is not null and v_dest_node is distinct from v_origin_node and not (v_origin_node = any(v_excluded)) then
        v_excluded := array_append(v_excluded, v_origin_node);
    end if;
    -- The synthetic successor row handed to the owner-5A admission predicate.
    v_cand := v_old;
    v_cand.job_id := p_new_job_id;
    v_cand.kind := 'agent';
    v_cand.spec := v_spec;
    v_cand.requires := coalesce(v_old.requires, '{}'::jsonb);
    v_cand.cost := v_cost;
    v_cand.required_labels := coalesce(v_old.required_labels, '{}'::text[]);
    v_cand.excluded_nodes := v_excluded;
    -- R3-2/R4-4: pre-write eligibility via PLAIN node reads (no `for update`), so the lock order stays safe against.
    if v_effective_target is not null then
        select n.* into v_target from spawn_node_state n where n.node_id = v_effective_target;
        if not found or v_target.status is distinct from 'active' or v_target.lost_recorded or v_target.drained
           or v_target.degraded or v_target.cell_id is distinct from v_old.cell_id
           or not spawn_node_admits(v_target.name, v_target.spec, v_cand) then
            return jsonb_build_object('ok', false, 'error', 'ineligible_target');
        end if;
        v_event_name := v_target.name;
    elsif v_old.attended_on is not null then
        -- An unpinned attended recovery can only land on the operator's own named node (owner decision 5A).
        select n.* into v_target from spawn_node_state n where n.name = v_old.attended_on;
        if not found or v_target.status is distinct from 'active' or v_target.lost_recorded or v_target.drained
           or v_target.degraded or v_target.cell_id is distinct from v_old.cell_id or (v_target.node_id = any(v_excluded))
           or not spawn_node_admits(v_target.name, v_target.spec, v_cand) then
            return jsonb_build_object('ok', false, 'error', 'ineligible_target');
        end if;
        v_event_name := v_target.name;
    end if;
    v_fenced_epoch := v_old.lease_epoch;
    if v_origin_node is not null then
        select n.name into v_origin_name from spawn_node_state n where n.node_id = v_origin_node;
        v_origin_name := coalesce(v_origin_name, 'control');
    end if;
    if v_old.state in ('queued', 'leased', 'result_pending') then
        v_fenced_epoch := v_old.lease_epoch + 1;
        update spawn_remote_jobs set state = 'cancelled', lease_epoch = v_fenced_epoch, finished_at_ms = v_now, node_id = null,
               boot_id = null, lease_expires_ms = null, grace_until_ms = null, grant_seq = null,
               runtime_phase = case when runtime_phase is not null then 'done' else null end
         where job_id = p_job_id;
        v_facts := v_facts || jsonb_build_array(jsonb_build_object('name', v_origin_name, 'type', 'remote_job.lease_fenced',
            'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', v_fenced_epoch,
                'reason', 'recovered', 'next', 'cancelled', 'kind', v_old.kind),
            'key', 'remote_job:' || p_job_id || ':' || v_fenced_epoch || ':fenced'));
    end if;
    insert into spawn_remote_jobs (job_id, kind, cell_id, priority, judging_id, mission_id, task_id,
        spec, requires, cost, base_commit, excluded_nodes, max_attempts,
        enqueued_at_ms, queue_deadline_ms, attended_on, required_labels) values (
        p_new_job_id, 'agent', v_old.cell_id, v_old.priority, null, v_old.mission_id, v_old.task_id,
        v_spec, coalesce(v_old.requires, '{}'::jsonb), v_cost,
        v_old.base_commit, v_excluded, v_old.max_attempts, v_now, v_now + 60000, v_old.attended_on,
        coalesce(v_old.required_labels, '{}'::text[]));
    v_facts := v_facts || jsonb_build_array(jsonb_build_object('name', v_event_name, 'type', 'remote_job.recovery_enqueued',
        'fields', jsonb_build_object('old_job_id', p_job_id, 'new_job_id', p_new_job_id,
            'target_node_id', v_effective_target, 'snapshot_digest', v_ckpt.snapshot_digest, 'turn_seq', v_ckpt.turn_seq,
            -- What delivery this hop belongs to, so the reader walking a swept hop never follows a record of another delivery's.
            'task_id', v_old.task_id, 'delivery_event_id', v_delivery_event_id),
        'key', 'remote_job:' || p_new_job_id || ':recovery'));
    perform spawn_node_events(v_facts);
    return jsonb_build_object('ok', true, 'dedup', false, 'old_job_id', p_job_id, 'new_job_id', p_new_job_id,
        'fenced_epoch', v_fenced_epoch, 'checkpoint', to_jsonb(v_ckpt), 'target_node_id', v_effective_target,
        'recovery_plan', coalesce(v_spec -> 'recovery_plan', 'null'::jsonb));
end $$;

-- Wake through the existing idempotent command ledger. The row lock closes
-- completion-before-wait and concurrent report/task-transition races.
create or replace function spawn_notify_child(p_child bigint, p_outcome text) returns void language plpgsql as $$
declare
    parent mission_tasks;
begin
    perform spawn_lock_migrate_shared();
    update spawn_notification_mailbox set state='notified' where child_task=p_child and state <> 'notified'
        returning parent_task into parent.id;
    if not found then return; end if;
    -- A different child finishing must not resume a targeted wait.
    if exists (select from spawn_notification_mailbox where parent_task=parent.id and state='waiting') then return; end if;
    select * into parent from mission_tasks where id=parent.id and state='delivered';
    if not found then return; end if;
    perform spawn_submit('runtime','child_' || p_child, parent.agent_id, parent.session_id,
        jsonb_build_object('type','input','text',jsonb_build_object('task_id',p_child,'status',p_outcome)::text,
            'tags',jsonb_build_array('followup')));
end $$;

create or replace function spawn_child_finished() returns trigger language plpgsql as $$
begin
    perform spawn_notify_child(new.id,new.state);
    return new;
end $$;
drop trigger if exists spawn_child_finished on mission_tasks;
create trigger spawn_child_finished after update of state on mission_tasks for each row
    when (new.state in ('reported','accepted','cancelled','landed') and old.state <> new.state)
    execute function spawn_child_finished();

-- The authenticated bridge supplies node and boot, never the tool arguments.
create or replace function spawn_node_gw_runtime(p_node text,p_boot text,p_frame jsonb)
returns jsonb language plpgsql security definer as $$
declare
    op text := p_frame->>'type';
    sid text := p_frame->>'session_id';
    args jsonb := p_frame->'arguments';
    tool text := p_frame->>'tool';
    job spawn_remote_jobs;
    task mission_tasks;
    cmd spawn_commands;
    child bigint;
    target text;
    outcome text;
    detail text;
    result jsonb;
    page jsonb := '[]';
    cur bigint;
    entry record;
    size integer := 0;
    v_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    select j.mission_id into v_mission
      from spawn_remote_jobs j join mission_tasks t on t.id=j.task_id
     where j.kind='agent' and j.node_id=p_node and j.boot_id=p_boot and j.state='leased'
       and j.lease_expires_ms > spawn_now_ms() and t.state='delivered'
       and case when op='bind' then j.job_id=p_frame->>'job_id'
            and j.runtime_phase is not null and j.lease_epoch::text=p_frame->>'epoch'
           else t.session_id=sid and j.runtime_phase <> 'starting' end
     limit 1;
    if not found then raise exception 'unbound runtime session'; end if;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_mission));
    if op = 'mcp.request' and tool = 'spawn_delegate_task' then
        perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    end if;
    perform 1 from spawn_node_state where node_id=p_node and boot_id=p_boot and status='active' and not lost_recorded for share;
    if not found then raise exception 'stale runtime node'; end if;
    select j.* into job from spawn_remote_jobs j join mission_tasks t on t.id=j.task_id
        where j.kind='agent' and j.node_id=p_node and j.boot_id=p_boot and j.state='leased'
          and j.lease_expires_ms > spawn_now_ms() and t.state='delivered'
          and case when op='bind' then j.job_id=p_frame->>'job_id'
               and j.runtime_phase is not null and j.lease_epoch::text=p_frame->>'epoch'
              else t.session_id=sid and j.runtime_phase <> 'starting' end
        for update of j;
    if not found then raise exception 'unbound runtime session'; end if;
    select * into strict task from mission_tasks where id=job.task_id;
    if op='bind' then
        if job.runtime_phase='starting' then
            update spawn_remote_jobs set runtime_phase='active' where job_id=job.job_id;
        end if;
        return jsonb_build_object('session_id',task.session_id,'turn_id',job.runtime_turn,'phase',job.runtime_phase);
    elsif op='resume' then
        update spawn_remote_jobs set runtime_phase='active', runtime_detail=null
            where job_id=job.job_id and runtime_phase in ('waiting','blocked');
        return '{}'::jsonb;
    elsif op='claim' then
        select * into cmd from spawn_commands where session_id=sid and state='pending'
            order by id limit 1 for update;
        if not found then return '{}'::jsonb; end if;
        if cmd.lease_until_ms > spawn_now_ms() then
            return jsonb_build_object('retry_ms',greatest(1,cmd.lease_until_ms-spawn_now_ms()));
        end if;
        update spawn_commands set lease_worker='runtime:'||job.job_id, lease_attempt=lease_attempt+1,
            lease_until_ms=spawn_now_ms()+15000 where id=cmd.id;
        return jsonb_build_object('id',cmd.id,'attempt',cmd.lease_attempt+1,'action',cmd.action,'turn_id',job.runtime_turn);
    elsif op='finish' then
        select * into strict cmd from spawn_commands where id=(p_frame->>'id')::bigint and session_id=sid
            and lease_worker='runtime:'||job.job_id and lease_attempt=(p_frame->>'attempt')::integer;
        outcome := spawn_finish(cmd.id,cmd.lease_attempt,p_frame->>'error' is null,p_frame->>'error');
        if outcome='done' and p_frame->>'error' is null and cmd.action->>'type'='input' then
            update spawn_remote_jobs set runtime_phase='active',runtime_detail=null where job_id=job.job_id
                and runtime_phase in ('waiting','blocked');
        end if;
        if exists (select from spawn_commands where session_id=sid and state='pending') then
            perform pg_notify('spawn_runtime',sid);
        end if;
        return to_jsonb(outcome);
    elsif op='turn.item' then
        insert into spawn_session_turn_items(session_id,turn_id,seq,ts_ms,item)
            values(sid,p_frame->>'turn_id',(p_frame->>'seq')::bigint,(p_frame->>'ts_ms')::bigint,p_frame->'item')
            on conflict(session_id,turn_id,seq) do nothing;
        if found then
            outcome := p_frame#>>'{item,kind}';
            update spawn_remote_jobs set runtime_turn=case when outcome not in ('completed','failed','blocked')
                    and runtime_phase='active' then p_frame->>'turn_id' end,
                runtime_phase=case when outcome='blocked' and runtime_turn=p_frame->>'turn_id' then 'blocked' else runtime_phase end,
                runtime_detail=case when outcome='blocked' and runtime_turn=p_frame->>'turn_id' then p_frame#>>'{item,text}' else runtime_detail end
                where job_id=job.job_id and (runtime_turn is distinct from p_frame->>'turn_id'
                    or outcome in ('completed','failed','blocked'));
            if outcome='failed' then perform spawn_notify_child(task.id,outcome); end if;
        end if;
        return '{}'::jsonb;
    elsif op is distinct from 'mcp.request' then raise exception 'invalid runtime frame';
    end if;
    if tool='spawn_report' then
        outcome := args->>'status';
        detail := case when outcome='blocked' then args->>'question' else args->>'summary' end;
        if outcome is null or outcome not in ('progress','blocked','done')
           or (outcome='blocked' and (jsonb_typeof(args->'question') is distinct from 'string' or btrim(detail)='')) then raise exception 'invalid report'; end if;
        update spawn_remote_jobs set runtime_phase=case when outcome='progress' then 'active' else outcome end,
            runtime_detail=left(detail,2048),runtime_turn=case when outcome='progress' then runtime_turn end
            where job_id=job.job_id;
        if outcome='done' then perform spawn_notify_child(task.id,outcome); end if;
        return jsonb_build_object('status',outcome,'released',outcome='blocked');
    elsif tool='spawn_delegate_task' then
        select child_task into child from spawn_notification_mailbox where parent_task=task.id and call_id=p_frame->>'call_id';
        if child is null then
            detail := args->>'task';
            if jsonb_typeof(args->'task') is distinct from 'string' or btrim(detail)='' or octet_length(detail)>4096 or job.attended_on is not null
               or exists(select from spawn_notification_mailbox where child_task=task.id)
               or (select count(*) from spawn_notification_mailbox where parent_task=task.id)>=8 then
                raise exception 'delegation outside task boundary'; end if;
            if not exists(select from mission_missions where id=task.mission_id and state in ('open','active')
                and halted is null and pause_event is null and sources->>0 is not null) then
                raise exception 'mission unavailable'; end if;
            if exists(select from mission_tasks where mission_id=task.mission_id and btrim(brief)=btrim(detail)
                and state in ('assigned','delivered','reported','revise','landing')) then raise exception 'duplicate brief'; end if;
            child := nextval(pg_get_serial_sequence('mission_tasks','id'));
            perform spawn_control_record(jsonb_build_object('type','task.assigned','id',child,
                'mission_id',task.mission_id,'kind','ephemeral','agent_id','agent_worker_child_'||child,
                'session_id','session_worker_child_'||child,'brief',detail,'model',task.model,
                'engine',job.spec#>>'{inputs,engine}','placement','remote','created_by','spawn_supervisor'));
            insert into spawn_notification_mailbox(parent_task,call_id,child_task) values(task.id,p_frame->>'call_id',child);
        end if;
        return jsonb_build_object('task_id',child,'session_id','session_worker_child_'||child);
    elsif tool='spawn_wait' then
        child := (args->>'task_id')::bigint;
        update spawn_notification_mailbox set state='subscribed' where parent_task=task.id and state='waiting' and child_task<>child;
        update spawn_notification_mailbox set state=case when state='notified' then state else 'waiting' end
            where parent_task=task.id and child_task=child returning state into outcome;
        if not found then raise exception 'not a child'; end if;
        if outcome='waiting' then
            update spawn_remote_jobs set runtime_phase='waiting',runtime_turn=null,runtime_detail='task '||child
                where job_id=job.job_id;
        end if;
        return jsonb_build_object('status',outcome,'released',outcome='waiting','task_id',child);
    elsif tool='spawn_read_thread' then
        target := coalesce(args->>'session_id',sid);
        if target<>sid and not exists (
            select from spawn_notification_mailbox m join mission_tasks t on
                (m.parent_task=task.id and t.id=m.child_task or m.child_task=task.id and t.id=m.parent_task)
                 where t.session_id=target) then raise exception 'unrelated thread'; end if;
        cur := coalesce((args->>'cursor')::bigint,0);
        for entry in select id,turn_id,seq,ts_ms,item from spawn_session_turn_items
            where session_id=target and id>cur and id<=coalesce((args->>'through')::bigint,9223372036854775807)
            order by id limit greatest(1,least(coalesce((args->>'limit')::int,32),100))
        loop
            result := to_jsonb(entry);
            if octet_length(result::text)>240000 then
                result := jsonb_set(result,'{item}',jsonb_build_object('kind',entry.item->>'kind','truncated',true));
            end if;
            size := size + octet_length(result::text);
            exit when size > 240000;
            page := page || result;
            cur := entry.id;
        end loop;
        return jsonb_build_object('session_id',target,'items',page,'next_cursor',cur);
    end if;
    raise exception 'unknown tool';
end $$;

-- spawn-node v1 ledger: end (PR S1).

-- The alert transitions: the loop's `alert.fired` and `alert.cleared` records (`spawn_alert_record`, owner only), each once per.
create or replace function spawn_alert_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record alerts', session_user using errcode = '42501';
    end if;
    if v_type not in ('alert.fired', 'alert.cleared', 'alert.judged', 'alert.updated') then
        raise exception 'not an alert record: %', v_type;
    end if;
    -- The owner's judgement (objective 092): `{type, key, verdict}`, checked as the fold checks it, before anything is written.
    if v_type = 'alert.judged' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'key', 'verdict')) then
            raise exception 'an alert judgement is {type, key, verdict}, nothing else';
        end if;
        if coalesce(p_record ->> 'verdict', '') not in ('right', 'false', 'stale', 'duplicate') then
            raise exception 'an alert verdict is right, false, stale or duplicate, not %',
                            coalesce(p_record ->> 'verdict', 'none');
        end if;
        if not exists (select 1 from spawn_alerts where key = p_record ->> 'key') then
            raise exception 'no alert has the key %', p_record ->> 'key';
        end if;
        if exists (select 1 from spawn_alerts where key = p_record ->> 'key' and notice) then
            raise exception 'alert % is a notice: a notice is not judged', p_record ->> 'key';
        end if;
        if exists (select 1 from spawn_alerts
                    where key = p_record ->> 'key' and verdict is not null) then
            raise exception 'alert % is judged already', p_record ->> 'key';
        end if;
        return spawn_control_record(p_record);
    end if;
    if nullif(p_record ->> 'key', '') is null or nullif(p_record ->> 'kind', '') is null
       or nullif(p_record ->> 'subject', '') is null then
        raise exception 'an alert record names a key, a kind and a subject: %', p_record;
    end if;
    if v_type = 'alert.fired' then
        if exists (select 1 from spawn_alerts where key = p_record ->> 'key') then
            raise exception 'alert % was already fired', p_record ->> 'key';
        end if;
    elsif v_type = 'alert.updated' then
        -- An open alert's current text and evidence (objective 219).
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and state = 'open' and not notice and kind = p_record ->> 'kind'
                          and subject = p_record ->> 'subject') then
            raise exception 'alert % is not an open % alert of %: nothing to update',
                            p_record ->> 'key', p_record ->> 'kind', p_record ->> 'subject';
        end if;
        if coalesce(btrim(p_record ->> 'text'), '') = '' then
            raise exception 'an alert update names its text: %', p_record ->> 'key';
        end if;
    else
        if not exists (select 1 from spawn_alerts where key = p_record ->> 'key') then
            raise exception 'alert % was not fired', p_record ->> 'key';
        end if;
        if exists (select 1 from spawn_alerts
                    where key = p_record ->> 'key' and state <> 'open') then
            raise exception 'alert % is not open: nothing to clear', p_record ->> 'key';
        end if;
    end if;
    return spawn_control_record(p_record);
end $$;

-- Messages (objective 045.

-- Each `message.taken` by session and command.
create index if not exists spawn_events_message_taken
    on spawn_events (session_id, ((kind -> 'detail' ->> 'command_id')::bigint), id)
    where event_name = 'message.taken';

-- When the first loop that types markers started (`host.messages_marked`), null before any did.
create or replace function spawn_messages_marked_from() returns bigint language sql stable as $$
    select min(e.recorded_at_ms) from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked'
$$;

-- The message of command `p_id` (its session, action, state, creation and finish.
create or replace function spawn_command_message(p_id bigint, p_session text, p_action jsonb, p_state text, p_succeeded boolean,
                                                 p_created bigint, p_finished bigint, p_bound_ms bigint,
                                                 p_marked_from bigint, p_now bigint) returns jsonb language plpgsql stable as $$
declare
    v_type text := p_action ->> 'type';
    v_typed_at bigint;
    v_typing_exec text;
    v_typing_at bigint;
    v_typing_id bigint;
    v_marked boolean;
    v_taken bigint;
    v_taken_id bigint;
    v_taken_at bigint;
    v_answered_at bigint;
    v_own_exec text;
    v_exec text;
    v_tracked boolean;
    v_from bigint;
    v_ended boolean;
    v_live_since bigint;
    v_acted jsonb;
    v_acted_at bigint;
    v_later_id bigint;
    v_later bigint;
    v_later_at bigint;
begin
    if not (v_type = 'input' or (v_type in ('start', 'resume') and coalesce(p_action ->> 'prompt', '') <> '')) then
        return null;
    end if;
    select min(e.recorded_at_ms) into v_typed_at from spawn_events e
     where e.session_id = p_session and e.source = 'bridge' and e.source_event_id = 'cmd_' || p_id || ':typed';
    select e.execution_id, e.recorded_at_ms, e.id into v_typing_exec, v_typing_at, v_typing_id
      from spawn_events e
     where e.session_id = p_session and e.source = 'bridge'
       and e.source_event_id in ('cmd_' || p_id || ':typing', 'cmd_' || p_id || ':message') order by e.id limit 1;
    v_marked := exists (select 1 from spawn_events e
                         where e.session_id = p_session and e.source = 'bridge'
                           and e.source_event_id = 'cmd_' || p_id || ':message');
    select count(*), min(e.id) into v_taken, v_taken_id from spawn_events e
     where e.session_id = p_session and e.event_name = 'message.taken' and (e.kind -> 'detail' ->> 'command_id')::bigint = p_id;
    if v_taken_id is not null then
        select e.recorded_at_ms into v_taken_at from spawn_events e where e.id = v_taken_id;
        select e.recorded_at_ms into v_answered_at from spawn_events e
         where e.session_id = p_session and e.event_name in ('turn.stopped', 'turn.failed') and e.id > v_taken_id
         order by e.id limit 1;
    end if;
    if not exists (select 1 from spawn_events e
                    where e.session_id = p_session and e.event_name = 'message.taken' and e.recorded_at_ms <= p_created) then
        -- The session's transcript had held no marker when it was sent.
        v_tracked := false;
    elsif v_marked then
        v_tracked := true;
        v_from := p_created;
    elsif v_typing_exec is null and p_marked_from is not null and not exists (select 1 from spawn_events e
                           where e.session_id = p_session and e.source = 'bridge'
                             and e.source_event_id = 'cmd_' || p_id || ':typing')
          and (p_finished is null or p_finished >= p_marked_from) and p_succeeded is not false then
        v_tracked := true;
        v_from := greatest(p_created, p_marked_from);
    else
        v_tracked := false;
    end if;
    -- It waited for its turn: the bound runs from the session's last busy screen or turn end after its start and before the Bridge began.
    if v_tracked and v_taken = 0 then
        select greatest(v_from, max(x.at)) into v_from from ((select e.recorded_at_ms as at from spawn_events e
              where e.session_id = p_session and e.event_name = 'screen.observed' and e.kind -> 'detail' ->> 'state' = 'busy'
                and (v_typing_id is null or e.id < v_typing_id) order by e.id desc limit 1)
            union all (select e.recorded_at_ms from spawn_events e
              where e.session_id = p_session and e.event_name = 'turn.stopped' and (v_typing_id is null or e.id < v_typing_id)
              order by e.id desc limit 1)
            union all (select e.recorded_at_ms from spawn_events e
              where e.session_id = p_session and e.event_name = 'turn.failed' and (v_typing_id is null or e.id < v_typing_id)
              order by e.id desc limit 1)) x
         where x.at <= coalesce(v_typing_at, p_now);
    end if;
    -- A later message of its session taken (objective 138): the first taking, by event id, naming a greater command id.
    if v_tracked and v_typed_at is not null and v_taken = 0 then
        select min(e.id) into v_later_id from spawn_events e
         where e.session_id = p_session and e.event_name = 'message.taken'
           and (e.kind -> 'detail' ->> 'command_id')::bigint > p_id;
        if v_later_id is not null then
            select (e.kind -> 'detail' ->> 'command_id')::bigint, e.recorded_at_ms
              into v_later, v_later_at from spawn_events e where e.id = v_later_id;
        end if;
    end if;
    -- The session ended with it: the execution it was typed into, or its own start's, ended.
    if v_type in ('start', 'resume') then
        select e.execution_id into v_own_exec from spawn_events e
         where e.session_id = p_session and e.event_name = 'execution.started'
           and (e.kind -> 'detail' ->> 'command_id')::bigint = p_id order by e.id limit 1;
    end if;
    v_exec := coalesce(v_typing_exec, v_own_exec);
    if v_exec is not null then
        v_ended := exists (select 1 from spawn_events e
                            where e.session_id = p_session and e.event_name = 'execution.ended'
                              and e.source = 'bridge' and e.execution_id = v_exec);
    else
        -- The session's live execution: its latest start, with no end.
        select s.recorded_at_ms into v_live_since from spawn_events s
         where s.session_id = p_session and s.event_name = 'execution.started' and not exists (select 1 from spawn_events x
                            where x.session_id = s.session_id and x.event_name = 'execution.ended'
                              and x.source = 'bridge' and x.execution_id = s.execution_id) order by s.id desc limit 1;
        -- An unfinished one has not ended: the Bridge finishes it, and a start or resume before it may give it an execution yet.
        v_ended := p_state in ('failed', 'cancelled') or p_succeeded is false or (p_state = 'finished'
                       and (v_live_since is null or v_live_since > coalesce(p_finished, p_now)));
    end if;
    -- Its answer (objective 046).
    select e.kind -> 'detail', e.recorded_at_ms into v_acted, v_acted_at from spawn_events e
     where e.session_id = p_session and e.source = 'bridge' and e.source_event_id = p_id || ':acted';
    return jsonb_build_object('state', case when v_acted is not null then 'acted'
                      when v_answered_at is not null then 'answered'
                      when v_taken_at is not null then 'taken'
                      when v_typed_at is not null then 'typed'
                      else 'recorded' end, 'acted', case when v_acted is not null
                      then jsonb_build_object('outcome', v_acted ->> 'outcome',
                                              'why', coalesce(v_acted -> 'why', 'null'::jsonb)) end, 'acted_at_ms', v_acted_at,
        'typed_at_ms', v_typed_at, 'taken_at_ms', v_taken_at, 'answered_at_ms', v_answered_at, 'taken', v_taken,
        'not_taken', v_taken = 0 and v_tracked and p_now - v_from >= p_bound_ms, 'tracked', v_tracked,
        'due_ms', case when v_tracked and v_taken = 0 then v_from + p_bound_ms end, 'typed', v_typed_at is not null,
        'ended', v_ended, 'later_taken', v_later, 'later_taken_at_ms', v_later_at);
end $$;

-- The owner (the loop) and `spawn serve`'s reader login read messages; nobody else is handed a function over the log.
revoke execute on function spawn_messages_marked_from() from public;
revoke execute on function spawn_command_message(bigint, text, jsonb, text, boolean, bigint,
                                                 bigint, bigint, bigint, bigint) from public;

-- The backup records: the loop's `spawn backup dump|bundle|verify` writes them through `spawn_backup_record` (owner only).
create or replace function spawn_backup_record(p_record jsonb) returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record backups', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' not in ('backup.dumped', 'backup.bundled', 'backup.verified',
                                   'backup.stored', 'backup.drilled.transcripts', 'backup.drilled.missions',
                                   'backup.drilled.controllers', 'backup.drilled.sync') then
        raise exception 'not a backup record: %', p_record ->> 'type';
    end if;
    -- A `spawn store put` run (crate backup/store.rs).
    if p_record ->> 'type' = 'backup.stored' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'area', 'host', 'account', 'manifest', 'files',
                                    'unchanged', 'grown', 'whole', 'segments_written',
                                    'segments_found', 'bytes_written', 'sealed_with')) then
            raise exception 'a backup.stored record has type, area, host, account, manifest, files, unchanged, grown, whole, segments_written, segments_found, bytes_written and optionally sealed_with, and nothing else';
        end if;
        -- The key that sealed the run's objects (objective 115).
        if p_record ? 'sealed_with' and (jsonb_typeof(p_record -> 'sealed_with') is distinct from 'string'
                or p_record ->> 'sealed_with' !~ '^k[1-9][0-9]*$') then
            raise exception 'a backup.stored record''s sealed_with, when present, is a key''s name: a string k1, k2, ...';
        end if;
        if p_record ->> 'area' is null or p_record ->> 'area' not in ('transcripts', 'sessions')
           or jsonb_typeof(p_record -> 'host') is distinct from 'string'
           or jsonb_typeof(p_record -> 'account') is distinct from 'string'
           or jsonb_typeof(p_record -> 'manifest') is distinct from 'string'
           or exists (select 1 from unnest(array['files', 'unchanged', 'grown', 'whole', 'segments_written', 'segments_found',
                                                 'bytes_written']) f
                       where jsonb_typeof(p_record -> f) is distinct from 'number' or (p_record ->> f)::numeric < 0
                          or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)) then
            raise exception 'a backup.stored record: area transcripts or sessions, host, account and manifest strings, the counts whole numbers';
        end if;
    end if;
    -- A restore drill's verdict on one resource (`spawn backup restore-drill`, objective 104).
    if p_record ->> 'type' in ('backup.drilled.transcripts', 'backup.drilled.missions', 'backup.drilled.sync') then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'ok', 'reason', 'bundle', 'bundle_event_id', 'mismatches', 'duration_ms')) then
            raise exception 'a drill record has type, ok, reason, bundle, bundle_event_id, mismatches and duration_ms, and nothing else';
        end if;
    end if;
    -- The controllers' drill (objective 198), one record per controller.
    if p_record ->> 'type' = 'backup.drilled.controllers' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'ok', 'reason', 'bundle', 'bundle_event_id',
                                    'mismatches', 'duration_ms', 'run', 'controller',
                                    'missions', 'source', 'current', 'prev', 'left_out', 'failure_category')) then
            raise exception 'a controllers drill record has type, ok, reason, bundle, bundle_event_id, mismatches, duration_ms, run, controller, missions, source, current, prev, left_out and optionally failure_category, and nothing else';
        end if;
        if coalesce(jsonb_typeof(p_record -> 'failure_category'), 'absent') not in ('string', 'null', 'absent')
           or length(p_record ->> 'failure_category') > 64 then
            raise exception 'a controllers drill record''s failure_category, when present, is a short (at most 64 characters) string';
        end if;
        -- R3 (PR #525): `run` is the drill run's start clock ms and orders overlapping runs in the alert fold.
        if coalesce(jsonb_typeof(p_record -> 'run'), 'absent') not in ('number', 'null', 'absent')
           or (jsonb_typeof(p_record -> 'run') = 'number' and ((p_record ->> 'run')::numeric < 0
                    or (p_record ->> 'run')::numeric <> trunc((p_record ->> 'run')::numeric))) then
            raise exception 'a controllers drill record''s run, when present, is a non-negative whole number (the run start in milliseconds)';
        end if;
    end if;
    if p_record ->> 'type' = 'backup.drilled.controllers' and (jsonb_typeof(p_record -> 'ok') is distinct from 'boolean'
            or (p_record ->> 'ok')::boolean or exists (select 1 from jsonb_object_keys(p_record) k
                        where k in ('controller', 'missions', 'source', 'current', 'prev', 'left_out'))) then
        -- `run` is deliberately NOT in the key-presence trigger above.
        if jsonb_typeof(p_record -> 'run') is distinct from 'number' or (p_record ->> 'run')::numeric < 0
           or (p_record ->> 'run')::numeric <> trunc((p_record ->> 'run')::numeric)
           or jsonb_typeof(p_record -> 'controller') is distinct from 'string' or p_record ->> 'controller' = ''
           or jsonb_typeof(p_record -> 'source') is distinct from 'string'
           or jsonb_typeof(p_record -> 'missions') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'missions') m
                       where jsonb_typeof(m) is distinct from 'number' or (m #>> '{}')::numeric <> trunc((m #>> '{}')::numeric))
           or jsonb_typeof(p_record -> 'left_out') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'left_out') l
                       where jsonb_typeof(l) is distinct from 'string')
           or jsonb_typeof(p_record -> 'current') is distinct from 'object'
           or coalesce(jsonb_typeof(p_record -> 'prev'), 'absent') not in ('object', 'null')
           or exists (select 1 from (values (p_record -> 'current'), (p_record -> 'prev')) t(tree)
                       where jsonb_typeof(tree) = 'object' and (exists (select 1 from jsonb_object_keys(tree) k
                                       where k not in ('commit', 'live', 'held', 'category', 'error', 'held_error'))
                              or coalesce(jsonb_typeof(tree -> 'category'), 'absent') not in ('string', 'null', 'absent')
                              or coalesce(jsonb_typeof(tree -> 'error'), 'absent') not in ('string', 'null', 'absent')
                              or coalesce(jsonb_typeof(tree -> 'held_error'), 'absent') not in ('string', 'null', 'absent')
                              or length(tree ->> 'error') > 1000 or length(tree ->> 'held_error') > 1000
                              or coalesce(jsonb_typeof(tree -> 'held'), 'null') not in ('object', 'null')
                              or (jsonb_typeof(tree -> 'held') = 'object'
                                  and (exists (select 1 from jsonb_object_keys(tree -> 'held') k
                                                where k not in ('commit', 'lag_commits', 'lag_hours',
                                                                'ok', 'files', 'differing', 'counts'))
                                       or jsonb_typeof(tree -> 'held' -> 'commit') is distinct from 'string'
                                       or jsonb_typeof(tree -> 'held' -> 'ok') is distinct from 'boolean'
                                       or exists (select 1 from unnest(array['lag_commits', 'lag_hours', 'files']) f
                                                   where jsonb_typeof(tree -> 'held' -> f) is distinct from 'number'
                                                      or (tree -> 'held' ->> f)::numeric < 0 or (tree -> 'held' ->> f)::numeric
                                                         <> trunc((tree -> 'held' ->> f)::numeric))
                                       or jsonb_typeof(tree -> 'held' -> 'differing') is distinct from 'array'
                                       or jsonb_array_length(tree -> 'held' -> 'differing') > 20
                                       or exists (select 1 from jsonb_array_elements(tree -> 'held' -> 'differing') d
                                                   where jsonb_typeof(d) is distinct from 'string')
                                       or coalesce(jsonb_typeof(tree -> 'held' -> 'counts'), 'absent')
                                            not in ('object', 'absent') or (jsonb_typeof(tree -> 'held' -> 'counts') = 'object'
                                           and (exists (select 1 from jsonb_object_keys(tree -> 'held' -> 'counts') k
                                                         where k not in ('live_only', 'archive_only',
                                                                         'changed_bytes', 'mode_or_symlink'))
                                                or exists (select 1 from unnest(array['live_only', 'archive_only',
                                                                                                    'changed_bytes',
                                                                                                    'mode_or_symlink']) f
                                                            where jsonb_typeof(tree -> 'held' -> 'counts' -> f)
                                                                  is distinct from 'number'
                                                               or (tree -> 'held' -> 'counts' ->> f)::numeric < 0
                                                               or (tree -> 'held' -> 'counts' ->> f)::numeric
                                                                  <> trunc((tree -> 'held' -> 'counts' ->> f)::numeric))))))
                              or jsonb_typeof(tree -> 'commit') is distinct from 'string'
                              or jsonb_typeof(tree -> 'live') is distinct from 'object'
                              or exists (select 1 from jsonb_object_keys(tree -> 'live') k
                                          where k not in ('ok', 'files', 'differing', 'counts'))
                              or jsonb_typeof(tree -> 'live' -> 'ok') is distinct from 'boolean'
                              or jsonb_typeof(tree -> 'live' -> 'files') is distinct from 'number'
                              or (tree -> 'live' ->> 'files')::numeric < 0 or (tree -> 'live' ->> 'files')::numeric
                                 <> trunc((tree -> 'live' ->> 'files')::numeric)
                              or jsonb_typeof(tree -> 'live' -> 'differing') is distinct from 'array'
                              or jsonb_array_length(tree -> 'live' -> 'differing') > 20
                              or exists (select 1 from jsonb_array_elements(tree -> 'live' -> 'differing') d
                                          where jsonb_typeof(d) is distinct from 'string')
                              or coalesce(jsonb_typeof(tree -> 'live' -> 'counts'), 'absent') not in ('object', 'absent')
                              or (jsonb_typeof(tree -> 'live' -> 'counts') = 'object'
                                  and (exists (select 1 from jsonb_object_keys(tree -> 'live' -> 'counts') k
                                                where k not in ('live_only', 'archive_only',
                                                                'changed_bytes', 'mode_or_symlink'))
                                       or exists (select 1 from unnest(array['live_only', 'archive_only', 'changed_bytes',
                                                                                           'mode_or_symlink']) f
                                                   where jsonb_typeof(tree -> 'live' -> 'counts' -> f) is distinct from 'number'
                                                      or (tree -> 'live' -> 'counts' ->> f)::numeric < 0
                                                      or (tree -> 'live' -> 'counts' ->> f)::numeric
                                                         <> trunc((tree -> 'live' -> 'counts' ->> f)::numeric)))))) then
            raise exception 'a controllers drill record is {run: a whole number, controller: a name, source: a string, missions: mission ids, left_out: strings, failure_category (optional): a short string, current: {commit: a string, category/error/held_error (optional): strings or null, live: {ok: boolean, files: a whole number, differing: at most 20 strings, counts (optional): {live_only, archive_only, changed_bytes, mode_or_symlink} whole numbers}, held (optional): null or {commit: a string, ok: boolean, lag_commits, lag_hours and files whole numbers, differing: at most 20 strings, counts: the same four facets}}, prev: the same or null}';
        end if;
    end if;
    if p_record ->> 'type' in ('backup.drilled.transcripts', 'backup.drilled.missions',
                               'backup.drilled.controllers', 'backup.drilled.sync') then
        if jsonb_typeof(p_record -> 'ok') is distinct from 'boolean'
           or jsonb_typeof(p_record -> 'reason') is distinct from 'string' or length(p_record ->> 'reason') > 500
           or (p_record ->> 'ok')::boolean is distinct from (p_record ->> 'reason' = '')
           or jsonb_typeof(p_record -> 'bundle') is distinct from 'string'
           or exists (select 1 from unnest(array['bundle_event_id', 'mismatches', 'duration_ms']) f
                       where jsonb_typeof(p_record -> f) is distinct from 'number' or (p_record ->> f)::numeric < 0
                          or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)) then
            raise exception 'a drill record is {ok: boolean, true exactly when reason is empty, reason: at most 500 characters, bundle: a string, bundle_event_id, mismatches and duration_ms whole numbers}';
        end if;
    end if;
    return spawn_control_record(p_record);
end $$;

-- How a deploy ended (#54).
create or replace function spawn_deploy_record(p_record jsonb) returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record deploys', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is distinct from 'deploy.finished' then
        raise exception 'not a deploy record: %', p_record ->> 'type';
    end if;
    if exists (select 1 from jsonb_object_keys(p_record) k
                where k not in ('type', 'ok', 'head', 'by', 'reason')) then
        raise exception 'a deploy record has type, ok, head, by and reason, and nothing else';
    end if;
    if jsonb_typeof(p_record -> 'ok') is distinct from 'boolean' or coalesce(p_record ->> 'head', '') !~ '^[0-9a-f]{40}$'
       or coalesce(p_record ->> 'by', '') not in ('landing', 'owner')
       or jsonb_typeof(p_record -> 'reason') is distinct from 'string' or length(p_record ->> 'reason') > 500 then
        raise exception 'a deploy record is {ok: boolean, head: a commit, by: landing|owner, '
                        'reason: at most 500 characters}';
    end if;
    return spawn_control_record(p_record);
end $$;

-- An objective's verification after its landing (objective 133).
create or replace function spawn_verification_record(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_mission bigint;
    v_objective integer;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(case when jsonb_typeof(p_record -> 'mission') = 'number'
                      and (p_record ->> 'mission') ~ '^[0-9]{1,9}$' then (p_record ->> 'mission')::bigint end));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record verifications', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is distinct from 'objective.verified' then
        raise exception 'not a verification record: %', p_record ->> 'type';
    end if;
    if exists (select 1 from jsonb_object_keys(p_record) k
                where k not in ('type', 'mission', 'objective', 'by', 'how', 'result'))
       or exists (select 1 from unnest(array['mission', 'objective', 'by', 'how', 'result']) f
                   where not p_record ? f) then
        raise exception 'a verification record has type, mission, objective, by, how and result, and nothing else';
    end if;
    if exists (select 1 from unnest(array['mission', 'objective']) f
                where case when jsonb_typeof(p_record -> f) = 'number' then (p_record ->> f)::numeric < 1
                                or (p_record ->> f)::numeric > 2147483647
                                or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)
                           else true end) then
        raise exception 'a verification record''s mission and objective are whole numbers from 1';
    end if;
    if jsonb_typeof(p_record -> 'by') is distinct from 'string' or char_length(p_record ->> 'by') not between 1 and 80
       or p_record ->> 'by' ~ '^[[:space:]]*$' then
        raise exception 'a verification record''s by is 1 to 80 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'how') is distinct from 'string' or char_length(p_record ->> 'how') not between 1 and 500
       or p_record ->> 'how' ~ '^[[:space:]]*$' then
        raise exception 'a verification record''s how is 1 to 500 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'result') is distinct from 'string' or p_record ->> 'result' not in ('pass', 'fail') then
        raise exception 'a verification record''s result is pass or fail';
    end if;
    v_mission := (p_record ->> 'mission')::numeric::bigint;
    v_objective := (p_record ->> 'objective')::numeric::integer;
    if not exists (
        select 1
          from mission_tasks t
          join spawn_events e on e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
           and e.kind -> 'detail' -> 'record' -> 'id' = to_jsonb(t.id)
         where t.mission_id = v_mission and t.objective = v_objective) then
        raise exception 'objective %/% never landed', v_mission, v_objective;
    end if;
    return spawn_control_record(p_record);
end $$;

-- An objective retired by hand (objective 210, GitHub #65).
create or replace function spawn_objective_retire(p_record jsonb) returns bigint language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_mission bigint;
    v_objective integer;
    v_kind text;
    v_scenario text;
    v_seen bigint;
    v_gates jsonb := '[]'::jsonb;
    v_part jsonb;
    v_pass bigint;
    v_red record;
begin
    if v_caller is null then
        raise exception '% may not retire objectives', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is distinct from 'objective.retired' then
        raise exception 'not a retirement record: %', p_record ->> 'type';
    end if;
    if exists (select 1 from jsonb_object_keys(p_record) k
                where k not in ('type', 'id', 'objective', 'kind', 'by', 'reason'))
       or exists (select 1 from unnest(array['id', 'objective', 'kind', 'by', 'reason']) f
                   where not p_record ? f) then
        raise exception 'a retirement record has type, id, objective, kind, by and reason, and nothing else';
    end if;
    if exists (select 1 from unnest(array['id', 'objective']) f
                where case when jsonb_typeof(p_record -> f) = 'number' then (p_record ->> f)::numeric < 1
                                or (p_record ->> f)::numeric > 2147483647
                                or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)
                           else true end) then
        raise exception 'a retirement record''s mission and objective are whole numbers from 1';
    end if;
    if jsonb_typeof(p_record -> 'kind') is distinct from 'string'
       or p_record ->> 'kind' not in ('on-main', 'renumbered', 'obsolete') then
        raise exception 'a retirement record''s kind is on-main, renumbered or obsolete, not %',
            coalesce(p_record ->> 'kind', 'null');
    end if;
    if jsonb_typeof(p_record -> 'by') is distinct from 'string' or char_length(p_record ->> 'by') not between 1 and 80
       or p_record ->> 'by' ~ '^[[:space:]]*$' then
        raise exception 'a retirement record''s by is 1 to 80 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'reason') is distinct from 'string' or char_length(p_record ->> 'reason') not between 1 and 500
       or p_record ->> 'reason' ~ '^[[:space:]]*$' then
        raise exception 'a retirement record''s reason is 1 to 500 characters, not blank';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    v_mission := (p_record ->> 'id')::numeric::bigint;
    v_objective := (p_record ->> 'objective')::numeric::integer;
    v_kind := p_record ->> 'kind';
    -- At least three digits: lpad alone would cut 1234 to 123.
    v_scenario := lpad(v_objective::text, greatest(3, char_length(v_objective::text)), '0') || '.sh';
    -- on-main, before the lock: the mission's gates that may show it, up to v_seen.
    if v_kind = 'on-main' then
        select coalesce(max(session_seq), 0) into v_seen
          from spawn_events where session_id = 'session_control';
        select coalesce(jsonb_agg(jsonb_build_object('seq', e.session_seq, 'task', t.id, 'base', r ->> 'base',
                   'pass', r ->> 'verdict' = 'accepted' and (coalesce(r -> 'passed' ? v_scenario, false)
                                or coalesce(r -> 'reused' ? v_scenario, false)),
                   'red', coalesce(r -> 'main_red_scenarios' ? v_scenario, false))), '[]'::jsonb) into v_part
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
          join mission_tasks t on to_jsonb(t.id) = r -> 'id' and t.mission_id = v_mission
         where e.session_id = 'session_control' and e.event_name = 'control.recorded' and r ->> 'type' = 'task.gated'
           and e.session_seq > 0 and e.session_seq <= v_seen and ((r ->> 'verdict' = 'accepted'
                 and (coalesce(r -> 'passed' ? v_scenario, false) or coalesce(r -> 'reused' ? v_scenario, false)))
                or coalesce(r -> 'main_red_scenarios' ? v_scenario, false));
        v_gates := v_part;
    end if;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_mission));
    if not exists (select 1 from mission_missions where id = v_mission) then
        raise exception 'mission % does not exist', v_mission;
    end if;
    if not exists (select 1 from mission_missions
                    where id = v_mission and jsonb_typeof(objectives -> 'backlog') = 'string') then
        raise exception 'mission % has no backlog: it is no objective mission', v_mission;
    end if;
    if exists (select 1 from mission_tasks
                where mission_id = v_mission and objective = v_objective
                  and state in ('assigned', 'delivered', 'revise', 'reported', 'accepted', 'landing')) then
        raise exception 'objective %/% has a task in flight', v_mission, v_objective;
    end if;
    if exists (select 1 from mission_tasks
                where mission_id = v_mission and objective = v_objective and state = 'landed') then
        raise exception 'objective %/% is closed: a task of it landed', v_mission, v_objective;
    end if;
    if exists (select 1 from spawn_events e
                where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                  and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
                  and e.kind -> 'detail' -> 'record' ->> 'id' = v_mission::text
                  and e.kind -> 'detail' -> 'record' ->> 'objective' = v_objective::text) then
        raise exception 'objective %/% is closed: solved on the base', v_mission, v_objective;
    end if;
    if exists (select 1 from mission_retired_objectives
                where mission_id = v_mission and objective = v_objective) then
        raise exception 'objective %/% is closed: already retired', v_mission, v_objective;
    end if;
    if v_kind = 'on-main' then
        -- Under the lock: the control events after v_seen, and the tasks' states now.
        select coalesce(jsonb_agg(jsonb_build_object('seq', e.session_seq, 'task', t.id, 'base', r ->> 'base',
                   'pass', r ->> 'verdict' = 'accepted' and (coalesce(r -> 'passed' ? v_scenario, false)
                                or coalesce(r -> 'reused' ? v_scenario, false)),
                   'red', coalesce(r -> 'main_red_scenarios' ? v_scenario, false))), '[]'::jsonb) into v_part
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
          join mission_tasks t on to_jsonb(t.id) = r -> 'id' and t.mission_id = v_mission
         where e.session_id = 'session_control' and e.event_name = 'control.recorded' and r ->> 'type' = 'task.gated'
           and e.session_seq > v_seen and ((r ->> 'verdict' = 'accepted' and (coalesce(r -> 'passed' ? v_scenario, false)
                      or coalesce(r -> 'reused' ? v_scenario, false)))
                or coalesce(r -> 'main_red_scenarios' ? v_scenario, false));
        v_gates := v_gates || v_part;
        select max((g ->> 'seq')::bigint) into v_pass
          from jsonb_array_elements(v_gates) g
          join mission_tasks t on t.id = (g ->> 'task')::bigint
         where (g ->> 'pass')::boolean and t.state = 'landed';
        if v_pass is null then
            raise exception 'objective %/% is not shown on main: no accepted gate of a landed task of mission % lists % as passed (a landing''s title is not a gate record); run its scenario through a gate, or retire it as renumbered or obsolete',
                v_mission, v_objective, v_mission, v_scenario;
        end if;
        select (g ->> 'task')::bigint as task, g ->> 'base' as base into v_red
          from jsonb_array_elements(v_gates) g
         where (g ->> 'red')::boolean and (g ->> 'seq')::bigint > v_pass order by (g ->> 'seq')::bigint limit 1;
        if found then
            raise exception 'objective %/% is not shown on main: % is red on main since task #%''s gate (%); run its scenario through a gate, or retire it as renumbered or obsolete',
                v_mission, v_objective, v_scenario, v_red.task, coalesce(v_red.base, 'no base');
        end if;
    end if;
    return spawn_control_record(jsonb_build_object('type', 'objective.retired', 'id', v_mission, 'objective', v_objective,
        'kind', v_kind, 'by', p_record ->> 'by', 'reason', p_record ->> 'reason', 'caller', v_caller));
end $$;

-- A task's stages, oldest first: `[{stage, verdict?, at_ms, took_ms?}]`.
create or replace function spawn_task_stages(p_task bigint) returns jsonb language sql stable security definer as $$
    -- Compact fold, not detoasted full task.* JSONB; strip nulls on the base BEFORE `|| binding` so an explicit null in a binding key survives.
    select coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
               'stage', substr(s.event_type, 6), 'verdict', s.verdict, 'at_ms', s.recorded_at_ms,
               'took_ms', s.recorded_at_ms - s.previous_ms)) || s.binding order by s.session_seq), '[]'::jsonb)
      from (select event_type, verdict, binding, recorded_at_ms, session_seq,
                   lag(recorded_at_ms) over (order by session_seq) as previous_ms
              from mission_task_stage_facts where task_id = p_task) s
$$;

-- A database from before the control stream has rows and no records. Each row becomes one `legacy.imported` record, once.
do $$
declare
    v_row record;
begin
    -- The schema migration lock already excludes writers. Empty schemas
    -- need no repair and must not queue on another schema's control locks.
    if not exists (select 1 from mission_missions union all select 1 from mission_residents) then
        return;
    end if;
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    if exists (select 1 from spawn_events where session_id = 'session_control') then
        return;
    end if;
    create temporary table spawn_legacy_rows on commit drop as
        select 1 as part, 'mission_missions' as name, to_jsonb(m) as row, lpad(m.id::text, 20, '0') as ord
          from mission_missions m
        union all
        select 2, 'mission_residents', to_jsonb(r), lpad(r.created_at_ms::text, 20, '0') || r.name
          from mission_residents r
        union all
        select 3, 'mission_tasks', to_jsonb(t), lpad(t.id::text, 20, '0')
          from mission_tasks t;
    delete from mission_tasks;
    delete from mission_residents;
    delete from mission_missions;
    for v_row in
        select name, row from spawn_legacy_rows order by part, ord
    loop
        perform spawn_control_record(jsonb_build_object('type', 'legacy.imported', 'table', v_row.name, 'row', v_row.row));
    end loop;
end
$$;


-- Closes and retirements from before the closure rule left work open that the rule drops.
do $$
declare
    v_task bigint;
begin
    if not exists (select 1 from mission_tasks) then return; end if;
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    for v_task in
        select k.id from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          left join mission_residents r on r.agent_id = k.agent_id
         where not spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state) order by k.id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task, 'by', 'spawn-migrate'));
    end loop;
end
$$;

-- Closes and retirements from before their writers recorded what they cancelled (spawn_task_record_cancelled) left tasks the fold.
do $$
declare
    v_task bigint;
begin
    if not exists (select 1 from mission_tasks) then return; end if;
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    for v_task in
        select k.id
          from mission_tasks k
          join (select distinct on (r.record ->> 'id') r.record ->> 'id' as id, r.record ->> 'type' as type
                  from spawn_events e
                 cross join lateral (select e.kind -> 'detail' -> 'record' as record) r
                 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                   and r.record ->> 'type' like 'task.%'
                 order by r.record ->> 'id', e.session_seq desc) last on last.id = k.id::text
         where k.state = 'cancelled' and last.type not in ('task.cancelled', 'task.aborted', 'task.over_budget') order by k.id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task, 'by', 'spawn-migrate'));
    end loop;
end
$$;

-- Fold the sessions the projection is missing or behind on.
select spawn_session_fold(f.session_id)
from (select e.session_id, max(e.session_seq) as last_seq
      from spawn_events e
     where e.session_id <> 'session_control' group by e.session_id) f
left join spawn_session_state p on p.session_id = f.session_id
where p.last_session_seq is distinct from f.last_seq order by hashtext(f.session_id), f.session_id;

-- Experience (objective 043.

-- A JSON number, or a number written as text, as a bigint; null otherwise.
create or replace function spawn_experience_int(p_value jsonb) returns bigint language sql immutable parallel safe as $$
    select case
             when jsonb_typeof(p_value) = 'number' and (p_value #>> '{}') ~ '^-?[0-9]{1,18}$' then (p_value #>> '{}')::bigint
             when jsonb_typeof(p_value) = 'string' and btrim(p_value #>> '{}') ~ '^-?[0-9]{1,18}$'
               then btrim(p_value #>> '{}')::bigint
           end $$;

-- The control records by the ids the experience views look them up by, each lookup "the first or latest record of this task (mission).
create index if not exists spawn_events_control_record_int_id
    on spawn_events (spawn_experience_int(kind -> 'detail' -> 'record' -> 'id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';
create index if not exists spawn_events_control_task_terminal
    on spawn_events (spawn_experience_int(kind -> 'detail' -> 'record' -> 'id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and ((kind -> 'detail' -> 'record' ->> 'type') in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget')
           or ((kind -> 'detail' -> 'record' ->> 'type') = 'task.reviewed'
               and lower(kind -> 'detail' -> 'record' ->> 'accepted') in ('true', 't')));
create index if not exists spawn_events_control_record_row_id
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'id')), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';
create index if not exists spawn_events_control_recorded_seq
    on spawn_events (session_seq, id)
    where session_id = 'session_control' and event_name = 'control.recorded';

-- The control records, in stream order.
create or replace view spawn_experience_records as
select e.session_seq as seq, e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' ->> 'type' as type,
       e.kind -> 'detail' -> 'record' as record
from spawn_events e
where e.session_id = 'session_control' and e.event_name = 'control.recorded';

-- Each record that sets a mission's settings.
create or replace view spawn_experience_settings as
select r.seq, spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as mission_id,
       case when r.type = 'mission.added' then false
            else coalesce(jsonb_typeof(coalesce(r.record -> 'gate', r.record -> 'row' -> 'gate')), 'null')
                 <> 'null' end as gated, case when r.type = 'mission.added' then true
            else case when jsonb_typeof(coalesce(r.record -> 'accept', r.record -> 'row' -> 'accept')) = 'string'
                      then coalesce(r.record -> 'accept', r.record -> 'row' -> 'accept') #>> '{}' = 'review'
                      else true end end as review
from spawn_experience_records r
where r.type in ('mission.added', 'mission.configured')
   or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_missions');

-- Every assignment of a task (a `task.assigned`, or a legacy task row at its row's creation), with the next assignment of the same task.
create or replace view spawn_experience_assignments as
select a.*, lead(a.seq) over (partition by a.task_id order by a.seq) as next_seq
from (
    select r.seq, r.type, spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
           spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) as mission_id,
           case when r.type = 'task.assigned' then r.at_ms
                else coalesce(spawn_experience_int(r.record -> 'row' -> 'created_at_ms'), r.at_ms)
           end as assigned_at_ms, coalesce(r.record ->> 'created_by', r.record -> 'row' ->> 'created_by') as created_by,
           spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective')) as objective,
           coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') as brief, r.record
      from spawn_experience_records r
     where r.type = 'task.assigned' or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks')) a
where a.task_id is not null and a.mission_id is not null;

-- Each assignment's interval.
create or replace view spawn_task_spans as
select a.task_id, a.mission_id, a.seq as assigned_seq, a.assigned_at_ms, coalesce(c.at_ms, l.closed_at_ms) as closed_at_ms,
       c.seq as closed_seq, c.outcome, c.by, a.created_by, a.objective, a.brief
from spawn_experience_assignments a
left join lateral (
    select case when a.type = 'legacy.imported' and (a.record -> 'row' ->> 'state' in ('cancelled', 'landed')
                          or (a.record -> 'row' ->> 'state' = 'accepted'
                              and not coalesce((select s.gated from spawn_experience_settings s
                                                 where s.mission_id = a.mission_id and s.seq < a.seq
                                                 order by s.seq desc limit 1), false)))
                then coalesce(spawn_experience_int(a.record -> 'row' -> 'updated_at_ms'),
                              (select r.at_ms from spawn_experience_records r where r.seq = a.seq))
           end as closed_at_ms) l on true
left join lateral (
    select r.seq, r.at_ms, case r.type when 'task.landed' then 'landed'
                       when 'task.reviewed' then 'accepted'
                       when 'task.cancelled' then 'cancelled'
                       when 'task.aborted' then 'aborted'
                       when 'task.over_budget' then 'over_budget' end as outcome, r.record ->> 'by' as by
      from spawn_experience_records r
     where l.closed_at_ms is null and r.seq > a.seq and (a.next_seq is null or r.seq < a.next_seq)
       and spawn_experience_int(r.record -> 'id') = a.task_id
       and (r.type in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget') or (r.type = 'task.reviewed'
                and lower(r.record ->> 'accepted') in ('true', 't')
                and not coalesce((select s.gated from spawn_experience_settings s
                                   where s.mission_id = a.mission_id and s.seq < r.seq order by s.seq desc limit 1), false)))
     order by r.seq limit 1) c on true;

-- Each mission's open span.
create or replace view spawn_mission_spans as
select m.mission_id, m.text, m.opened_at_ms, m.closed_at_ms
from (
    select spawn_experience_int(r.record -> 'id') as mission_id, r.record ->> 'text' as text, r.at_ms as opened_at_ms,
           (select c.at_ms from spawn_experience_records c
             where c.type = 'mission.closed' and c.seq > r.seq
               and spawn_experience_int(c.record -> 'id') = spawn_experience_int(r.record -> 'id')
             order by c.seq limit 1) as closed_at_ms
      from spawn_experience_records r
     where r.type = 'mission.added'
    union all
    select spawn_experience_int(r.record -> 'row' -> 'id'), r.record -> 'row' ->> 'text',
           coalesce(spawn_experience_int(r.record -> 'row' -> 'created_at_ms'), r.at_ms),
           case when coalesce(r.record -> 'row' ->> 'state', 'open') not in ('open', 'active')
                then coalesce(spawn_experience_int(r.record -> 'row' -> 'updated_at_ms'), r.at_ms) end
      from spawn_experience_records r
     where r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_missions') m
where m.mission_id is not null;

-- A person's intents (objective 049.
create or replace view spawn_human_intents as
with person as (
    select c.id, c.principal, c.agent_id, c.session_id, c.action, c.created_at_ms, c.finished_at_ms, c.succeeded,
           lag(c.succeeded) over k as prev_succeeded, lag(c.finished_at_ms) over k as prev_finished_at_ms
      from spawn_commands c
     where c.principal in ('human', 'spawn') window k as (partition by c.principal, c.session_id, c.action order by c.id)
), marked as (
    select p.*, not coalesce(p.prev_succeeded is false and p.prev_finished_at_ms <= p.created_at_ms
                        and p.created_at_ms - p.prev_finished_at_ms <= 3600000, false) as starts
      from person p), chained as (
    select m.*, sum(case when m.starts then 1 else 0 end)
               over (partition by m.principal, m.session_id, m.action order by m.id) as chain
      from marked m), intents as (
    select min(c.created_at_ms) as at_ms, min(c.id) as intent, c.principal,
           (array_agg(c.agent_id order by c.id))[1] as agent_id, c.session_id, array_agg(c.id order by c.id) as commands,
           count(*) as attempts, (array_agg(c.finished_at_ms order by c.id desc))[1] as last_finished_at_ms,
           (array_agg(c.succeeded order by c.id desc))[1] as last_succeeded,
           array_agg(c.created_at_ms order by c.id) as created_at_ms,
           array_agg(c.finished_at_ms order by c.id) as finished_at_ms, array_agg(c.succeeded order by c.id) as succeeded,
           (array_agg(c.action order by c.id))[1] as action
      from chained c group by c.principal, c.session_id, c.action, c.chain)
select i.at_ms, i.intent, i.principal, i.agent_id, i.session_id, i.commands, i.attempts,
       case when i.last_finished_at_ms is null then 'pending'
            when i.last_succeeded then 'taken'
            else 'failed' end as outcome, i.created_at_ms, i.finished_at_ms, i.succeeded, i.action
from intents i;

-- Every decision: each judgement at its time (tier `rules` when the rules judged, else `model`), each command at its creation, by its.
create or replace view spawn_decisions as
select j.recorded_at_ms as at_ms, case when j.observation ->> 'judge' = 'rules' then 'rules' else 'model' end as tier,
       j.session_id, j.agent_id, coalesce(j.observation ->> 'judge', 'model') as source
from agent_judgements j
union all
select c.created_at_ms, case c.principal when 'spawn-dispatch' then 'dispatcher'
                        when 'spawn_supervisor' then 'supervisor'
                        when 'spawn-liveness' then 'liveness'
                        else c.principal end, c.session_id, c.agent_id, c.principal
from spawn_commands c
where c.principal not in ('human', 'spawn')
union all
select i.at_ms, 'human', i.session_id, i.agent_id, i.principal
from spawn_human_intents i;

-- The assignment records (a `task.assigned`, a legacy task row) by mission and objective, and by mission and brief.
create index if not exists spawn_events_control_assignment_objective
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'mission_id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'mission_id')),
                     spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'objective',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'objective')), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
           or (kind -> 'detail' -> 'record' ->> 'type' = 'legacy.imported'
               and kind -> 'detail' -> 'record' ->> 'table' = 'mission_tasks'));
create index if not exists spawn_events_control_assignment_brief
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'mission_id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'mission_id')),
                     md5(coalesce(kind -> 'detail' -> 'record' ->> 'brief', kind -> 'detail' -> 'record' -> 'row' ->> 'brief')),
                     session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
           or (kind -> 'detail' -> 'record' ->> 'type' = 'legacy.imported'
               and kind -> 'detail' -> 'record' ->> 'table' = 'mission_tasks'));

-- The control records of a type, by time.
create index if not exists spawn_events_control_record_type
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'type'), recorded_at_ms, id)
    where session_id = 'session_control' and event_name = 'control.recorded';

-- Every intervention, exactly the scorecard's (docs/design.md §15, autonomy (a)-(d)).
create or replace view spawn_interventions as
select i.at_ms, 'command'::text as kind, null::bigint as mission_id,
       null::bigint as task_id, i.intent as command_id, null::bigint as cancelled_task_id
from spawn_human_intents i
union all
select r.at_ms, case r.type when 'mission.paused' then 'pause' else 'resume' end,
       spawn_experience_int(r.record -> 'id'), null, null, null
from spawn_experience_records r
where r.type in ('mission.resumed', 'mission.paused', 'mission.unpaused') and spawn_experience_int(r.record -> 'id') is not null
  and (r.type <> 'mission.resumed' or r.record ->> 'by' in ('human', 'owner'))
union all
select r.at_ms, 'owner_task', a.mission_id, a.task_id, null, null
  from spawn_experience_records r
 cross join lateral (
       select spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) as mission_id) a
 where r.type = 'task.assigned' and a.task_id is not null and a.mission_id is not null
   and coalesce(r.record ->> 'created_by', r.record -> 'row' ->> 'created_by') = 'human'
   and coalesce((select s.review from spawn_experience_settings s
                  where s.mission_id = a.mission_id and s.seq < r.seq order by s.seq desc limit 1), true)
union all
select w.at_ms, 'cancel_reassign', n.mission_id, n.task_id, null, p.task_id
  from spawn_experience_records w
 cross join lateral (
       select w.seq, spawn_experience_int(coalesce(w.record -> 'id', w.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(w.record -> 'mission_id', w.record -> 'row' -> 'mission_id')) as mission_id,
              spawn_experience_int(coalesce(w.record -> 'objective', w.record -> 'row' -> 'objective')) as objective,
              coalesce(w.record ->> 'brief', w.record -> 'row' ->> 'brief') as brief) n
 cross join lateral (
       -- The earlier assignments of n's work in its mission: of its objective, or (one without an objective) of its brief.
       select r.seq, r.type, r.record, spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective')) as objective,
              coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') as brief
         from spawn_experience_records r
        where (r.type = 'task.assigned' or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks'))
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) = n.mission_id
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective')) = n.objective
          and r.seq < n.seq
       union all
       select r.seq, r.type, r.record, spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')),
              null::bigint, coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')
         from spawn_experience_records r
        where (r.type = 'task.assigned' or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks'))
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) = n.mission_id
          and md5(coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')) = md5(n.brief)
          and coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') = n.brief
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective')) is null
          and r.seq < n.seq) p
 -- Its span, as spawn_task_spans closes it: up to the task's next assignment; a legacy row its row closed has no closing record.
 left join lateral (
       select r.seq as next_seq
         from spawn_experience_records r
        where spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) = p.task_id and r.seq > p.seq
          and r.type in ('task.assigned', 'legacy.imported')
          and (r.type = 'task.assigned' or r.record ->> 'table' = 'mission_tasks')
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) is not null
        order by r.seq limit 1) x on true
 cross join lateral (
       select r.seq, r.type, r.record
         from spawn_experience_records r
        where r.seq > p.seq and (x.next_seq is null or r.seq < x.next_seq)
          and spawn_experience_int(r.record -> 'id') = p.task_id
          and (r.type in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget') or (r.type = 'task.reviewed'
                   and lower(r.record ->> 'accepted') in ('true', 't')
                   and not coalesce((select s.gated from spawn_experience_settings s
                                      where s.mission_id = n.mission_id and s.seq < r.seq order by s.seq desc limit 1), false)))
        order by r.seq limit 1) c
 where w.type = 'task.assigned' and n.task_id is not null and n.mission_id is not null and p.task_id is not null
   and not (p.type = 'legacy.imported' and (p.record -> 'row' ->> 'state' in ('cancelled', 'landed')
                 or (p.record -> 'row' ->> 'state' = 'accepted'
                     and not coalesce((select s.gated from spawn_experience_settings s
                                        where s.mission_id = n.mission_id and s.seq < p.seq
                                        order by s.seq desc limit 1), false)))) and c.type = 'task.cancelled' and c.seq < n.seq
   and (jsonb_typeof(c.record -> 'by') is distinct from 'string' or c.record ->> 'by' = 'human')
   -- No assignment of the cancelled task's work came between.
   and (p.objective is null or not exists (
       select 1 from spawn_experience_records r
        where r.type = 'task.assigned' and r.seq > c.seq and r.seq < n.seq
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) = n.mission_id
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective')) = p.objective
          and spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) is not null))
   and (p.objective is not null or not exists (
       select 1 from spawn_experience_records r
        where r.type = 'task.assigned' and r.seq > c.seq and r.seq < n.seq
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id')) = n.mission_id
          and md5(coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')) = md5(p.brief)
          and coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') = p.brief
          and spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) is not null));

-- Each task's closing record.
create or replace view spawn_outcomes as
select t.closed_at_ms as at_ms, t.outcome, t.task_id, t.mission_id, t.by
from spawn_task_spans t
where t.outcome is not null;

-- Every escalation: each distinct tag of the dispatcher's inputs into the supervisor (`Escalation::tag`, `<session> <id>`.
create or replace view spawn_escalations as
select distinct on (g.tag) c.created_at_ms as at_ms, g.tag, c.id as command_id
from spawn_commands c
cross join lateral jsonb_array_elements_text(case when jsonb_typeof(c.action -> 'tags') = 'array' then c.action -> 'tags'
         else '[]'::jsonb end) g(tag)
where c.principal = 'spawn-dispatch' and c.session_id = 'session_supervisor'
  and c.action ->> 'type' = 'input' and g.tag like '% %' and g.tag not like 'charter %' and g.tag not like 'context %'
order by g.tag, c.id;
revoke all on mission_missions, mission_residents, mission_tasks, mission_task_stage_facts, mission_source_holds,
               mission_source_reds, mission_source_red_probes, spawn_alerts, mission_retired_objectives,
               grading_presets, coord_contracts, coord_chain_bundles, coord_splits, coord_leases, coord_decisions from public;
-- Every mission function: search_path pinned, closed to public.

-- The supervisor commands residents too (stop, steer).
insert into spawn_grants (principal, agent_id, scope) values ('spawn_supervisor', 'agent_resident_*', 'all')
on conflict (principal, agent_id) do nothing;

-- A mission's registry, coverage and sync task at main (feature_sync.rs).
create table if not exists mission_feature_maps (
    mission_id    bigint primary key,
    head_commit   text   not null,
    registry_path text   not null,
    registry      text,
    counts        jsonb,
    sync_commit   text,
    sync_task     bigint,
    sync_attempts integer not null default 0,
    updated_at_ms bigint  not null,
    backlog       jsonb);
-- A relative backlog's files at head_commit ({path, files.
alter table mission_feature_maps add column if not exists backlog jsonb;

-- A gate's signed baseline of a mission's registry checks (feature_verify.rs).
create table if not exists mission_feature_attestations (
    mission_id bigint not null,
    commit     text   not null,
    statement  text   not null,
    signature  text   not null,
    at_ms      bigint not null,
    signer     text   not null default '',
    primary key (mission_id, commit, signer));
alter table mission_feature_attestations add column if not exists signer text not null default '';
do $$
begin
    if exists (
        select 1
          from pg_constraint c
         where c.conrelid = 'mission_feature_attestations'::regclass
           and c.contype = 'p'
           and array_length(c.conkey, 1) = 2
    ) then
        alter table mission_feature_attestations drop constraint mission_feature_attestations_pkey;
        alter table mission_feature_attestations add constraint mission_feature_attestations_pkey
            primary key (mission_id, commit, signer);
    end if;
end $$;

-- `spawn serve` connects with this login.

-- `spawn_append` is now SECURITY DEFINER, so it must not resolve names through the caller's `search_path`.

-- Universal file provenance (PV1).
create table if not exists prov_changes (
    id bigint generated always as identity primary key,
    change_id text collate "C" not null check (char_length(change_id) > 0),
    rev integer not null check (rev >= 1),
    kind text not null check (kind in ('edit', 'derive', 'land', 'revert', 'import')),
    domain text not null check (char_length(domain) > 0),
    agent_id text not null check (char_length(agent_id) > 0),
    execution_id text,
    task_id bigint,
    preset_id text,
    model_label text,
    transcript_ref text,
    attributed text not null default 'host' check (attributed in ('host', 'inferred', 'imported')),
    base text collate "C" not null check (char_length(base) > 0),
    result text collate "C" not null check (char_length(result) > 0),
    boundary text not null check (boundary in ('checkpoint', 'submit', 'land', 'job', 'backfill')),
    at_ms bigint not null,
    unique (change_id, rev));
create index if not exists prov_changes_agent on prov_changes (agent_id, at_ms);
create index if not exists prov_changes_execution on prov_changes (execution_id, at_ms)
    where execution_id is not null;
create index if not exists prov_changes_result on prov_changes (result);

create table if not exists prov_entries (
    change bigint not null references prov_changes (id),
    path text collate "C" not null check (char_length(path) > 0),
    before text collate "C",
    after text collate "C",
    size bigint check (size is null or size >= 0),
    class text not null default 'content' check (class in ('content', 'mechanical', 'generated', 'tree')),
    origin bigint references prov_changes (id),
    primary key (change, path));
-- Which changes produced a content digest, and one path's history.
create index if not exists prov_entries_after on prov_entries (after) where after is not null;
create index if not exists prov_entries_path on prov_entries (path, change);
create index if not exists prov_entries_origin on prov_entries (origin) where origin is not null;

create table if not exists prov_edges (
    id bigint generated always as identity primary key,
    kind text not null check (kind in ('used', 'includes', 'supersedes', 'redacts')),
    src bigint not null references prov_changes (id),
    dst text collate "C" not null,
    detail jsonb not null default '{}'::jsonb check (jsonb_typeof(detail) = 'object'),
    at_ms bigint not null);
create index if not exists prov_edges_dst on prov_edges (dst);
create index if not exists prov_edges_src on prov_edges (src);
revoke all on prov_changes, prov_entries, prov_edges from public;

-- Provenance is never changed: what was recorded stays as recorded.
create or replace function spawn_prov_unchanged() returns trigger language plpgsql as $$
begin
    raise exception 'provenance is append-only: % on % refused', lower(tg_op), tg_table_name using errcode = '42501';
end $$;
revoke execute on function spawn_prov_unchanged() from public;
drop trigger if exists prov_changes_unchanged on prov_changes;
create trigger prov_changes_unchanged before update or delete on prov_changes
    for each row execute function spawn_prov_unchanged();
drop trigger if exists prov_changes_untruncated on prov_changes;
create trigger prov_changes_untruncated before truncate on prov_changes
    for each statement execute function spawn_prov_unchanged();
drop trigger if exists prov_entries_unchanged on prov_entries;
create trigger prov_entries_unchanged before update or delete on prov_entries
    for each row execute function spawn_prov_unchanged();
drop trigger if exists prov_entries_untruncated on prov_entries;
create trigger prov_entries_untruncated before truncate on prov_entries
    for each statement execute function spawn_prov_unchanged();
drop trigger if exists prov_edges_unchanged on prov_edges;
create trigger prov_edges_unchanged before update or delete on prov_edges
    for each row execute function spawn_prov_unchanged();
drop trigger if exists prov_edges_untruncated on prov_edges;
create trigger prov_edges_untruncated before truncate on prov_edges
    for each statement execute function spawn_prov_unchanged();

-- A recorded change as `spawn_prov_record_change` compares it.
create or replace function spawn_prov_canonical(p_id bigint) returns jsonb language sql stable as $$
    select jsonb_build_object('change', (select to_jsonb(c) - 'id' from prov_changes c where c.id = p_id),
        'entries', (select coalesce(jsonb_agg(to_jsonb(n) - 'change' order by n.path), '[]'::jsonb)
                      from prov_entries n where n.change = p_id), 'edges', (select coalesce(jsonb_agg(to_jsonb(e) - 'id' - 'src'
                                            order by e.kind, e.dst, e.at_ms, e.detail::text), '[]'::jsonb)
                    from prov_edges e where e.src = p_id))
$$;

-- Record one change (owner only), atomically.
create or replace function spawn_prov_record_change(p_change jsonb, p_entries jsonb, p_edges jsonb) returns bigint
language plpgsql security definer as $$
declare
    v_change prov_changes;
    v_given jsonb;
    v_edges jsonb;
    v_id bigint;
    v_unknown text;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner records provenance' using errcode = '42501';
    end if;
    if jsonb_typeof(p_change) is distinct from 'object' then
        raise exception 'a provenance change is a JSON object of its columns' using errcode = '22023';
    end if;
    if jsonb_typeof(p_entries) is distinct from 'array'
       or exists (select 1 from jsonb_array_elements(p_entries) n where jsonb_typeof(n) <> 'object') then
        raise exception 'provenance entries are a JSON array of objects' using errcode = '22023';
    end if;
    if p_edges is not null and jsonb_typeof(p_edges) <> 'null' and (jsonb_typeof(p_edges) <> 'array'
            or exists (select 1 from jsonb_array_elements(p_edges) e where jsonb_typeof(e) <> 'object')) then
        raise exception 'provenance edges are null or a JSON array of objects' using errcode = '22023';
    end if;
    select string_agg(k, ', ' order by k) into v_unknown
      from (select k from jsonb_object_keys(p_change) k
             where k not in ('change_id', 'rev', 'kind', 'domain', 'agent_id', 'execution_id',
                             'task_id', 'preset_id', 'model_label', 'transcript_ref',
                             'attributed', 'base', 'result', 'boundary', 'at_ms')
            union
            select k from jsonb_array_elements(p_entries) n, jsonb_object_keys(n) k
             where k not in ('path', 'before', 'after', 'size', 'class', 'origin')
            union
            select k from jsonb_array_elements(case jsonb_typeof(p_edges) when 'array' then p_edges
                                                                         else '[]'::jsonb end) e, jsonb_object_keys(e) k
             where k not in ('kind', 'dst', 'detail', 'at_ms')) u;
    if v_unknown is not null then
        raise exception 'unknown provenance keys: %', v_unknown using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    v_change := jsonb_populate_record(null::prov_changes, p_change);
    v_change.id := null;
    v_change.attributed := coalesce(v_change.attributed, 'host');
    v_given := jsonb_build_object('change', to_jsonb(v_change) - 'id',
        'entries', (select coalesce(jsonb_agg(to_jsonb(n) - 'change' order by n.path), '[]'::jsonb)
                      from (select null::bigint as change, r.path, r.before, r.after, r.size,
                                   coalesce(r.class, 'content') as class, r.origin
                              from jsonb_populate_recordset(null::prov_entries, p_entries) r) n), 'edges', '[]'::jsonb);
    -- The edges as given (their order is their ids'), with their defaults.
    select coalesce(jsonb_agg(jsonb_build_object('kind', r.kind, 'dst', r.dst, 'detail', coalesce(r.detail, '{}'::jsonb),
                                                 'at_ms', coalesce(r.at_ms, v_change.at_ms)) order by x.at), '[]'::jsonb)
      into v_edges
      from jsonb_array_elements(case jsonb_typeof(p_edges) when 'array' then p_edges
                                                           else '[]'::jsonb end)
           with ordinality x(edge, at), jsonb_populate_record(null::prov_edges, x.edge) r;
    v_given := jsonb_set(v_given, '{edges}', (select coalesce(jsonb_agg(e order by e ->> 'kind', (e ->> 'dst') collate "C",
                                                    (e ->> 'at_ms')::bigint, (e -> 'detail')::text), '[]'::jsonb)
                            from jsonb_array_elements(v_edges) e));
    insert into prov_changes (change_id, rev, kind, domain, agent_id, execution_id, task_id,
                              preset_id, model_label, transcript_ref, attributed, base, result, boundary, at_ms)
    values (v_change.change_id, v_change.rev, v_change.kind, v_change.domain, v_change.agent_id,
            v_change.execution_id, v_change.task_id, v_change.preset_id, v_change.model_label,
            v_change.transcript_ref, v_change.attributed, v_change.base, v_change.result, v_change.boundary, v_change.at_ms)
    on conflict (change_id, rev) do nothing
    returning id into v_id;
    if v_id is null then
        -- Recorded already (by an earlier call, or one that committed while this one waited on the key): the same content is this one.
        select c.id into v_id from prov_changes c
         where c.change_id = v_change.change_id and c.rev = v_change.rev;
        if spawn_prov_canonical(v_id) is distinct from v_given then
            raise exception 'provenance change (%, %) is recorded already with different content',
                            v_change.change_id, v_change.rev using errcode = '23505';
        end if;
        return v_id;
    end if;
    insert into prov_entries (change, path, before, after, size, class, origin)
    select v_id, r.path, r.before, r.after, r.size, r.class, r.origin
      from jsonb_populate_recordset(null::prov_entries, v_given -> 'entries') r;
    insert into prov_edges (kind, src, dst, detail, at_ms)
    select r.kind, v_id, r.dst, r.detail, r.at_ms
      from jsonb_array_elements(v_edges) with ordinality x(edge, at), jsonb_populate_record(null::prov_edges, x.edge) r
     order by x.at;
    return v_id;
end $$;

-- D6 Phase 4 Step 1 (Issue #113 Fine Item 7.2).

create or replace function spawn_d6_valid_parents(p_parents text[]) returns boolean
language sql immutable strict set search_path = pg_catalog, pg_temp as $$
    select coalesce(array_ndims(p_parents), 0) <= 1 and not exists (
           select 1 from unnest(p_parents) as p(v)
            where v is null or v !~ '^sha256:[0-9a-f]{64}$')
$$;
revoke execute on function spawn_d6_valid_parents(text[]) from public;

create table if not exists spawn_snapshots (
    id text collate "C" primary key check (id ~ '^sha256:[0-9a-f]{64}$'),
    git_oid text collate "C" not null unique check (git_oid ~ '^[0-9a-f]{40}$'),
    tree text collate "C" not null check (tree ~ '^sha256:[0-9a-f]{64}$'),
    parents text[] not null default '{}' check (spawn_d6_valid_parents(parents)),
    project text not null check (length(btrim(project)) > 0),
    state text not null default 'live' check (state in ('live', 'collected')),
    created_at_ms bigint not null);
create index if not exists spawn_snapshots_project_state on spawn_snapshots (project, state, created_at_ms);

create table if not exists spawn_refs (
    project text not null check (length(btrim(project)) > 0),
    name text collate "C" not null check (length(btrim(name)) > 0),
    kind text not null check (kind in ('main', 'branch', 'wip', 'tag')),
    snapshot text collate "C" not null references spawn_snapshots (id),
    updated_at_ms bigint not null,
    primary key (project, name));
create index if not exists spawn_refs_snapshot on spawn_refs (snapshot);

create table if not exists spawn_ref_log (
    seq bigint generated always as identity primary key,
    project text not null check (length(btrim(project)) > 0),
    name text collate "C" not null check (length(btrim(name)) > 0),
    kind text not null check (kind in ('main', 'branch', 'wip', 'tag')),
    old_snapshot text collate "C" references spawn_snapshots (id),
    new_snapshot text collate "C" not null references spawn_snapshots (id),
    reason text not null default '',
    at_ms bigint not null);
create index if not exists spawn_ref_log_project_name on spawn_ref_log (project, name, seq);
revoke all on spawn_snapshots, spawn_refs, spawn_ref_log from public;

-- PR#399 R3 F2c: explicit defense-in-depth revoke of the three D6 ledger tables from this database's gateway role.

-- Snapshot rows are immutable except for marking an unreferenced live snapshot as collected (`live` -> `collected`).
create or replace function spawn_snapshots_guard() returns trigger language plpgsql as $$
begin
    if tg_op = 'UPDATE' then
        if old.state = 'live' and new.state = 'collected' and new.id = old.id and new.git_oid = old.git_oid
           and new.tree = old.tree and new.parents is not distinct from old.parents and new.project = old.project
           and new.created_at_ms = old.created_at_ms then
            return new;
        end if;
        raise exception 'spawn_snapshots only allows live -> collected state transition' using errcode = '42501';
    end if;
    raise exception 'spawn_snapshots forbids %', lower(tg_op) using errcode = '42501';
end $$;
revoke execute on function spawn_snapshots_guard() from public;
drop trigger if exists spawn_snapshots_guard_row on spawn_snapshots;
create trigger spawn_snapshots_guard_row before update or delete on spawn_snapshots
    for each row execute function spawn_snapshots_guard();
drop trigger if exists spawn_snapshots_guard_truncate on spawn_snapshots;
create trigger spawn_snapshots_guard_truncate before truncate on spawn_snapshots
    for each statement execute function spawn_snapshots_guard();

-- `spawn_ref_log` is strictly append-only.
create or replace function spawn_ref_log_unchanged() returns trigger language plpgsql as $$
begin
    raise exception 'spawn_ref_log is append-only: % refused', lower(tg_op) using errcode = '42501';
end $$;
revoke execute on function spawn_ref_log_unchanged() from public;
drop trigger if exists spawn_ref_log_unchanged on spawn_ref_log;
create trigger spawn_ref_log_unchanged before update or delete on spawn_ref_log
    for each row execute function spawn_ref_log_unchanged();
drop trigger if exists spawn_ref_log_untruncated on spawn_ref_log;
create trigger spawn_ref_log_untruncated before truncate on spawn_ref_log
    for each statement execute function spawn_ref_log_unchanged();

-- Record a snapshot idempotently (owner only) and return the canonical snapshot id callers must reference afterwards.
create or replace function spawn_snapshot_record(p_id text, p_git_oid text, p_tree text, p_parents text[], p_project text,
    p_created_at_ms bigint) returns text language plpgsql security definer as $$
declare
    v_parents text[] := coalesce(p_parents, '{}'::text[]);
    v_inserted text;
    v_existing spawn_snapshots%rowtype;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner records snapshots' using errcode = '42501';
    end if;
    if p_id is null or p_git_oid is null or p_tree is null or p_project is null or p_created_at_ms is null then
        raise exception 'snapshot fields must not be null' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    insert into spawn_snapshots (id, git_oid, tree, parents, project, state, created_at_ms)
    values (p_id, p_git_oid, p_tree, v_parents, p_project, 'live', p_created_at_ms)
    on conflict do nothing
    returning id into v_inserted;
    if v_inserted is not null then
        return v_inserted;
    end if;
    select * into v_existing from spawn_snapshots where id = p_id;
    if found then
        if v_existing.git_oid = p_git_oid and v_existing.tree = p_tree
           and v_existing.parents is not distinct from v_parents then
            return v_existing.id;
        end if;
        raise exception 'snapshot % is recorded already with different content', p_id using errcode = '23505';
    end if;
    select * into v_existing from spawn_snapshots where git_oid = p_git_oid;
    if found then
        if v_existing.tree = p_tree and v_existing.parents is not distinct from v_parents then
            return v_existing.id;
        end if;
        raise exception 'git_oid % is recorded already as snapshot % with different content', p_git_oid, v_existing.id
            using errcode = '23505';
    end if;
    raise exception 'snapshot % conflicts with a row that is not visible', p_id using errcode = '23505';
end $$;

-- Compare-and-swap a non-main ref (`branch`, `wip`, `tag`) and append a `spawn_ref_log` entry in the same transaction (owner only).
create or replace function spawn_ref_cas(p_project text, p_name text, p_kind text, p_expected text, p_new text,
    p_reason text default '') returns bigint language plpgsql security definer as $$
declare
    v_new_state text;
    v_existing spawn_refs%rowtype;
    v_has_existing boolean := false;
    v_now bigint;
    v_updated integer;
    v_seq bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner moves refs' using errcode = '42501';
    end if;
    if p_kind = 'main' then
        raise exception 'main refs must advance through spawn_ref_land_main' using errcode = '42501';
    end if;
    if p_kind is null or p_kind not in ('branch', 'wip', 'tag') then
        raise exception 'invalid ref kind %', p_kind using errcode = '22023';
    end if;
    if p_project is null or length(btrim(p_project)) = 0 or p_name is null or length(btrim(p_name)) = 0 or p_new is null then
        raise exception 'project, name and new snapshot must be non-empty' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957360);
    select state into v_new_state from spawn_snapshots where id = p_new;
    if not found then
        raise exception 'snapshot % does not exist', p_new using errcode = '23503';
    end if;
    if v_new_state <> 'live' then
        raise exception 'snapshot % is %, not live', p_new, v_new_state using errcode = '55000';
    end if;
    select * into v_existing
      from spawn_refs
     where project = p_project and name = p_name
       for update;
    v_has_existing := found;
    if v_has_existing and v_existing.kind = 'main' then
        raise exception 'existing main ref (%, %) must advance through spawn_ref_land_main', p_project, p_name
            using errcode = '42501';
    end if;
    v_now := spawn_now_ms();
    if p_expected is null then
        if v_has_existing then
            raise exception 'ref CAS mismatch on (%, %): expected absent, found %', p_project, p_name, v_existing.snapshot
                using errcode = '23P01';
        end if;
        insert into spawn_refs (project, name, kind, snapshot, updated_at_ms) values (p_project, p_name, p_kind, p_new, v_now);
    else
        if not v_has_existing then
            raise exception 'ref CAS mismatch on (%, %): expected %, ref does not exist', p_project, p_name, p_expected
                using errcode = '23P01';
        end if;
        if v_existing.kind <> p_kind then
            raise exception 'ref kind mismatch on (%, %): existing %, requested %', p_project, p_name, v_existing.kind, p_kind
                using errcode = '22023';
        end if;
        update spawn_refs set snapshot = p_new, updated_at_ms = v_now
         where project = p_project and name = p_name and kind = p_kind and kind <> 'main' and snapshot = p_expected;
        get diagnostics v_updated = row_count;
        if v_updated <> 1 then
            raise exception 'ref CAS mismatch on (%, %): expected %, found %',
                            p_project, p_name, p_expected, v_existing.snapshot using errcode = '23P01';
        end if;
    end if;
    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
    values (p_project, p_name, p_kind, p_expected, p_new, coalesce(p_reason, ''), v_now)
    returning seq into v_seq;
    return v_seq;
end $$;

-- Whether task `p_task_id` is `landing` on an accepted gate verdict bound to project `p_project`.
create or replace function spawn_task_landing_bound(p_project text, p_task_id bigint) returns boolean
language sql stable security definer as $$
    select exists (
        select 1
          from mission_tasks t
          join spawn_events e on e.session_id = 'session_control' and e.event_name = 'control.recorded'
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
         where t.id = p_task_id and t.state = 'landing' and t.base is not null and t.candidate is not null
           and x.r ->> 'type' = 'task.gated' and x.r ->> 'id' = p_task_id::text and x.r ->> 'verdict' = 'accepted'
           and x.r ->> 'base' = t.base and x.r ->> 'candidate' = t.candidate and x.r ->> 'project' = p_project
           and (x.r ->> 'revision' is null or (x.r ->> 'revision')::integer = t.revisions)
           and (not exists (select 1 from coord_contracts cc where cc.task = p_task_id)
                or (coalesce(trim(x.r ->> 'verifier'), '') <> '' and coalesce(trim(x.r ->> 'verifier_digest'), '') <> ''
                    and coalesce(trim(x.r ->> 'handoff_digest'), '') <> ''
                    and coalesce(trim(x.r ->> 'handoff_commit'), '') <> ''
                    and coalesce(trim(x.r ->> 'attestation_signature'), '') <> '')))
$$;

-- Advance or bootstrap a `kind = 'main'` ref (owner only).
create or replace function spawn_ref_land_main(p_project text, p_name text, p_expected_base text, p_new_snapshot text,
    p_task_id bigint, p_reason text default 'land') returns bigint language plpgsql security definer as $$
declare
    v_new_snap spawn_snapshots%rowtype;
    v_base_snap spawn_snapshots%rowtype;
    v_task_base_snap spawn_snapshots%rowtype;
    v_reaches boolean;
    v_existing spawn_refs%rowtype;
    v_has_existing boolean := false;
    v_task mission_tasks%rowtype;
    v_has_task boolean := false;
    v_now bigint;
    v_updated integer;
    v_seq bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner lands main refs' using errcode = '42501';
    end if;
    if p_project is null or length(btrim(p_project)) = 0 or p_name is null or length(btrim(p_name)) = 0
       or p_new_snapshot is null then
        raise exception 'project, name and new snapshot must be non-empty' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957360);
    select * into v_new_snap from spawn_snapshots where id = p_new_snapshot;
    if not found then
        raise exception 'new snapshot % does not exist', p_new_snapshot using errcode = '23503';
    end if;
    if v_new_snap.state <> 'live' then
        raise exception 'new snapshot % is %, not live', p_new_snapshot, v_new_snap.state using errcode = '55000';
    end if;
    select * into v_existing
      from spawn_refs
     where project = p_project and name = p_name
       for update;
    v_has_existing := found;
    v_now := spawn_now_ms();
    if p_expected_base is null then
        if p_task_id is not null then
            raise exception 'bootstrapping main ref requires null task_id' using errcode = '22023';
        end if;
        if v_has_existing then
            raise exception 'main ref (%, %) already exists at %', p_project, p_name, v_existing.snapshot
                using errcode = '23P01';
        end if;
        insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
        values (p_project, p_name, 'main', p_new_snapshot, v_now);
    else
        if p_task_id is null then
            raise exception 'advancing main ref (%, %) requires an accepted task_id', p_project, p_name using errcode = '42501';
        end if;
        select * into v_base_snap from spawn_snapshots where id = p_expected_base;
        if not found then
            raise exception 'expected base snapshot % does not exist', p_expected_base using errcode = '23503';
        end if;
        if not v_has_existing then
            raise exception 'main ref (%, %) does not exist', p_project, p_name using errcode = '23P01';
        end if;
        if v_existing.kind <> 'main' then
            raise exception 'ref (%, %) has kind %, not main', p_project, p_name, v_existing.kind using errcode = '42501';
        end if;
        if v_existing.snapshot <> p_expected_base then
            raise exception 'main ref CAS mismatch on (%, %): expected %, found %',
                            p_project, p_name, p_expected_base, v_existing.snapshot using errcode = '23P01';
        end if;
        select * into v_task from mission_tasks where id = p_task_id;
        v_has_task := found;
        -- The authorization is the task's accepted verdict, bound to this project by the trusted integrator that recorded it, for.
        if not v_has_task
           or (v_task.candidate is distinct from v_new_snap.git_oid and p_reason is distinct from 'd6:upstream')
           or not spawn_task_landing_bound(p_project, p_task_id) then
            raise exception 'task % has no accepted gate verdict matching base % and candidate % in project %',
                            p_task_id, coalesce(v_task.base, v_base_snap.git_oid), v_new_snap.git_oid, p_project
                using errcode = '42501';
        end if;
        -- The task's own base is the Git OID the gate judged (which D6's main may have moved past when the source moved on).
        select * into v_task_base_snap from spawn_snapshots where git_oid = v_task.base;
        if not found then
            raise exception 'task % base % has no snapshot row', p_task_id, v_task.base using errcode = '42501';
        end if;
        -- The new main descends from both the ref's current snapshot and the task's base
        -- (or, for an upstream squashed speculative train landing, the current main has the
        -- cryptographically identical Merkle tree as the gate's verified speculative base).
        v_reaches := ((p_new_snapshot = v_base_snap.id or v_base_snap.id = any(v_new_snap.parents))
            and (p_new_snapshot = v_task_base_snap.id
                 or v_task_base_snap.id = any(v_new_snap.parents)
                 or (p_reason = 'd6:upstream' and v_base_snap.tree = v_task_base_snap.tree)));
        if not v_reaches then
            with recursive ancestors(id) as (
                select p_new_snapshot
              union
                select parent
                  from ancestors a
                  join spawn_snapshots s on s.id = a.id
                 cross join lateral unnest(s.parents) as parent)
            select coalesce(bool_or(id = v_base_snap.id), false)
                   and (coalesce(bool_or(id = v_task_base_snap.id), false)
                        or (p_reason = 'd6:upstream' and v_base_snap.tree = v_task_base_snap.tree))
              into v_reaches
              from ancestors;
        end if;
        if not v_reaches then
            raise exception 'candidate % does not descend from base % (task base %)',
                            p_new_snapshot, p_expected_base, v_task.base using errcode = '42501';
        end if;
        update spawn_refs set snapshot = p_new_snapshot, updated_at_ms = v_now
         where project = p_project and name = p_name and kind = 'main' and snapshot = p_expected_base;
        get diagnostics v_updated = row_count;
        if v_updated <> 1 then
            raise exception 'main ref CAS mismatch on (%, %)', p_project, p_name using errcode = '23P01';
        end if;
    end if;
    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
    values (p_project, p_name, 'main', p_expected_base, p_new_snapshot, coalesce(p_reason, 'land'), v_now)
    returning seq into v_seq;
    return v_seq;
end $$;

-- Retire all live `spawn_refs` rows for a rolled-back project (owner only) and append immutable audit rows to `spawn_ref_log`.
create or replace function spawn_ref_retire_project(p_project text, p_reason text default 'rollback') returns integer
language plpgsql security definer as $$
declare
    v_now bigint;
    v_reason text;
    v_count integer := 0;
    v_row spawn_refs%rowtype;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner retires project refs' using errcode = '42501';
    end if;
    if p_project is null or length(btrim(p_project)) = 0 then
        raise exception 'project must be non-empty' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957360);
    v_now := spawn_now_ms();
    v_reason := coalesce(nullif(btrim(p_reason), ''), 'rollback');
    for v_row in
        select *
          from spawn_refs
         where project = p_project order by name
           for update
    loop
        delete from spawn_refs
         where project = v_row.project and name = v_row.name;
        insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
        values (v_row.project, v_row.name, v_row.kind, v_row.snapshot, v_row.snapshot, v_reason, v_now);
        v_count := v_count + 1;
    end loop;
    return v_count;
end $$;

-- Mark unreferenced `live` snapshots as `collected` (owner only).
create or replace function spawn_snapshot_mark_collected(p_ids text[]) returns integer language plpgsql security definer as $$
declare
    v_count integer;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner marks snapshots collected' using errcode = '42501';
    end if;
    if p_ids is null or coalesce(cardinality(p_ids), 0) = 0 then
        return 0;
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957360);
    update spawn_snapshots s set state = 'collected'
     where s.id = any(p_ids) and s.state = 'live' and not exists (select 1 from spawn_refs r where r.snapshot = s.id);
    get diagnostics v_count = row_count;
    return v_count;
end $$;

-- Read-only hourly node-side token usage buckets pushed by active enrolled spawn-node hosts.
create table if not exists spawn_node_usage_buckets (
    node               text   not null,
    source             text   not null check (source in ('claude', 'codex', 'agy', 't3', 'astergate', 'astergate_ext')),
    model              text   not null check (length(btrim(model)) between 1 and 160),
    bucket_ms          bigint not null check (bucket_ms > 0 and bucket_ms % 3600000 = 0),
    messages           bigint not null default 0 check (messages >= 0),
    input_tokens       bigint not null default 0 check (input_tokens >= 0),
    output_tokens      bigint not null default 0 check (output_tokens >= 0),
    cache_write_tokens bigint not null default 0 check (cache_write_tokens >= 0),
    cache_read_tokens  bigint not null default 0 check (cache_read_tokens >= 0),
    usd                numeric,
    rates              jsonb,
    observed_at_ms     bigint not null,
    recorded_at_ms     bigint not null,
    primary key (node, source, model, bucket_ms));
create index if not exists spawn_node_usage_buckets_time on spawn_node_usage_buckets (bucket_ms);
create index if not exists spawn_node_usage_buckets_unpriced on spawn_node_usage_buckets (model)
    where usd is null and rates is null;
create index if not exists spawn_node_usage_buckets_model_rates
    on spawn_node_usage_buckets (model, rates) include (usd);
do $$ begin
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_node_usage_buckets'::regclass
                      and conname = 'spawn_node_usage_buckets_source_check'
                      and pg_get_constraintdef(oid) like '%''astergate_ext''%') then
        alter table spawn_node_usage_buckets drop constraint if exists spawn_node_usage_buckets_source_check;
        alter table spawn_node_usage_buckets add constraint spawn_node_usage_buckets_source_check
            check (source in ('claude', 'codex', 'agy', 't3', 'astergate', 'astergate_ext'));
    end if;
end $$;

-- POST /node/v1/usage: idempotent high-water upsert into spawn_node_usage_buckets.
create or replace function spawn_node_gw_usage(
    p_node_id text, p_boot_id text, p_rows jsonb, p_prices jsonb default '{}'::jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_auth record;
    v_node text;
    v_pub text;
    v_catalog jsonb;
    v_row jsonb;
    v_source text;
    v_model text;
    v_bucket bigint;
    v_msgs bigint;
    v_in bigint;
    v_out bigint;
    v_cw bigint;
    v_cr bigint;
    v_obs bigint;
    v_rates jsonb;
    v_accepted integer := 0;
    v_skipped integer := 0;
begin
    perform spawn_lock_migrate_shared();
    select * into v_auth from spawn_node_gw_auth_boot(p_node_id, p_boot_id, v_now, false);
    if v_auth.out_err is not null then return v_auth.out_err; end if;
    v_node := (v_auth.out_node).name;
    v_pub := v_auth.out_pub;
    if p_rows is null or jsonb_typeof(p_rows) is distinct from 'array' or jsonb_array_length(p_rows) > 256 then
        return spawn_node_gw_err('bad_request', v_now, v_pub);
    end if;
    v_catalog := spawn_cost_catalog(coalesce(case when jsonb_typeof(p_prices) = 'object' then p_prices end, '{}'::jsonb));
    for v_row in select value from jsonb_array_elements(p_rows) loop
        if jsonb_typeof(v_row) is distinct from 'object' then v_skipped := v_skipped + 1; continue; end if;
        v_source := v_row ->> 'source';
        v_model := btrim(coalesce(v_row ->> 'model', ''));
        if v_source is null or v_source not in ('claude', 'codex', 'agy', 't3', 'astergate')
           or v_model = '' or char_length(v_model) > 160 or v_model ~ '[\x01-\x1f\x7f-\x9f]'
           or coalesce(v_row ->> 'bucket_ms', '') !~ '^[0-9]{1,18}$'
           or (coalesce(v_row ->> 'messages', '') <> '' and (v_row ->> 'messages') !~ '^-?[0-9]{1,18}$')
           or (coalesce(v_row ->> 'input_tokens', '') <> '' and (v_row ->> 'input_tokens') !~ '^-?[0-9]{1,18}$')
           or (coalesce(v_row ->> 'output_tokens', '') <> '' and (v_row ->> 'output_tokens') !~ '^-?[0-9]{1,18}$')
           or (coalesce(v_row ->> 'cache_write_tokens', '') <> '' and (v_row ->> 'cache_write_tokens') !~ '^-?[0-9]{1,18}$')
           or (coalesce(v_row ->> 'cache_read_tokens', '') <> '' and (v_row ->> 'cache_read_tokens') !~ '^-?[0-9]{1,18}$')
           or (coalesce(v_row ->> 'observed_at_ms', '') <> '' and (v_row ->> 'observed_at_ms') !~ '^-?[0-9]{1,18}$') then
            v_skipped := v_skipped + 1; continue;
        end if;
        v_bucket := (v_row ->> 'bucket_ms')::bigint;
        if v_bucket <= 0 or v_bucket % 3600000 <> 0
           or v_bucket < v_now - 7 * 86400000 or v_bucket > v_now + 300000 then
            v_skipped := v_skipped + 1; continue;
        end if;
        v_msgs := greatest(0, coalesce(nullif(v_row ->> 'messages', '')::bigint, 0));
        v_in := greatest(0, coalesce(nullif(v_row ->> 'input_tokens', '')::bigint, 0));
        v_out := greatest(0, coalesce(nullif(v_row ->> 'output_tokens', '')::bigint, 0));
        v_cw := greatest(0, coalesce(nullif(v_row ->> 'cache_write_tokens', '')::bigint, 0));
        v_cr := greatest(0, coalesce(nullif(v_row ->> 'cache_read_tokens', '')::bigint, 0));
        v_obs := greatest(v_bucket, coalesce(nullif(v_row ->> 'observed_at_ms', '')::bigint, v_now));
        v_rates := spawn_cost_price_lookup(v_catalog, v_model);
        insert into spawn_node_usage_buckets (
            node, source, model, bucket_ms, messages, input_tokens, output_tokens,
            cache_write_tokens, cache_read_tokens, usd, rates, observed_at_ms, recorded_at_ms
        ) values (
            v_node, v_source, v_model, v_bucket, v_msgs, v_in, v_out,
            v_cw, v_cr, spawn_cost_usd(v_rates, v_in, v_out, v_cw, v_cr), v_rates, v_obs, v_now
        ) on conflict (node, source, model, bucket_ms) do update set
            messages = greatest(spawn_node_usage_buckets.messages, excluded.messages),
            input_tokens = greatest(spawn_node_usage_buckets.input_tokens, excluded.input_tokens),
            output_tokens = greatest(spawn_node_usage_buckets.output_tokens, excluded.output_tokens),
            cache_write_tokens = greatest(spawn_node_usage_buckets.cache_write_tokens, excluded.cache_write_tokens),
            cache_read_tokens = greatest(spawn_node_usage_buckets.cache_read_tokens, excluded.cache_read_tokens),
            rates = coalesce(excluded.rates, spawn_node_usage_buckets.rates),
            usd = spawn_cost_usd(
                coalesce(excluded.rates, spawn_node_usage_buckets.rates),
                greatest(spawn_node_usage_buckets.input_tokens, excluded.input_tokens),
                greatest(spawn_node_usage_buckets.output_tokens, excluded.output_tokens),
                greatest(spawn_node_usage_buckets.cache_write_tokens, excluded.cache_write_tokens),
                greatest(spawn_node_usage_buckets.cache_read_tokens, excluded.cache_read_tokens)),
            observed_at_ms = greatest(spawn_node_usage_buckets.observed_at_ms, excluded.observed_at_ms),
            recorded_at_ms = v_now;
        v_accepted := v_accepted + 1;
    end loop;
    return jsonb_build_object('ok', true, 'pubkey', v_pub, 'accepted', v_accepted, 'skipped', v_skipped, 'server_time_ms', v_now);
end $$;

-- Owner-only authoritative hourly upsert for reverse-proxy usage (e.g. vultr-astergate).
create or replace function spawn_cost_proxy_usage_ingest(
    p_node text, p_rows jsonb, p_prices jsonb default '{}'::jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_catalog jsonb;
    v_row jsonb;
    v_source text;
    v_model text;
    v_bucket bigint;
    v_msgs bigint;
    v_in bigint;
    v_out bigint;
    v_cw bigint;
    v_cr bigint;
    v_obs bigint;
    v_rates jsonb;
    v_accepted integer := 0;
    v_skipped integer := 0;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not ingest proxy usage', session_user using errcode = '42501';
    end if;
    if p_node is null or p_node !~ '^[a-z0-9][a-z0-9._-]{0,47}$' then
        raise exception 'invalid proxy usage node %', p_node;
    end if;
    if p_rows is null or jsonb_typeof(p_rows) is distinct from 'array' or jsonb_array_length(p_rows) > 2048 then
        raise exception 'proxy usage rows must be a JSON array of at most 2048 objects';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957341);
    v_catalog := spawn_cost_catalog(coalesce(case when jsonb_typeof(p_prices) = 'object' then p_prices end, '{}'::jsonb));
    for v_row in select value from jsonb_array_elements(p_rows) loop
        if jsonb_typeof(v_row) is distinct from 'object' then v_skipped := v_skipped + 1; continue; end if;
        v_source := v_row ->> 'source';
        v_model := btrim(coalesce(v_row ->> 'model', ''));
        if coalesce(v_source, '') not in ('astergate', 'astergate_ext')
           or v_model = '' or char_length(v_model) > 160 or v_model ~ '[\x01-\x1f\x7f-\x9f]'
           or coalesce(v_row ->> 'bucket_ms', '') !~ '^[0-9]{1,18}$'
           or coalesce(v_row ->> 'messages', '0') !~ '^[0-9]{1,18}$'
           or coalesce(v_row ->> 'input_tokens', '0') !~ '^[0-9]{1,18}$'
           or coalesce(v_row ->> 'output_tokens', '0') !~ '^[0-9]{1,18}$'
           or coalesce(v_row ->> 'cache_write_tokens', '0') !~ '^[0-9]{1,18}$'
           or coalesce(v_row ->> 'cache_read_tokens', '0') !~ '^[0-9]{1,18}$'
           or (v_row ? 'observed_at_ms' and v_row ->> 'observed_at_ms' is not null
               and (v_row ->> 'observed_at_ms') !~ '^[0-9]{1,18}$') then
            v_skipped := v_skipped + 1; continue;
        end if;
        v_bucket := (v_row ->> 'bucket_ms')::bigint;
        if v_bucket <= 0 or v_bucket % 3600000 <> 0
           or v_bucket < v_now - 8 * 86400000 or v_bucket > v_now + 300000 then
            v_skipped := v_skipped + 1; continue;
        end if;
        v_msgs := coalesce(v_row ->> 'messages', '0')::bigint;
        v_in := coalesce(v_row ->> 'input_tokens', '0')::bigint;
        v_out := coalesce(v_row ->> 'output_tokens', '0')::bigint;
        v_cw := coalesce(v_row ->> 'cache_write_tokens', '0')::bigint;
        v_cr := coalesce(v_row ->> 'cache_read_tokens', '0')::bigint;
        v_obs := greatest(v_bucket, coalesce(nullif(v_row ->> 'observed_at_ms', '')::bigint, v_now));
        v_rates := spawn_cost_price_lookup(v_catalog, v_model);
        insert into spawn_node_usage_buckets (
            node, source, model, bucket_ms, messages, input_tokens, output_tokens,
            cache_write_tokens, cache_read_tokens, usd, rates, observed_at_ms, recorded_at_ms
        ) values (
            p_node, v_source, v_model, v_bucket, v_msgs, v_in, v_out,
            v_cw, v_cr, spawn_cost_usd(v_rates, v_in, v_out, v_cw, v_cr), v_rates, v_obs, v_now
        ) on conflict (node, source, model, bucket_ms) do update set
            messages = excluded.messages,
            input_tokens = excluded.input_tokens,
            output_tokens = excluded.output_tokens,
            cache_write_tokens = excluded.cache_write_tokens,
            cache_read_tokens = excluded.cache_read_tokens,
            rates = coalesce(excluded.rates, spawn_node_usage_buckets.rates),
            usd = spawn_cost_usd(
                coalesce(excluded.rates, spawn_node_usage_buckets.rates),
                excluded.input_tokens, excluded.output_tokens,
                excluded.cache_write_tokens, excluded.cache_read_tokens),
            observed_at_ms = greatest(spawn_node_usage_buckets.observed_at_ms, excluded.observed_at_ms),
            recorded_at_ms = v_now;
        v_accepted := v_accepted + 1;
    end loop;
    return jsonb_build_object('ok', true, 'node', p_node, 'accepted', v_accepted, 'skipped', v_skipped, 'server_time_ms', v_now);
end $$;
