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

-- A connection whose search_path names a schema that does not exist yet
-- (an isolated test run) gets it created, so everything below lands there.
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

-- Shared L0 migration lock helper in NS_SCHEMA_MIGRATE (1399957400):
-- runtime writers acquire L0 shared before L2/L3/table locks/DML (and after L1
-- where held), while schema.sql migrations hold L0 exclusive for the transaction.
create or replace function spawn_lock_migrate_shared() returns void
language sql volatile as $$
    select pg_advisory_xact_lock_shared(
        1399957400,
        (
            (quote_ident(current_schema())::regnamespace)::oid::bigint
            - case when (quote_ident(current_schema())::regnamespace)::oid::bigint >= 2147483648
                   then 4294967296 else 0 end
        )::integer
    )
$$;

do $$
begin
    execute format(
        'alter function spawn_lock_migrate_shared() set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke execute on function spawn_lock_migrate_shared() from public';
end
$$;

create or replace function spawn_now_ms() returns bigint
language sql volatile as $$
    select (extract(epoch from clock_timestamp()) * 1000)::bigint
$$;

-- The restricted logins are roles, and roles belong to the whole cluster:
-- each database gets its own, named after it (`spawn_supervisor_<db>`), so
-- two installs on one cluster neither share privileges nor set each other's
-- passwords. Schemas of one database (test cases) share them.
-- `p_base` is `spawn_supervisor`, `spawn_reader` or `spawn_human`; a name that would not
-- fit, or a database name outside [a-z0-9_], gets a hash instead.
create or replace function spawn_login_role(p_base text) returns text
language sql stable as $$
    select case when x.d ~ '^[a-z0-9_]+$' and length(p_base) + 1 + length(x.d) <= 63
                then p_base || '_' || x.d
                else left(p_base || '_' || regexp_replace(lower(x.d), '[^a-z0-9_]+', '_', 'g'), 54)
                     || '_' || left(md5(x.d), 8) end
      from (select current_database()::text as d) x
$$;

-- The principal the session's login acts as: this database's restricted
-- logins act as `spawn_supervisor` and `spawn_reader`, the names grants,
-- commands and records carry, and `spawn_human` (the web page's typing,
-- `spawn_human_input`) as `human`, the principal `spawn submit --principal
-- human` names; the logins of the same names from before logins were per
-- database act as nobody (null); any other login as itself.
-- `session_user` survives SECURITY DEFINER, so this names the real caller.
create or replace function spawn_principal() returns text
language sql stable as $$
    select case
             when session_user::text = spawn_login_role('spawn_supervisor') then 'spawn_supervisor'
             when session_user::text = spawn_login_role('spawn_reader') then 'spawn_reader'
             when session_user::text = spawn_login_role('spawn_human') then 'human'
             when session_user::text in ('spawn_supervisor', 'spawn_reader', 'spawn_terminal')
                 then null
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
    commit_xid      xid8   not null default pg_current_xact_id()
);

alter table spawn_events add column if not exists commit_xid xid8 not null default '3'::xid8;
do $$ begin
    if exists (
        select 1 from information_schema.columns
         where table_schema = current_schema()
           and table_name = 'spawn_events'
           and column_name = 'commit_xid'
           and column_default is distinct from 'pg_current_xact_id()'
    ) then
        alter table spawn_events alter column commit_xid set default pg_current_xact_id();
    end if;
end $$;

create index if not exists spawn_events_commit_xid_id
    on spawn_events (commit_xid, id);

create unique index if not exists spawn_events_session_seq
    on spawn_events (session_id, session_seq);

create unique index if not exists spawn_events_source_key
    on spawn_events (session_id, source, source_event_id)
    where source_event_id is not null;

create index if not exists spawn_events_session_name
    on spawn_events (session_id, event_name, id);

-- One outcome of each kind per judging (gate v2, design-gate-survives-
-- restart.md D4): a gate may outlive the integrator that started it, and
-- the next one reaps it, so two integrators, or one after a crash between
-- its record and its cleanup, may record one gate's outcome again.
-- spawn_integrator_record returns the first instead; this index is the
-- store's own refusal of a second, whatever writes it. The kinds: one
-- verdict, and the `stale` after an `accepted` (the `task.aborted` a done
-- mission makes of it is that `stale`); one landing; one owner's outcome,
-- moved or refused.
create unique index if not exists spawn_events_control_judging_outcome
    on spawn_events ((kind #>> '{detail,record,judging}'),
                     (case kind #>> '{detail,record,type}'
                          when 'task.gated' then
                              case when kind #>> '{detail,record,verdict}' = 'stale'
                                   then 'stale' else 'verdict' end
                          when 'task.aborted' then 'stale'
                          when 'source.push_refused' then 'source.moved'
                          else kind #>> '{detail,record,type}' end))
    where session_id = 'session_control' and kind #>> '{detail,record,judging}' is not null;

-- An agent's latest checkpoint, read by the integrator before it judges.
create index if not exists spawn_events_agent_name
    on spawn_events (agent_id, event_name, id);

-- The dashboard's reads (`spawn serve`; docs/view-architecture.md §8 has
-- the plans). A session's judgements by time: when its current state began
-- (the fleet board's `state_since_ms`) is the judgement after the latest one
-- of another state, found newest first instead of by reading them all.
create index if not exists spawn_events_observation_time
    on spawn_events (session_id, recorded_at_ms)
    where event_name = 'observation.recorded';

-- A tool call's end by its `tool_use_id`: `agent_open_tools` (a live
-- session's current tool) looks each start's end up instead of reading
-- every end of the session for every start.
create index if not exists spawn_events_tool_done
    on spawn_events (session_id, (kind -> 'detail' ->> 'tool_use_id'))
    where event_name in ('tool.completed', 'tool.failed');

-- Events of one kind in a window, across sessions: the fleet's health (the
-- last hour's tool calls and failures, the day's judgements and
-- executions) reads the window, not the whole log.
create index if not exists spawn_events_name_time
    on spawn_events (event_name, recorded_at_ms);

-- The message_not_taken alert reads one session's transcript after its typing,
-- ordered by time and event id so lines in the same millisecond stay ordered.
-- The partial index leaves every other event source out of that read.
create index if not exists spawn_events_claude_time
    on spawn_events (session_id, recorded_at_ms, id) where source = 'claude';

-- Execution-scoped event lookups (`agent_executions`, `spawn_watched`,
-- `execution.started` -> `execution.ended` uniqueness guard).
create index if not exists spawn_events_session_execution_name
    on spawn_events (session_id, execution_id, event_name, id)
    where execution_id is not null;

create index if not exists spawn_events_execution_started
    on spawn_events (execution_id, id desc)
    where event_name = 'execution.started' and execution_id is not null;

-- Fast job start -> job end correlation for `agent_open_jobs`.
create index if not exists spawn_events_job_done
    on spawn_events (session_id, (kind -> 'detail' ->> 'job_id'), session_seq desc)
    where event_name in ('job.started', 'job.ended');

-- Fast hop lookup along `remote_job.recovery_enqueued` chains in
-- `spawn_task_remote_job`.
create index if not exists spawn_events_recovery_enqueued_old_job
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'old_job_id'), id)
    where session_id = 'session_control'
      and event_name = 'node.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'remote_job.recovery_enqueued';

-- A remote agent job's own events (AR-5C) are found by their execution
-- through spawn_events_remote_execution. It is not made here, as
-- spawn_events_node is not: this file runs in one transaction under the
-- append lock, and a first build reads all of spawn_events.
-- `PostgresStore::migrate` builds it after that transaction commits,
-- concurrently (spawn-postgres nodes.rs `REMOTE_EXECUTION_INDEX`).

-- Projection: one row per session, written by `spawn_append` in the same
-- transaction as the event, so `agent_state`, `agent_status` and
-- `agent_freshness` read one row instead of folding the log. The log stays
-- the only truth: a row is the fold of its session's events, and any row
-- out of step with the log is folded again.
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
    observation_at_ms    bigint
);

-- The session belongs to the agent of its first event, so a command another
-- agent submits into the session cannot move it out of its owner's grants.
create or replace function spawn_session_fold(p_session text) returns void
language plpgsql as $$
begin
    if p_session = 'session_control' then
        return;
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext(p_session));
    insert into spawn_session_state
    select f.session_id, a.agent_id, f.last_session_seq, f.last_event_id,
           f.last_event_at_ms, f.event_count,
           o.observation, o.session_seq, o.id, o.recorded_at_ms
    from (
        select e.session_id,
               max(e.session_seq) as last_session_seq, max(e.id) as last_event_id,
               max(e.recorded_at_ms) as last_event_at_ms, count(*) as event_count
        from spawn_events e
        -- The control stream belongs to no agent (§10.1).
        where e.session_id = p_session and p_session <> 'session_control'
        group by e.session_id
    ) f
    cross join lateral (
        select e.agent_id from spawn_events e
        where e.session_id = f.session_id
        order by e.session_seq limit 1
    ) a
    left join lateral (
        select e.kind -> 'detail' -> 'observation' as observation,
               e.session_seq, e.id, e.recorded_at_ms
        from spawn_events e
        where e.session_id = f.session_id and e.event_name = 'observation.recorded'
        order by e.session_seq desc
        limit 1
    ) o on true
    on conflict (session_id) do update set
        agent_id             = excluded.agent_id,
        last_session_seq     = excluded.last_session_seq,
        last_event_id        = excluded.last_event_id,
        last_event_at_ms     = excluded.last_event_at_ms,
        event_count          = excluded.event_count,
        observation          = excluded.observation,
        observation_seq      = excluded.observation_seq,
        observation_event_id = excluded.observation_event_id,
        observation_at_ms    = excluded.observation_at_ms;
end $$;

-- One session per agent, one agent per session: an agent and its session
-- are one entity, and `session_id` stays only as the log's column. The pair
-- is the one an append recorded first; `spawn_append_trusted` refuses every
-- other pairing. Keys, not only the append lock, hold it: two first writes
-- racing cannot both commit.
create table if not exists spawn_agent_sessions (
    agent_id   text primary key,
    session_id text not null unique
);

-- A log from before the table: its pairs, in the order they first appear.
-- A pairing that breaks the rule is reported, and the first pair of each
-- agent and session stands; the log is never changed.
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
        select e.agent_id, e.session_id from spawn_events e
         group by e.agent_id, e.session_id
         order by min(e.id)
    loop
        insert into spawn_agent_sessions (agent_id, session_id)
        values (v_pair.agent_id, v_pair.session_id)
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
                      'their first pairs stand and new writes of these pairs are refused',
                      v_count, v_broken;
    end if;
end
$$;

-- The writer. Only the owner reaches it: directly, or through SECURITY
-- DEFINER paths such as the `agent_commands` gateway, which must record
-- `command.accepted` with source `gateway` even when a restricted login
-- submitted the command. Restricted logins call `spawn_append` below.
-- Per-session L3 append lock: pg_advisory_xact_lock(1399957401, hashtext(p_session)),
-- paired with `commit_xid = pg_current_xact_id()`. Direct-insert test scripts in
-- rsi/scenarios/{check-j05-operator.sh,nightly/{045,050,104,105,112,114,149}.sh}
-- also take this per-session L3 lock and write `pg_current_xact_id()`.
create or replace function spawn_append_trusted(
    p_agent      text,
    p_session    text,
    p_execution  text,
    p_source     text,
    p_source_key text,
    p_kind       jsonb
) returns table (
    out_id       bigint,
    out_seq      bigint,
    out_at       bigint,
    out_inserted boolean
) language plpgsql security definer as $$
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
    -- Keep the uncontended path free of an extra index read. Only a caller
    -- that would otherwise wait looks for a committed duplicate, which
    -- allocates no id and changes no state. A racing first write is not yet
    -- visible here; the caller takes the lock and finds that event below.
    if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) then
        if p_source_key is not null then
            select e.id, e.session_seq, e.recorded_at_ms into v_id, v_seq, v_at
                from spawn_events e
                where e.session_id = p_session
                  and e.source = p_source
                  and e.source_event_id = p_source_key
                limit 1;
            if found then
                return query select v_id, v_seq, v_at, false;
                return;
            end if;
        end if;
        perform pg_advisory_xact_lock(1399957401, hashtext(p_session));
    end if;

    if p_source_key is not null and exists (
        select 1 from spawn_events e
        where e.session_id = p_session
          and e.source = p_source
          and e.source_event_id = p_source_key
    ) then
        return query
            select e.id, e.session_seq, e.recorded_at_ms, false
            from spawn_events e
            where e.session_id = p_session
              and e.source = p_source
              and e.source_event_id = p_source_key
            limit 1;
        return;
    end if;

    -- The agent's session is the one recorded for it first.
    if not exists (select 1 from spawn_agent_sessions s
                    where s.agent_id = p_agent and s.session_id = p_session) then
        insert into spawn_agent_sessions (agent_id, session_id) values (p_agent, p_session)
            on conflict do nothing;
        select s.session_id into v_owned from spawn_agent_sessions s where s.agent_id = p_agent;
        if v_owned is distinct from p_session then
            raise exception 'agent % has session %, not %', p_agent, v_owned, p_session
                using errcode = '42501';
        end if;
        select s.agent_id into v_owned from spawn_agent_sessions s where s.session_id = p_session;
        if v_owned is distinct from p_agent then
            raise exception 'session % belongs to agent %, not %', p_session, v_owned, p_agent
                using errcode = '42501';
        end if;
    end if;

    -- One active execution per session, held here and not only in a
    -- Bridge's memory: a start is refused while the session's latest
    -- execution has no end the Bridge wrote (a runner's exit report is no
    -- end; a lost execution gets its end from the next tick).
    if p_kind ->> 'name' = 'execution.started' then
        select e.id, e.execution_id into v_open_id, v_open
          from spawn_events e
         where e.session_id = p_session and e.event_name = 'execution.started'
           and e.execution_id is not null
         order by e.id desc
         limit 1;
        if v_open is not null and not exists (
            select 1 from spawn_events x
             where x.session_id = p_session and x.event_name = 'execution.ended'
               and x.execution_id = v_open and x.source = 'bridge' and x.id > v_open_id
        ) then
            raise exception 'session % already runs execution %', p_session, v_open
                using errcode = '23P01';
        end if;
    end if;

    select coalesce(max(e.session_seq), 0) + 1 into v_seq
        from spawn_events e
        where e.session_id = p_session;

    v_at := spawn_now_ms();

    insert into spawn_events
        (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms, commit_xid)
    values
        (p_agent, p_session, p_execution, p_source, p_source_key, p_kind, v_seq, v_at, pg_current_xact_id())
    returning spawn_events.id into v_id;

    -- Guard: step the row only when it holds exactly the previous event.
    -- Any other row (missing, behind, ahead) is folded again from the log.
    -- Control log appends never enter `spawn_session_state`.
    if p_session <> 'session_control' then
        update spawn_session_state p set
            last_session_seq     = v_seq,
            last_event_id        = v_id,
            last_event_at_ms     = greatest(p.last_event_at_ms, v_at),
            event_count          = p.event_count + 1,
            observation          = case when v_obs then p_kind -> 'detail' -> 'observation' else p.observation end,
            observation_seq      = case when v_obs then v_seq else p.observation_seq end,
            observation_event_id = case when v_obs then v_id else p.observation_event_id end,
            observation_at_ms    = case when v_obs then v_at else p.observation_at_ms end
        where p.session_id = p_session and p.last_session_seq = v_seq - 1;
        if not found then
            perform spawn_session_fold(p_session);
        end if;
    end if;

    perform pg_notify('spawn_events', v_id::text);

    return query select v_id, v_seq, v_at, true;
end $$;

-- The entry point for every caller of the owner's login. No restricted login
-- writes events: engines report nothing themselves (the Bridge reads their
-- transcripts, screens and exit files), so a pane holds no login that could
-- forge a fact. The restricted logins are refused here as well as by the
-- grants. `session_user` survives SECURITY DEFINER, so it names the real
-- caller.
create or replace function spawn_append(
    p_agent      text,
    p_session    text,
    p_execution  text,
    p_source     text,
    p_source_key text,
    p_kind       jsonb
) returns table (
    out_id       bigint,
    out_seq      bigint,
    out_at       bigint,
    out_inserted boolean
) language plpgsql security definer as $$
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
    unique (principal, idempotency_key)
);

alter table spawn_commands add column if not exists shard_total integer;
alter table spawn_commands add column if not exists shard_index integer;

drop index if exists spawn_commands_open;
create index spawn_commands_open
    on spawn_commands (session_id, id)
    where state not in ('finished', 'failed', 'cancelled');

-- Partial B-tree index enabling empty/idle shards to return in O(log N)
-- without scanning open commands belonging to other shards.
drop index if exists spawn_commands_open_shard;
create index spawn_commands_open_shard
    on spawn_commands (shard_total, shard_index, id)
    where state not in ('finished', 'failed', 'cancelled');

-- Active horizontal sharding topology for this schema (`total = 1` unsharded,
-- `total > 1` partitioned). Shared across workers to reject mixed totals.
create table if not exists spawn_shard_topology (
    singleton      boolean primary key default true check (singleton),
    shard_total    integer not null check (shard_total >= 1 and shard_total <= 65535),
    updated_at_ms  bigint  not null
);

-- Live worker partition slot registrations verified against PG session
-- advisory locks (`WORKER_LOCK_NAMESPACE = 1399957338`). The worker's last
-- engine check (`Bridge::poll`, `record_engine_check`): when
-- (`checked_ms`), by which connection (`checked_pid` and
-- `checked_backend_start`: the backend that holds the worker's lock, a pid
-- PostgreSQL may give again to a later backend only with a later start),
-- and the executions whose engines it saw
-- running (`checked_executions`); all null from its registration until its
-- first. What the fleet reads as watched ([`spawn_watched`]),
-- never the lock alone, which a restarted Bridge holds before it has looked
-- at any engine.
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
    check (shard_index < shard_total)
);
alter table spawn_bridge_shards add column if not exists checked_ms bigint;
alter table spawn_bridge_shards add column if not exists checked_pid integer;
alter table spawn_bridge_shards add column if not exists checked_backend_start timestamptz;
alter table spawn_bridge_shards add column if not exists checked_executions text[];

-- Whether a Bridge vouches now for execution `p_execution` of session
-- `p_session`: its worker's latest engine check saw it running, the check is
-- at most 2 minutes old, and its writer is the backend that holds the
-- worker's lock in this database now, by pid and start time (a backend that
-- died, a replacement not yet registered, one given the dead one's pid:
-- none is its writer). Never an execution whose end is under way in the
-- log (`execution.unmounting`, `execution.end_stalled`), whatever the
-- check's age. The fleet board and the dispatcher's facts read it in the
-- statement that reads the execution row. A definer: the reader sees no
-- other login's `backend_start`; it is told only yes or no.
drop function if exists spawn_watched_executions();
create or replace function spawn_watched(p_session text, p_execution text) returns boolean
language sql stable security definer as $$
    select exists (
             select 1
               from spawn_bridge_shards b
               join pg_stat_activity a
                 on a.pid = b.checked_pid and a.backend_start = b.checked_backend_start
              where b.checked_ms >= spawn_now_ms() - 120000
                and p_execution = any(b.checked_executions)
                and exists (
                  select 1 from pg_locks l
                   where l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                     and l.granted and l.pid = b.checked_pid
                     and l.database = (select d.oid from pg_database d where d.datname = current_database())
                     and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                                 then 4294967296 else 0 end)::integer = b.lock_key))
       and not exists (
             select 1 from spawn_events e
              where e.session_id = p_session and e.execution_id = p_execution
                and e.event_name in ('execution.unmounting', 'execution.end_stalled'))
$$;

-- A session's latest commands, finished or not: the fleet board's task.
create index if not exists spawn_commands_session
    on spawn_commands (session_id, id);

-- Commands that finished failed, since a time: the alert step's notice of a
-- failed command, found without reading the queue (docs/fleet-architecture.md
-- §3.4).
create index if not exists spawn_commands_failed
    on spawn_commands (finished_at_ms)
    where succeeded = false;

-- A session's commands by who sent them: the dispatcher's facts read one
-- session's dispatcher commands (what it already sent, its deliveries and
-- nudges, the tags the supervisor was told) on every pass, and these two
-- keys are what those reads need. Both are plain, so a read of one session
-- is a range scan of its own, never a scan of the table; a database made
-- before this pass gets them on its next `spawn init-db` (the upgrade
-- test's first shapes included).
create index if not exists spawn_commands_by_session
    on spawn_commands (session_id, principal, id);

create index if not exists spawn_commands_open_id
    on spawn_commands (id)
    where state not in ('finished', 'failed', 'cancelled');

create index if not exists spawn_commands_created_at_ms
    on spawn_commands (created_at_ms);

create index if not exists spawn_commands_finished_at_ms
    on spawn_commands (finished_at_ms)
    where finished_at_ms is not null;

create index if not exists spawn_commands_principal_idem_pattern
    on spawn_commands (principal, idempotency_key text_pattern_ops)
    where idempotency_key is not null;

-- A grant either lets a principal read an agent's views (`read`) or also
-- submit commands for it (`all`). `agent_id` is an id, `*`, or a prefix
-- pattern such as `agent_worker_*`, so the supervisor can command every worker
-- without being able to command itself.
create table if not exists spawn_grants (
    principal text not null,
    agent_id  text not null,
    scope     text not null default 'all',
    primary key (principal, agent_id)
);

-- Every start migrates in place: a table made by an earlier schema keeps its
-- rows and gets each column added since, here, after its `create table`.
-- tests/upgrade.rs builds the first shape of every table and checks that a
-- migration over it matches a fresh schema.
alter table spawn_grants add column if not exists scope text not null default 'all';


create or replace function spawn_grant_matches(p_pattern text, p_agent text)
returns boolean language sql immutable as $$
    select p_pattern = '*'
        or p_pattern = p_agent
        or (right(p_pattern, 1) = '*'
            and left(p_agent, length(p_pattern) - 1) = left(p_pattern, length(p_pattern) - 1))
$$;

create or replace function spawn_submit(
    p_principal text,
    p_key       text,
    p_agent     text,
    p_session   text,
    p_action    jsonb
) returns table (out_id bigint) language plpgsql as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    -- The id is taken under the session's L3 lock (1399957401, hashtext(p_session)),
    -- held to commit: a session's commands commit in id order, which `spawn_claim`
    -- relies on (`o.session_id = c.session_id and o.id < c.id`). Only a caller
    -- that would wait looks for an already committed key first; a first
    -- submission still in flight uses the conflict path below.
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
    insert into spawn_commands
        (principal, idempotency_key, agent_id, session_id, action, state, created_at_ms)
    values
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

    perform spawn_append_trusted(
        p_agent, p_session, null, 'gateway', 'cmd_' || v_id || ':accepted',
        jsonb_build_object('name', 'command.accepted',
                           'detail', jsonb_build_object('command_id', v_id)));

    return query select v_id;
end $$;

-- The first version returned no principal; newer adds out_created_at_ms.
drop function if exists spawn_claim(text, bigint);
create or replace function spawn_claim(
    p_worker text,
    p_ttl_ms bigint
) returns table (
    out_id            bigint,
    out_attempt       integer,
    out_agent         text,
    out_session       text,
    out_action        jsonb,
    out_principal     text,
    out_created_at_ms bigint
) language plpgsql as $$
declare
    v_active_total integer;
    v_inserted     integer;
begin
    perform spawn_lock_migrate_shared();
    select t.shard_total into v_active_total
    from spawn_shard_topology t
    where t.singleton;

    if v_active_total is not null and v_active_total <> 1 then
        raise exception 'Bridge claim shard total 1 conflicts with active shard topology %',
                        v_active_total
            using errcode = '23P01';
    end if;

    if v_active_total is null then
        insert into spawn_shard_topology (singleton, shard_total, updated_at_ms)
        values (true, 1, spawn_now_ms())
        on conflict (singleton) do nothing;
        get diagnostics v_inserted = row_count;

        select t.shard_total into v_active_total
        from spawn_shard_topology t
        where t.singleton
        for update;

        if v_active_total is distinct from 1 then
            raise exception 'Bridge claim shard total 1 conflicts with active shard topology %',
                            v_active_total
                using errcode = '23P01';
        end if;

        if v_inserted > 0 then
            update spawn_commands c
            set shard_total = 1,
                shard_index = 0
            where c.state not in ('finished', 'failed', 'cancelled')
              and (c.shard_total is distinct from 1
                   or c.shard_index is distinct from 0);
        end if;
    end if;

    -- One command per session at a time: nothing earlier in the session
    -- may be unfinished, but an input that waits for its turn (the Bridge
    -- recorded its `command.step` `waiting`, keyed `cmd_<id>:waiting`): it
    -- holds nothing behind it. A stop, a discard, a resume or a key behind
    -- it is handled at once, and an input behind it is claimed and kept behind it
    -- by the Bridge (typed after it, or refused while it waits). An
    -- unfinished input that does not wait still holds everything. "Earlier"
    -- is id order, which is commit order because `spawn_submit` takes its id
    -- under the append lock.
    return query
    with candidate as (
        select c.id
        from spawn_commands c
        where c.state not in ('finished', 'failed', 'cancelled')
          and (c.lease_until_ms is null or c.lease_until_ms <= spawn_now_ms())
          and not exists (
              select 1 from spawn_commands o
              where o.session_id = c.session_id
                and o.state not in ('finished', 'failed', 'cancelled')
                and o.id < c.id
                and not exists (
                    select 1 from spawn_events w
                    where w.session_id = o.session_id and w.source = 'bridge'
                      and w.source_event_id = 'cmd_' || o.id || ':waiting')
          )
        order by c.id
        for update skip locked
        limit 1
    )
    update spawn_commands c
    set lease_worker = p_worker,
        lease_attempt = c.lease_attempt + 1,
        lease_until_ms = spawn_now_ms() + p_ttl_ms
    from candidate
    where c.id = candidate.id
    returning c.id, c.lease_attempt, c.agent_id, c.session_id, c.action, c.principal, c.created_at_ms;
end $$;

-- Deterministic 64-bit unsigned FNV-1a shard index matching Rust's
-- `spawn_core::port::BridgeShard::index_and_total` / `owns_session`.
drop function if exists spawn_fnv1a_shard_index(text, integer);
create or replace function spawn_fnv1a_shard_index(
    p_session text,
    p_total   integer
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
    if p_session is null
       or p_total is null
       or p_total < 1
       or p_total > 65535 then
        raise exception 'invalid shard check (% for session %)',
                        p_total, p_session
            using errcode = '22023';
    end if;

    v_bytes := convert_to(p_session, 'UTF8');
    v_len := octet_length(v_bytes);
    for v_i in 0 .. v_len - 1 loop
        v_lo := v_lo # get_byte(v_bytes, v_i)::bigint;
        -- 64-bit unsigned FNV-1a prime 0x0100_0000_01b3 = (1 << 40) + 435.
        v_lo_prod := v_lo * 435::bigint;
        v_carry := v_lo_prod >> 32;
        v_new_hi := (v_hi * 435::bigint
                     + ((v_lo & 16777215::bigint) << 8)
                     + v_carry) & 4294967295::bigint;
        v_lo := v_lo_prod & 4294967295::bigint;
        v_hi := v_new_hi;
    end loop;

    v_mod := ((v_hi % p_total::bigint) * (4294967296::bigint % p_total::bigint)
              + (v_lo % p_total::bigint)) % p_total::bigint;
    return v_mod::integer;
end
$$;

-- Deterministic 64-bit unsigned FNV-1a shard ownership matching Rust's
-- `spawn_core::port::BridgeShard::owns_session` bit-for-bit across all UTF-8
-- session IDs and u16 partition specs.
drop function if exists spawn_fnv1a_shard_owns(text, integer, integer);
create or replace function spawn_fnv1a_shard_owns(
    p_session text,
    p_index   integer,
    p_total   integer
) returns boolean language plpgsql immutable as $$
begin
    if p_session is null
       or p_total is null
       or p_index is null
       or p_total < 1
       or p_total > 65535
       or p_index < 0
       or p_index >= p_total then
        raise exception 'invalid shard check (%/% for session %)',
                        p_index, p_total, p_session
            using errcode = '22023';
    end if;

    return spawn_fnv1a_shard_index(p_session, p_total) = p_index;
end
$$;

-- Tag inserted commands with the schema's active `(shard_total, shard_index)`
-- so `spawn_commands_open_shard` indexes new commands immediately.
create or replace function spawn_commands_tag_shard_fn()
returns trigger language plpgsql as $$
declare
    v_total integer;
begin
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

drop trigger if exists spawn_commands_tag_shard on spawn_commands;
create trigger spawn_commands_tag_shard
    before insert on spawn_commands
    for each row execute function spawn_commands_tag_shard_fn();

-- Register a live worker's shard assignment at Bridge startup (`recover`),
-- rejecting mixed `shard_total` when other live workers exist and rejecting
-- duplicate live partition slots (`shard_total > 1`). Clean resharding to a new
-- `shard_total` is allowed once zero other live workers hold session locks.
drop function if exists spawn_register_bridge_shard(text, integer, integer, integer);
create or replace function spawn_register_bridge_shard(
    p_worker      text,
    p_shard_index integer,
    p_shard_total integer,
    p_lock_key    integer
) returns void language plpgsql as $$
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
    if p_shard_total is null
       or p_shard_index is null
       or p_shard_total < 1
       or p_shard_total > 65535
       or p_shard_index < 0
       or p_shard_index >= p_shard_total then
        raise exception 'invalid shard partition %/%', p_shard_index, p_shard_total
            using errcode = '22023';
    end if;

    v_now := spawn_now_ms();

    -- Acquire topology row lock via singleton PK before touching spawn_bridge_shards
    -- so concurrent registrations/claims never invert row lock order.
    insert into spawn_shard_topology (singleton, shard_total, updated_at_ms)
    values (true, p_shard_total, v_now)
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
        where l.database = v_db_oid
          and l.locktype = 'advisory'
          and l.classid = 1399957338::oid
          and l.objsubid = 2
          and l.granted
          and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                      then 4294967296 else 0 end)::integer = s.lock_key
    );

    select count(*) into v_live_count
    from spawn_bridge_shards s
    where s.worker <> p_worker;

    if v_inserted > 0 then
        update spawn_commands c
        set shard_total = p_shard_total,
            shard_index = spawn_fnv1a_shard_index(c.session_id, p_shard_total)
        where c.state not in ('finished', 'failed', 'cancelled')
          and (c.shard_total is distinct from p_shard_total
               or c.shard_index is distinct from spawn_fnv1a_shard_index(c.session_id, p_shard_total));
    elsif v_active_total is distinct from p_shard_total then
        if v_live_count > 0 then
            raise exception 'Bridge shard total % conflicts with active shard topology %',
                            p_shard_total, v_active_total
                using errcode = '23P01';
        end if;
        update spawn_shard_topology
        set shard_total = p_shard_total,
            updated_at_ms = v_now
        where singleton;

        update spawn_commands c
        set shard_total = p_shard_total,
            shard_index = spawn_fnv1a_shard_index(c.session_id, p_shard_total)
        where c.state not in ('finished', 'failed', 'cancelled')
          and (c.shard_total is distinct from p_shard_total
               or c.shard_index is distinct from spawn_fnv1a_shard_index(c.session_id, p_shard_total));
    end if;

    if p_shard_total > 1
       and exists (
           select 1
           from spawn_bridge_shards s
           where s.shard_total = p_shard_total
             and s.shard_index = p_shard_index
             and s.worker <> p_worker
       ) then
        raise exception 'Bridge shard %/% is already owned by a live worker',
                        p_shard_index, p_shard_total
            using errcode = '23P01';
    end if;

    insert into spawn_bridge_shards (worker, shard_index, shard_total, lock_key, registered_ms)
    values (p_worker, p_shard_index, p_shard_total, p_lock_key, v_now)
    on conflict (worker) do update
    set shard_index = excluded.shard_index,
        shard_total = excluded.shard_total,
        lock_key = excluded.lock_key,
        registered_ms = excluded.registered_ms,
        checked_ms = null,
        checked_pid = null,
        checked_backend_start = null,
        checked_executions = null;
end
$$;

drop function if exists spawn_unregister_bridge_shard(text);
create or replace function spawn_unregister_bridge_shard(p_worker text)
returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    delete from spawn_bridge_shards where worker = p_worker;
end
$$;

-- Live shard coverage verified against granted PostgreSQL session advisory locks.
drop function if exists spawn_shard_coverage();
create or replace function spawn_shard_coverage()
returns table (
    out_total   integer,
    out_present integer[]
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
    select
        v_total,
        coalesce(
            (
                select array_agg(distinct s.shard_index order by s.shard_index)
                from spawn_bridge_shards s
                where s.shard_total = v_total
                  and exists (
                      select 1
                      from pg_locks l
                      where l.database = v_db_oid
                        and l.locktype = 'advisory'
                        and l.classid = 1399957338::oid
                        and l.objsubid = 2
                        and l.granted
                        and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                                    then 4294967296 else 0 end)::integer = s.lock_key
                  )
            ),
            '{}'::integer[]
        );
end
$$;

-- Owner-only shard-filtered claim: leases the oldest claimable command whose
-- session belongs to shard `(p_shard_index, p_shard_total)` via partial index
-- `spawn_commands_open_shard`, without touching or scanning foreign shards.
drop function if exists spawn_claim_shard(text, bigint, integer, integer);
create or replace function spawn_claim_shard(
    p_worker      text,
    p_ttl_ms      bigint,
    p_shard_index integer,
    p_shard_total integer
) returns table (
    out_id            bigint,
    out_attempt       integer,
    out_agent         text,
    out_session       text,
    out_action        jsonb,
    out_principal     text,
    out_created_at_ms bigint
) language plpgsql security definer as $$
declare
    v_active_total integer;
    v_inserted     integer;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner claims sharded commands' using errcode = '42501';
    end if;
    if p_shard_total is null
       or p_shard_index is null
       or p_shard_total < 1
       or p_shard_total > 65535
       or p_shard_index < 0
       or p_shard_index >= p_shard_total then
        raise exception 'invalid shard partition %/%', p_shard_index, p_shard_total
            using errcode = '22023';
    end if;

    select t.shard_total into v_active_total
    from spawn_shard_topology t
    where t.singleton;

    if v_active_total is not null and v_active_total <> p_shard_total then
        raise exception 'Bridge claim shard total % conflicts with active shard topology %',
                        p_shard_total, v_active_total
            using errcode = '23P01';
    end if;

    if v_active_total is null then
        insert into spawn_shard_topology (singleton, shard_total, updated_at_ms)
        values (true, p_shard_total, spawn_now_ms())
        on conflict (singleton) do nothing;
        get diagnostics v_inserted = row_count;

        select t.shard_total into v_active_total
        from spawn_shard_topology t
        where t.singleton
        for update;

        if v_active_total is distinct from p_shard_total then
            raise exception 'Bridge claim shard total % conflicts with active shard topology %',
                            p_shard_total, v_active_total
                using errcode = '23P01';
        end if;

        if v_inserted > 0 then
            update spawn_commands c
            set shard_total = p_shard_total,
                shard_index = spawn_fnv1a_shard_index(c.session_id, p_shard_total)
            where c.state not in ('finished', 'failed', 'cancelled')
              and (c.shard_total is distinct from p_shard_total
                   or c.shard_index is distinct from spawn_fnv1a_shard_index(c.session_id, p_shard_total));
        end if;
    end if;

    return query
    with candidate as (
        select c.id
        from spawn_commands c
        where c.state not in ('finished', 'failed', 'cancelled')
          and c.shard_total = p_shard_total
          and c.shard_index = p_shard_index
          and (c.lease_until_ms is null or c.lease_until_ms <= spawn_now_ms())
          and not exists (
              select 1 from spawn_commands o
              where o.session_id = c.session_id
                and o.state not in ('finished', 'failed', 'cancelled')
                and o.id < c.id
                and not exists (
                    select 1 from spawn_events w
                    where w.session_id = o.session_id and w.source = 'bridge'
                      and w.source_event_id = 'cmd_' || o.id || ':waiting')
          )
        order by c.id
        for update skip locked
        limit 1
    )
    update spawn_commands c
    set lease_worker = p_worker,
        lease_attempt = c.lease_attempt + 1,
        lease_until_ms = spawn_now_ms() + p_ttl_ms
    from candidate
    where c.id = candidate.id
    returning c.id, c.lease_attempt, c.agent_id, c.session_id, c.action, c.principal, c.created_at_ms;
end
$$;

-- Leave a claimed command unfinished and claimable again in `p_ms`: an
-- input that waits for its turn. A lease that is no longer this attempt's
-- changes nothing. Returns whether it released.
create or replace function spawn_release(
    p_command bigint,
    p_attempt integer,
    p_ms      bigint
) returns boolean language plpgsql as $$
declare
    v_released boolean;
begin
    perform spawn_lock_migrate_shared();
    update spawn_commands c
       set lease_until_ms = spawn_now_ms() + greatest(p_ms, 0)
     where c.id = p_command
       and c.state not in ('finished', 'failed', 'cancelled')
       and c.lease_attempt = p_attempt
    returning true into v_released;
    return coalesce(v_released, false);
end $$;

create or replace function spawn_finish(
    p_command   bigint,
    p_attempt   integer,
    p_succeeded boolean,
    p_error     text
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

    -- Non-human failed commands transition to 'failed' (#108/#109); human
    -- commands keep state = 'finished' so mission news/human history views stay intact.
    update spawn_commands c
        set state = case
                when p_succeeded then 'finished'
                when v_principal = 'human' then 'finished'
                else 'failed'
            end,
            succeeded = p_succeeded,
            error = p_error,
            finished_at_ms = spawn_now_ms()
        where c.id = p_command;

    perform spawn_append(
        v_agent, v_session, null, 'gateway', 'cmd_' || p_command || ':finished',
        jsonb_build_object('name', 'command.finished',
            'detail', jsonb_build_object(
                'command_id', p_command,
                'succeeded', p_succeeded,
                'error', p_error)));

    return 'done';
end $$;

create or replace function spawn_cancel(
    p_command bigint,
    p_attempt integer,
    p_reason  text
) returns text language plpgsql as $$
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

    select c.state, c.lease_attempt, c.agent_id, c.session_id
        into v_state, v_attempt, v_agent, v_session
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

    update spawn_commands c
        set state = 'cancelled',
            succeeded = null,
            error = p_reason,
            finished_at_ms = spawn_now_ms()
        where c.id = p_command;

    perform spawn_append(
        v_agent, v_session, null, 'gateway', 'cmd_' || p_command || ':finished',
        jsonb_build_object('name', 'command.finished',
            'detail', jsonb_build_object(
                'command_id', p_command,
                'succeeded', false,
                'error', 'cancelled: ' || coalesce(p_reason, ''))));

    return 'done';
end $$;

create or replace view agent_commands as
select c.id, c.agent_id, c.session_id, c.idempotency_key, c.action, c.created_at_ms
from spawn_commands c;

create or replace function spawn_gateway_insert() returns trigger
language plpgsql security definer as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    if not exists (
        select 1 from spawn_grants g
        where g.principal = spawn_principal()
          and g.scope = 'all'
          and spawn_grant_matches(g.agent_id, new.agent_id)
    ) then
        raise exception 'principal % has no grant for agent %', session_user, new.agent_id
            using errcode = '42501';
    end if;
    -- A session belongs to the agent that first used it: a grant for one
    -- agent must not reach another agent's session (the Bridge acts on the
    -- session, not the agent). This early answer names the pair; the append
    -- in `spawn_submit` is what holds it when two first submissions race.
    if exists (select 1 from spawn_agent_sessions s
                where s.session_id = new.session_id and s.agent_id <> new.agent_id) then
        raise exception 'session % belongs to another agent than %', new.session_id, new.agent_id
            using errcode = '42501';
    end if;
    if exists (select 1 from spawn_agent_sessions s
                where s.agent_id = new.agent_id and s.session_id <> new.session_id) then
        raise exception 'agent % has another session than %', new.agent_id, new.session_id
            using errcode = '42501';
    end if;

    select s.out_id into v_id
        from spawn_submit(spawn_principal(), new.idempotency_key, new.agent_id, new.session_id,
                          new.action) s;

    new.id := v_id;
    select c.created_at_ms into new.created_at_ms from spawn_commands c where c.id = v_id;
    return new;
end $$;

drop trigger if exists spawn_gateway_insert on agent_commands;
create trigger spawn_gateway_insert
    instead of insert on agent_commands
    for each row execute function spawn_gateway_insert();

create or replace view agent_state as
select
    p.session_id,
    p.agent_id,
    p.observation ->> 'state'      as state,
    p.observation ->> 'reason'     as reason,
    (p.observation ->> 'confidence')::float8 as confidence,
    (p.observation ->> 'based_on_seq')::bigint as based_on_seq,
    p.observation ->> 'judge'      as judge,
    p.observation_seq as session_seq,
    p.observation_at_ms as recorded_at_ms,
    p.observation_event_id as event_id,
    p.observation
from spawn_session_state p
where p.observation is not null;

create or replace view agent_timeline as
select
    e.session_id,
    e.session_seq,
    e.id,
    e.agent_id,
    e.execution_id,
    e.source,
    e.event_name,
    e.kind -> 'detail' as detail,
    e.recorded_at_ms
from spawn_events e
where e.source <> 'observer';

-- Judgements are read apart from the timeline: they describe the session
-- instead of being part of it.
create or replace view agent_judgements as
select
    e.session_id,
    e.session_seq,
    e.id as event_id,
    e.agent_id,
    e.kind -> 'detail' -> 'observation' ->> 'state'  as state,
    e.kind -> 'detail' -> 'observation' ->> 'reason' as reason,
    (e.kind -> 'detail' -> 'observation' ->> 'based_on_seq')::bigint as based_on_seq,
    e.kind -> 'detail' -> 'observation' as observation,
    e.recorded_at_ms
from spawn_events e
where e.event_name = 'observation.recorded';

create or replace view agent_tasks as
select
    c.id as command_id,
    c.agent_id,
    c.session_id,
    c.action ->> 'type' as action,
    c.state,
    c.lease_worker,
    c.lease_attempt,
    c.succeeded,
    c.error,
    c.created_at_ms,
    c.finished_at_ms,
    coalesce(c.action ->> 'prompt', c.action ->> 'text') as prompt,
    c.principal
from spawn_commands c;

create or replace view agent_executions as
select
    s.session_id,
    s.agent_id,
    s.execution_id,
    s.kind -> 'detail' ->> 'engine'    as engine,
    -- Always the execution's own terminal; records no longer name it.
    'spawn-' || s.execution_id         as terminal,
    s.kind -> 'detail' ->> 'workspace' as workspace,
    s.recorded_at_ms as started_at_ms,
    x.kind -> 'detail' ->> 'cause'     as cause,
    (x.kind -> 'detail' ->> 'exit_code')::integer as exit_code,
    x.recorded_at_ms as ended_at_ms,
    -- The execution ends only when the Bridge writes its own end event. An
    -- end from another source is an exit report of an old runner: runners
    -- now write SPAWN_EXIT_FILE, so only old executions have one.
    exists (
        select 1 from spawn_events r
        where r.event_name = 'execution.ended'
          and r.session_id = s.session_id
          and r.execution_id = s.execution_id
          and r.source <> 'bridge'
    ) as exit_reported,
    x.recorded_at_ms - s.recorded_at_ms as duration_ms,
    (s.kind -> 'detail' ->> 'command_id')::bigint as command_id,
    -- Columns added after the first are appended here, never inserted:
    -- `create or replace view` keeps every existing column in place, so a
    -- live database refuses a new one in the middle (42P16).
    -- The signal that killed the engine, when one did (the runner writes it
    -- beside the exit status; the Bridge records it). Null for an exit.
    (x.kind -> 'detail' ->> 'signal')::integer as signal,
    -- What the Bridge saw when no runner of its own ran the execution any
    -- more; null for an exit or a stop of a running engine.
    x.kind -> 'detail' ->> 'evidence' as evidence,
    -- What the engine was launched with, no secret in it (issue #79,
    -- `LaunchSummary`): the relay's scheme, host and port, the main and
    -- small models the inline settings pin, the engine's own Claude Code
    -- directory. Only these keys are read, whatever else a record holds;
    -- null for a start on Claude Code's own settings in `~/.claude`, and
    -- for records made before it was kept.
    case when jsonb_typeof(s.kind -> 'detail' -> 'launch') = 'object' then
        nullif(jsonb_strip_nulls(jsonb_build_object(
            'relay_url',   s.kind -> 'detail' -> 'launch' ->> 'relay_url',
            'model',       s.kind -> 'detail' -> 'launch' ->> 'model',
            'small_model', s.kind -> 'detail' -> 'launch' ->> 'small_model',
            'config_dir',  s.kind -> 'detail' -> 'launch' ->> 'config_dir')), '{}'::jsonb)
    end as launch
from spawn_events s
left join lateral (
    select e.kind, e.recorded_at_ms
    from spawn_events e
    where e.event_name = 'execution.ended'
      and e.session_id = s.session_id
      and e.execution_id = s.execution_id
      and e.source = 'bridge'
    order by e.id
    limit 1
) x on true
where s.event_name = 'execution.started';

create or replace view agent_artifacts as
select
    e.session_id,
    e.agent_id,
    e.execution_id,
    e.kind -> 'detail' -> 'artifact' ->> 'project'  as project,
    e.kind -> 'detail' -> 'artifact' ->> 'branch'   as branch,
    e.kind -> 'detail' -> 'artifact' ->> 'commit'   as commit_id,
    e.kind -> 'detail' ->> 'reason'                 as reason,
    e.session_seq,
    e.recorded_at_ms
from spawn_events e
where e.event_name = 'artifact.committed';

create or replace view agent_relations as
select
    e.session_id,
    e.agent_id,
    e.kind -> 'detail' ->> 'parent_session_id' as parent_session_id,
    e.recorded_at_ms
from spawn_events e
where e.event_name = 'session.linked';

-- One row per (session, ancestor). Depth 1 is the parent.
-- ponytail: the depth cap of 64 stops a link cycle; reject cycles at write
-- time if a deeper tree appears.
create or replace view agent_lineage as
with recursive parent as (
    select distinct on (r.session_id) r.session_id, r.agent_id, r.parent_session_id
    from agent_relations r
    order by r.session_id, r.recorded_at_ms desc
), chain (session_id, agent_id, ancestor_session_id, depth) as (
    select p.session_id, p.agent_id, p.parent_session_id, 1
    from parent p
    union all
    select c.session_id, c.agent_id, p.parent_session_id, c.depth + 1
    from chain c
    join parent p on p.session_id = c.ancestor_session_id
    where c.depth < 64
)
select session_id, agent_id, ancestor_session_id, depth from chain;

-- Events of one command: its gateway events and every event of the
-- execution it created.
create or replace view agent_task_events as
select
    coalesce((e.kind -> 'detail' ->> 'command_id')::bigint,
             (s.kind -> 'detail' ->> 'command_id')::bigint) as command_id,
    e.session_id,
    e.agent_id,
    e.session_seq,
    e.id as event_id,
    e.execution_id,
    e.event_name,
    e.recorded_at_ms
from spawn_events e
left join spawn_events s
    on s.event_name = 'execution.started'
   and s.session_id = e.session_id
   and s.execution_id = e.execution_id
where e.event_name in ('command.accepted', 'command.finished') or s.id is not null;

-- Tool calls started and not completed or failed, in executions the Bridge
-- has not ended.
create or replace view agent_open_tools as
select
    s.session_id,
    s.agent_id,
    s.execution_id,
    s.kind -> 'detail' ->> 'tool_use_id' as tool_use_id,
    s.kind -> 'detail' ->> 'tool_name'   as tool_name,
    s.session_seq,
    s.recorded_at_ms as started_at_ms
from spawn_events s
where s.event_name = 'tool.started'
  and not exists (
      select 1 from spawn_events c
      where c.session_id = s.session_id
        and c.event_name in ('tool.completed', 'tool.failed')
        and c.kind -> 'detail' ->> 'tool_use_id' = s.kind -> 'detail' ->> 'tool_use_id'
  )
  and not exists (
      select 1 from spawn_events x
      where x.session_id = s.session_id
        and x.event_name = 'execution.ended'
        and x.source = 'bridge'
        and x.execution_id = s.execution_id
  );

-- Background jobs (a Bash `run_in_background`, a Monitor, a background
-- Agent) an execution started and that have not ended, in executions the
-- Bridge has not ended: an execution's end closes its jobs, and a resume is
-- a new execution. The Bridge reads both records from the engine's
-- transcript (`job.started`, `job.ended`). An Agent can run again under its
-- id (resumed by a message), so a job is open when its latest start has no
-- later end: the row is that start, with no later start or end of the id.
create or replace view agent_open_jobs as
select
    s.session_id,
    s.agent_id,
    s.execution_id,
    s.id as event_id,
    s.kind -> 'detail' ->> 'job_id' as job_id,
    s.kind -> 'detail' ->> 'kind'   as job_kind,
    s.session_seq,
    s.recorded_at_ms as started_at_ms
from spawn_events s
where s.event_name = 'job.started'
  and not exists (
      select 1 from spawn_events e
      where e.session_id = s.session_id
        and e.event_name in ('job.started', 'job.ended')
        and e.kind -> 'detail' ->> 'job_id' = s.kind -> 'detail' ->> 'job_id'
        and e.session_seq > s.session_seq
  )
  and not exists (
      select 1 from spawn_events x
      where x.session_id = s.session_id
        and x.event_name = 'execution.ended'
        and x.source = 'bridge'
        and x.execution_id = s.execution_id
  );

-- Position of the log per session. This is not judgement lag; see
-- docs/view-architecture.md section 4.1.
create or replace view agent_freshness as
select p.session_id, p.agent_id, p.last_session_seq, p.last_event_id,
       p.last_event_at_ms, p.event_count
from spawn_session_state p;

-- One row per session: the latest judgement and the latest execution.
create or replace view agent_status as
select
    p.session_id,
    p.agent_id,
    p.observation ->> 'state'  as state,
    p.observation ->> 'reason' as reason,
    p.observation_seq,
    p.last_session_seq,
    p.last_event_at_ms,
    x.execution_id,
    x.engine,
    x.started_at_ms,
    x.ended_at_ms,
    x.exit_reported,
    x.execution_id is not null and x.ended_at_ms is null as live,
    -- Appended (42P16): the latest execution's launch summary.
    x.launch
from spawn_session_state p
left join lateral (
    select a.execution_id, a.engine, a.started_at_ms, a.ended_at_ms, a.exit_reported, a.launch
    from agent_executions a
    where a.session_id = p.session_id
    order by a.started_at_ms desc, a.execution_id desc
    limit 1
) x on true;

-- The raw tables, the projection and the views stay with the owner. Readers
-- go through the grant-filtered `spawn_read_*` functions below; the gateway
-- trigger runs as the owner and checks `session_user` against `spawn_grants`.
-- The revoke on the views also removes the public select of older schemas.
revoke all on spawn_events, spawn_commands, spawn_shard_topology, spawn_bridge_shards, spawn_grants, spawn_session_state, spawn_agent_sessions
    from public;
revoke select on agent_state, agent_status, agent_timeline, agent_judgements, agent_tasks,
    agent_task_events, agent_executions, agent_artifacts, agent_relations,
    agent_lineage, agent_open_tools, agent_open_jobs, agent_freshness
    from public;
grant insert on agent_commands to public;
-- No select, not even of `id` (older schemas granted it for RETURNING):
-- that would list every command's id. A caller learns the id of the command
-- it made from `spawn_gateway_submit` below.
revoke select on agent_commands from public;
revoke select (id) on agent_commands from public;

-- Submit through the gateway and return the command made: a new one, or
-- the one an earlier call of this principal with this key made. The
-- trigger checks `session_user`'s grants, which SECURITY DEFINER keeps.
create or replace function spawn_gateway_submit(p_agent text, p_session text, p_key text,
                                                p_action jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    insert into agent_commands (agent_id, session_id, idempotency_key, action)
    values (p_agent, p_session, p_key, p_action)
    returning id into v_id;
    return v_id;
end $$;

revoke execute on function spawn_append(text, text, text, text, text, jsonb) from public;
revoke execute on function spawn_append_trusted(text, text, text, text, text, jsonb) from public;
revoke execute on function spawn_session_fold(text) from public;
revoke execute on function spawn_submit(text, text, text, text, jsonb) from public;
revoke execute on function spawn_claim(text, bigint) from public;
revoke execute on function spawn_fnv1a_shard_index(text, integer) from public;
revoke execute on function spawn_fnv1a_shard_owns(text, integer, integer) from public;
revoke execute on function spawn_commands_tag_shard_fn() from public;
revoke execute on function spawn_register_bridge_shard(text, integer, integer, integer) from public;
revoke execute on function spawn_unregister_bridge_shard(text) from public;
revoke execute on function spawn_shard_coverage() from public;
revoke execute on function spawn_claim_shard(text, bigint, integer, integer) from public;
revoke execute on function spawn_release(bigint, integer, bigint) from public;
revoke execute on function spawn_finish(bigint, integer, boolean, text) from public;
revoke execute on function spawn_cancel(bigint, integer, text) from public;

-- A security definer function must not resolve names through the caller's
-- search_path, or a caller's temporary table could stand in for
-- `spawn_grants`. Pin the schema the migration runs in, temp schema last.
do $$
begin
    execute format(
        'alter function spawn_gateway_insert() set search_path = %I, pg_temp',
        current_schema()
    );
    execute format(
        'alter function spawn_gateway_submit(text, text, text, jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute format(
        'alter function spawn_claim_shard(text, bigint, integer, integer) set search_path = %I, pg_temp',
        current_schema()
    );
end
$$;

-- Grant-filtered readers: `spawn_read_<view>()` for the views that list
-- sessions, `spawn_read_<view>(session_id)` for per-session views. Each
-- returns the rows whose agent the caller's principal (spawn_principal)
-- holds a grant for, and every row to the owner (the role these functions
-- run as).
do $$
declare
    v_view text;
    v_filter constant text :=
        '(session_user = current_user or exists (select 1 from spawn_grants g'
        ' where g.principal = spawn_principal()'
        ' and spawn_grant_matches(g.agent_id, r.agent_id)))';
begin
    foreach v_view in array array['state', 'status', 'tasks', 'freshness'] loop
        execute format(
            'create or replace function spawn_read_%1$s() returns setof agent_%1$s'
            ' language sql stable security definer set search_path = %2$I, pg_temp'
            ' as $f$ select r.* from agent_%1$s r where %3$s $f$',
            v_view, current_schema(), v_filter);
    end loop;
    foreach v_view in array array['timeline', 'judgements'] loop
        execute format(
            'create or replace function spawn_read_%1$s(p_session text) returns setof agent_%1$s'
            ' language sql stable security definer set search_path = %2$I, pg_temp'
            ' as $f$ select r.* from agent_%1$s r where r.session_id = p_session and %3$s $f$',
            v_view, current_schema(), v_filter);
    end loop;
end
$$;

-- Readers nothing calls are not kept.
drop function if exists spawn_read_relations();
drop function if exists spawn_read_executions(text);
drop function if exists spawn_read_artifacts(text);
drop function if exists spawn_read_task_events(text);
drop function if exists spawn_read_lineage(text);
drop function if exists spawn_read_open_tools(text);

-- `spawn_terminal`, a login for engine terminals to append their own
-- events, is unused: an existing one may not log in. Roles are the
-- cluster's, so a migration writes one only when it has to: migrations of
-- other databases run at the same time and would collide on the row.
do $$
begin
    if exists (select 1 from pg_roles where rolname = 'spawn_terminal' and rolcanlogin) then
        alter role spawn_terminal nologin;
    end if;
end
$$;

-- The logins from before they were per database (`spawn_supervisor`,
-- `spawn_reader`, `spawn_terminal`, one per cluster) lose everything they
-- were granted here, and act as nobody (spawn_principal). They may still
-- log in, with a password an earlier install set (a fixed one, or one
-- derived from that install's owner password): another database on the
-- cluster may still use them, so only a human drops them.
do $$
declare
    v_role text;
begin
    foreach v_role in array array['spawn_supervisor', 'spawn_reader', 'spawn_terminal'] loop
        if exists (select 1 from pg_roles where rolname = v_role) then
            execute format('revoke all on all tables in schema %I from %I', current_schema(), v_role);
            execute format('revoke all on all sequences in schema %I from %I',
                           current_schema(), v_role);
            execute format('revoke all on all functions in schema %I from %I',
                           current_schema(), v_role);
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
                              'other database on the cluster uses it',
                              v_role, spawn_login_role(v_role);
            end if;
        end if;
    end loop;
end
$$;

-- A restricted login of this database: created without login (a migration
-- with the owner's password gives it one, PostgresStore::migrate), with a
-- random salt in its comment that its password derives from, and the right
-- to connect and to see the schema.
do $$
declare
    v_base text;
    v_role text;
begin
    foreach v_base in array array['spawn_supervisor', 'spawn_reader', 'spawn_human'] loop
        v_role := spawn_login_role(v_base);
        if not exists (select 1 from pg_roles where rolname = v_role) then
            execute format('create role %I nologin', v_role);
        end if;
        if coalesce(shobj_description((select oid from pg_roles where rolname = v_role),
                                      'pg_authid'), '') !~ '^spawn login salt [0-9a-f]{64}$' then
            execute format('comment on role %I is %L', v_role,
                           'spawn login salt '
                           || replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''));
        end if;
        -- The database's row is the cluster's too: granted once.
        if not exists (select 1 from pg_database d cross join lateral aclexplode(d.datacl) a
                        where d.datname = current_database() and a.privilege_type = 'CONNECT'
                          and a.grantee = (select oid from pg_roles where rolname = v_role)) then
            execute format('grant connect on database %I to %I', current_database(), v_role);
        end if;
        execute format('grant usage on schema %I to %I', current_schema(), v_role);
    end loop;
end
$$;

-- A migration without the owner's password turns this database's logins
-- off (PostgresStore::migrate): their passwords derive from the owner's, so
-- none can be set, and one an earlier migration set must not outlive it.
create or replace function spawn_logins_off() returns void
language plpgsql as $$
declare
    v_role text;
begin
    foreach v_role in array array[spawn_login_role('spawn_supervisor'),
                                  spawn_login_role('spawn_reader'),
                                  spawn_login_role('spawn_human')] loop
        execute format('alter role %I with nologin password null', v_role);
    end loop;
    raise warning 'the database URL has no owner password: logins %, % and % are off (no login, '
                  'no password) until a migration with the owner''s password',
                  spawn_login_role('spawn_supervisor'), spawn_login_role('spawn_reader'),
                  spawn_login_role('spawn_human');
end $$;
revoke execute on function spawn_logins_off() from public;

-- The supervisor's terminal connects with its login. It reads the fleet
-- and submits commands through the `agent_commands` gateway, which records
-- `spawn_supervisor` as the principal and allows only the agents its grants
-- name; it decides missions through the checked mission functions. It
-- writes no events, claims or finishes no commands.
do $$
begin
    execute format('revoke execute on function spawn_append(text, text, text, text, text, jsonb) '
                   'from %I', spawn_login_role('spawn_supervisor'));
end
$$;

insert into spawn_grants (principal, agent_id, scope) values
    ('spawn_supervisor', '*', 'read'),
    ('spawn_supervisor', 'agent_worker_*', 'all')
on conflict (principal, agent_id) do nothing;

-- A person's idempotency key answers with its first command only for the
-- request that made it: the same session and the same action (GitHub #16
-- item 8). `spawn_submit` returns the command of `(principal, key)` whatever
-- session and action it was made for, so a key one session's input used,
-- sent again for another session or with other text, was answered with that
-- first command: the page read success and the second session got nothing.
-- `p_id` is the command `spawn_submit` returned (or the one found) for
-- `p_key`: returned when it is this request's, refused otherwise with
-- SQLSTATE 23505, which the page answers 409, and nothing is recorded. The
-- refusal names no session and no text: the `spawn_human` login reads
-- nothing. Checked after `spawn_submit`, under its lock, so two first uses
-- of one key that race are told apart too. No row changes: commands made
-- before this keep their keys and replay as before for their own request.
create or replace function spawn_human_replay(p_id bigint, p_key text, p_session text,
                                              p_action jsonb)
returns bigint language plpgsql as $$
begin
    if not exists (select 1 from spawn_commands c
                    where c.id = p_id and c.principal = 'human'
                      and c.session_id = p_session and c.action = p_action) then
        raise exception 'idempotency key % was already used for another input or key: send this one with a new key',
            quote_literal(p_key) using errcode = '23505';
    end if;
    return p_id;
end $$;

revoke execute on function spawn_human_replay(bigint, text, text, jsonb) from public;

-- A person's input from the web page (`spawn serve`, `POST
-- /api/session/<id>/input`): the command `spawn submit --principal human
-- --agent <the session's agent> --session <id> --key <key> --action
-- '{"type":"input","text":<text>}'` makes, through the same `spawn_submit`
-- with the same idempotency rule (a repeated key of `human` returns the
-- first command and makes none), for the same session and text only: the
-- key of another session's input, or of other text, is refused
-- (`spawn_human_replay`, SQLSTATE 23505). Like every input of a person it waits for
-- the session's turn (crates/spawn-core/src/bridge.rs). The agent is the one
-- the session belongs to (`spawn_agent_sessions`): the caller cannot pair a
-- session with another agent. Returns the command, or null when no agent
-- has used the session. An input needs a running engine (objective 040): a
-- session with no live execution (it never ran one, or its latest ended) is
-- refused here with the reason (SQLSTATE 55000, which the page answers 409),
-- and records no command, so the person learns at once that it went nowhere;
-- a repeated key returns its first command even if the session stopped
-- since. (`spawn submit` is unchanged: it records the command, and the
-- Bridge fails it with the same reason.) Only the `spawn_human` login may
-- call it, and it may
-- call nothing else: it reads nothing (no grant), appends no event, and
-- submits no other action and as no other principal. The text is what a
-- person types: not blank, at most 8192 bytes (serve.rs `MAX_INPUT_TEXT`),
-- and no control character but tab and line ends (an escape or a C1 control
-- would reach the engine's terminal as keys, not as text).
create or replace function spawn_human_input(p_session text, p_key text, p_text text)
returns bigint language plpgsql security definer as $$
declare
    v_agent text;
    v_action jsonb;
    v_first bigint;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not type as a person (only the spawn_human login does)',
            session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'an input needs an idempotency key of 1 to 256 bytes, no control character'
            using errcode = '22023';
    end if;
    if coalesce(btrim(p_text, E' \t\r\n'), '') = '' then
        raise exception 'an input needs text' using errcode = '22023';
    end if;
    if octet_length(p_text) > 8192 then
        raise exception 'an input is at most 8192 bytes, not %', octet_length(p_text)
            using errcode = '22023';
    end if;
    if p_text ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
        raise exception 'an input holds no control character but tab and line ends'
            using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    select s.agent_id into v_agent from spawn_agent_sessions s where s.session_id = p_session;
    if v_agent is null then
        return null;
    end if;
    v_action := jsonb_build_object('type', 'input', 'text', p_text);
    -- A repeated key returns its first command even if the session stopped
    -- since (objective 040), for the same session and text only (#16 item 8).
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

do $$
begin
    execute format('alter function spawn_human_input(text, text, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_human_input(text, text, text) from public';
    execute format('grant execute on function spawn_human_input(text, text, text) to %I',
                   spawn_login_role('spawn_human'));
end
$$;

-- A person's key from the web page (`spawn serve`, `POST
-- /api/session/<id>/key`, backlog P1): the command `spawn submit --principal
-- human --agent <the session's agent> --session <id> --key <key> --action
-- '{"type":"key","key":<name>}'` makes, through the same `spawn_submit` with
-- the same idempotency rule, as its own action type and never text. The name
-- is one of the closed set (spawn-core's `NamedKey`): escape, up, down, left,
-- right, enter, y, n, and the digits of a numbered permission or selection
-- prompt, digit1 to digit9 (issue #91; the bare `1` to `9` name them
-- too, and the action stores the `digit<n>` name, so every stored key
-- parses). Returns the command, or null when no agent has used
-- the session. A key needs a running engine: a session with no live
-- execution is refused here with the reason (SQLSTATE 55000, which the page
-- answers 409), and records no command, since nothing reached an agent; a
-- repeated key returns its first command even if the session stopped since,
-- for the same session and name only (`spawn_human_replay`, SQLSTATE 23505
-- otherwise).
-- (The Bridge still fails, on the record, a key that loses the race against
-- the execution's end.) Only the `spawn_human` login may call it, beside
-- `spawn_human_input`.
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
        raise exception 'a key needs an idempotency key of 1 to 256 bytes, no control character'
            using errcode = '22023';
    end if;
    if p_name is null or (p_name not in ('escape', 'up', 'down', 'left', 'right', 'enter', 'y', 'n')
                          and p_name !~ '^(digit)?[1-9]$') then
        raise exception 'key % is not one of escape, up, down, left, right, enter, y, n, digit1 to digit9',
            coalesce(quote_literal(p_name), 'null') using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    select s.agent_id into v_agent from spawn_agent_sessions s where s.session_id = p_session;
    if v_agent is null then
        return null;
    end if;
    select c.id into v_first from spawn_commands c
     where c.principal = 'human' and c.idempotency_key = p_key;
    v_action := jsonb_build_object('type', 'key', 'key',
                                   case when p_name ~ '^[1-9]$' then 'digit' || p_name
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

do $$
begin
    execute format('alter function spawn_human_key(text, text, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_human_key(text, text, text) from public';
    execute format('grant execute on function spawn_human_key(text, text, text) to %I',
                   spawn_login_role('spawn_human'));
end
$$;

-- A person's message to the supervisor from the web page's Master Control
-- (`spawn serve`, `POST /api/master/message`, issue #91 P1a). Unlike
-- `spawn_human_input` it never refuses a supervisor that runs no
-- execution: a message to a stopped or idle supervisor wakes it and is
-- delivered after the wake. Everything is a command `spawn submit
-- --principal human` could make, to `session_supervisor` and its agent
-- (`agent_supervisor` when it never ran), through the same `spawn_submit`,
-- in this order, so the Bridge runs them in this order (`spawn_claim`: one
-- command per session at a time, in id order):
--   restart, while it runs: `{"type":"stop"}` (key `<key>:stop`), which
--     ends it with a checkpoint; it then runs no execution;
--   steer, while it runs: `{"type":"key","key":"escape"}` (key
--     `<key>:steer`), which interrupts the turn at once (Esc keeps the
--     native session's context), so the input is read next;
--   whenever it runs no execution, or a stop or discard not finished yet
--     will end the one it runs (any mode): the wake (key `<key>:wake`),
--     `{"type":"resume"}` when a native session is bound to resume
--     (`session.native_started`), else `{"type":"start"}` with a short
--     prompt and no charter, on the `engine`, `model` and `model_label` of
--     the session's newest start (each only when that start names it;
--     engine `claude` when there is none, so a Claude session's wake is
--     unchanged): after a cold start the dispatcher types the
--     charter in at the supervisor's first idle prompt, as after any start
--     that gave none (crate dispatch, `charter`). No wake is made when a
--     start or resume is already in flight after every unfinished stop and
--     discard (the liveness rule's, or an earlier message's): its id is
--     the wake then. A wake is never older than a stop ahead of it, so the
--     stop never ends the execution the wake begins;
--   always the input `{"type":"input","text":<text>,"tags":[...]}` (key
--     `<key>`), which waits for the turn as every person's input does. Its
--     tags are `master:<mode>` first, then `master-stop:<id>`,
--     `master-steer:<id>` and `master-wake:<id>` of the commands this
--     message made or took as its wake: the record of what it did, which a
--     repeat of the request is answered from.
-- auto and queue are the plain input (auto-woken); the tag says which.
-- Idempotent: the key's input made, the same request (same text and mode)
-- returns exactly the commands the first call answered and makes none;
-- another request under the key is refused (SQLSTATE 23505, which the
-- page answers 409). A key whose derived keys (`<key>:stop`, `:steer`,
-- `:wake`) another request already used is refused the same way, before
-- anything is made, so a message never takes an earlier command for its
-- own. The key is 1 to 240 bytes (its derived keys stay within 256;
-- spawn-postgres `MAX_MASTER_KEY_BYTES`), the text what a person types as
-- for `spawn_human_input`, the mode one of auto, steer, queue, restart
-- (null: auto; spawn-postgres `MasterMessageMode`). Returns `{command_id,
-- wake_command_id, stop_command_id, steer_command_id, session_id, mode,
-- principal, woke, replayed}`, ids null where none was made. Only the
-- `spawn_human` login may call it.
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
        raise exception 'a message needs an idempotency key of 1 to 240 bytes, no control character'
            using errcode = '22023';
    end if;
    if v_mode not in ('auto', 'steer', 'queue', 'restart') then
        raise exception 'mode % is not one of auto, steer, queue, restart', quote_literal(v_mode)
            using errcode = '22023';
    end if;
    if coalesce(btrim(p_text, E' \t\r\n'), '') = '' then
        raise exception 'a message needs text' using errcode = '22023';
    end if;
    if octet_length(p_text) > 8192 then
        raise exception 'a message is at most 8192 bytes, not %', octet_length(p_text)
            using errcode = '22023';
    end if;
    if p_text ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
        raise exception 'a message holds no control character but tab and line ends'
            using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- One message at a time decides on the supervisor's state: the L3 lock
    -- for session_supervisor that spawn_submit takes, held to commit.
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    select c.id, c.action, c.session_id into v_first, v_first_action, v_first_session
      from spawn_commands c
     where c.principal = 'human' and c.idempotency_key = p_key;
    if v_first is not null then
        -- The same request again: answered from the first call's record.
        if v_first_session is distinct from v_session
           or v_first_action ->> 'type' is distinct from 'input'
           or v_first_action ->> 'text' is distinct from p_text
           or v_first_action -> 'tags' ->> 0 is distinct from 'master:' || v_mode then
            raise exception 'idempotency key % was already used for another input or key: send this one with a new key',
                quote_literal(p_key) using errcode = '23505';
        end if;
        select max(substring(t from '^master-stop:([0-9]+)$')::bigint),
               max(substring(t from '^master-steer:([0-9]+)$')::bigint),
               max(substring(t from '^master-wake:([0-9]+)$')::bigint)
          into v_stop, v_steer, v_wake
          from jsonb_array_elements_text(coalesce(v_first_action -> 'tags', '[]'::jsonb)) t;
        return jsonb_build_object('command_id', v_first, 'wake_command_id', v_wake,
                                  'stop_command_id', v_stop, 'steer_command_id', v_steer,
                                  'session_id', v_session, 'mode', v_mode,
                                  'principal', 'human', 'woke', v_wake is not null,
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
    -- A stop or discard not finished yet ends the execution it runs: the
    -- message needs a wake after it.
    select max(c.id) into v_ahead from spawn_commands c
     where c.session_id = v_session and c.state not in ('finished', 'failed', 'cancelled')
       and c.action ->> 'type' in ('stop', 'discard');
    if v_ahead is not null then
        v_live := false;
    end if;
    if v_live and v_mode = 'restart' then
        select spawn_human_replay(s.out_id, p_key || ':stop', v_session,
                                  jsonb_build_object('type', 'stop')) into v_stop
          from spawn_submit('human', p_key || ':stop', v_agent, v_session,
                            jsonb_build_object('type', 'stop')) s;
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
           and c.action ->> 'type' in ('start', 'resume')
           and c.id > coalesce(v_ahead, 0)
         order by c.id desc limit 1;
        if v_wake is null then
            v_wake_action := case
                when exists (select 1 from spawn_events e
                              where e.session_id = v_session
                                and e.event_name = 'session.native_started')
                then jsonb_build_object('type', 'resume')
                -- A cold start runs the engine, model profile and model label
                -- of the session's newest start (Claude Code when it has
                -- none); a key that start left out stays out, so a Claude
                -- session's wake is what it always was.
                else (select jsonb_strip_nulls(jsonb_build_object(
                          'type', 'start',
                          'engine', coalesce(n.action ->> 'engine', 'claude'),
                          'model', n.action -> 'model',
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
            select spawn_human_replay(s.out_id, p_key || ':wake', v_session, v_wake_action)
              into v_wake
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

do $$
begin
    execute format('alter function spawn_human_master_message(text, text, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_human_master_message(text, text, text) from public';
    execute format('grant execute on function spawn_human_master_message(text, text, text) to %I',
                   spawn_login_role('spawn_human'));
end
$$;

-- Missions, tasks and residents (docs/fleet-architecture.md §3.2).
--
-- These tables are the fold of the control stream (§10.1 and
-- `spawn_control_apply` below), never written directly. Humans add missions
-- and approve residents; the supervisor decides tasks and reviews reports
-- through the checked functions; the dispatcher records deliveries and
-- reports as the owner.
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
    -- Landing (§10.3): a gate (a scenarios directory in the controller's
    -- checkout) lands the tasks' work on the source, after the supervisor's
    -- review (`review`) or on the gate alone (`gate`). `baseline` is where
    -- the last landing left the source's main; `halted` holds the reason a
    -- halt rule fired, until a human resumes the mission.
    gate            text,
    accept          text    not null default 'review' check (accept in ('review', 'gate')),
    budget          jsonb,
    baseline        text,
    halted          text,
    scenario_floor  integer not null default 0,
    gate_rejections integer not null default 0,
    gate_aborts     integer not null default 0,
    -- The latest infrastructure `aborted` verdict's retry due time (its record
    -- time plus the abort backoff 15/60/180 s): the integrator's gate_wait
    -- holds the task until it. Cleared by any verdict that ends the abort run.
    gate_abort_due_ms bigint,
    -- The gate's current run of `no_room` outcomes (TMPDIR short of room,
    -- scripts/disk.sh, or a check the integrator makes before a gate:
    -- disk, memory, the test database) on one task, `gate_room_task`: when the first and
    -- the latest were recorded, how many, and whether one of them escalated
    -- to the supervisor. No verdict on the work, so it counts toward no
    -- halt. A gate that judged (or aborted) ends the run, and so does its
    -- task leaving the gate (cancelled, aborted); a `no_room` on another
    -- task starts a new one.
    gate_room_task     bigint,
    gate_room_since_ms bigint,
    gate_room_last_ms  bigint,
    gate_room_waits    integer not null default 0,
    gate_room_escalated boolean not null default false,
    -- An objective mission (§10.4): `{"backlog": <dir>, "resident": <name>}`.
    objectives      jsonb,
    -- The gate's current run of `host_fault` outcomes (the gate failed
    -- because the host did: the test database), in a row across the
    -- mission: how many, the task the latest was about and when it is due to
    -- be judged again (the record's `due_ms`). No verdict on the work, so it
    -- counts toward no halt. `no_room` and `stale` leave the run; every
    -- other verdict, a landing and a resume end it.
    gate_host_faults integer not null default 0,
    gate_host_task   bigint,
    gate_host_due_ms bigint,
    -- The gate's current run of `host_fault` outcomes whose evidence is a
    -- base that disagreed with itself (objective 033: a scenario of the base
    -- exited 1 and then 0, before any candidate code ran), in a row across
    -- the mission: the record that makes it 3 carries `alert`, and every
    -- other one does not. No verdict on the work, so it counts toward no
    -- halt. `no_room` and `stale` leave the run; every other verdict
    -- (020's host faults included), a landing and a resume end it.
    gate_base_disagrees integer not null default 0,
    -- The objective of every rejection in the current run of
    -- `gate_rejections`, or null: no run, a rejection of another objective
    -- or of a task without one in it (design-halt-per-objective.md). A run
    -- of one objective's tasks yields that objective instead of halting the
    -- mission.
    gate_rejection_objective integer,
    -- The scenario file names (`*.sh`) the gate directory held at the
    -- gating that set `scenario_floor` (the latest `task.gated` at the floor
    -- since the last resume, its `scenario_names`), null without one.
    scenario_names jsonb,
    -- The halt the mission is in (null while it is not halted): its
    -- `mission.halted` record's event id and time, and `gone`, the scenarios
    -- a halt on the floor names (null for any other halt).
    halt_event      bigint,
    halt_at_ms      bigint,
    halt_gone       jsonb,
    -- Bounded automatic recovery of an abort-streak halt (PR self-heal): how
    -- many `mission.resumed(by='auto-recovery')` the current episode has
    -- taken (reset by any human/owner resume) and when the last one ran.
    auto_resume_count integer not null default 0 check (auto_resume_count >= 0),
    last_auto_resume_ms bigint,
    -- The owner's pause the mission is in (`spawn mission pause`, objective
    -- 099; null while it is not paused): its `mission.paused` record's event
    -- id, time and reason. While it holds, no objective is assigned to the
    -- mission, nothing is delivered to its workers and its resident is
    -- stopped. A pause is not a halt: the two are independent.
    pause_event     bigint,
    pause_at_ms     bigint,
    pause_reason    text,
    -- The mission's latest `mission.unpaused` record (event id and time),
    -- null while it is paused or was never paused: the dispatcher resumes
    -- the workers the pause stopped once per unpause.
    unpause_event   bigint,
    unpause_at_ms   bigint
);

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
    updated_at_ms bigint not null
);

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
    -- Landing: the commit the gate judged and its base, the gate's log and
    -- metric, and, for an objective task, the objective and its scenario.
    base            text,
    candidate       text,
    gate_log        text,
    metric          text,
    objective       integer,
    scenario        text,
    delivered_at_ms bigint,
    -- The models the task's worker runs on (docs/fleet-architecture.md,
    -- "Engine models"): `default`, or `cheap` for simple, well-specified work.
    model           text   not null default 'default' check (model in ('default', 'cheap')),
    -- The owner's hold this landing task last waited behind (`task.held`,
    -- the `source.held` record's event id): its `land()` pushed nothing
    -- under it. Set only by `task.held`; the hold's end does not clear it.
    held_by         bigint,
    -- The task this one re-issues (its `task.assigned` names it): a first
    -- delivery spent without typing is cancelled and assigned again once,
    -- by the dispatcher (`spawn_task_reissue`); a re-issue is never
    -- re-issued again.
    reissue_of      bigint,
    -- The task this one continues (its `task.assigned` names it): the
    -- objective's task after one that went over its budget keeps that
    -- task's work (`task.over_budget`, docs/fleet-architecture.md §10.4).
    continues       bigint,
    -- The task this one takes over (its `task.assigned` names it): a
    -- delivered task moved to a fresh worker whose branch starts from the
    -- old worker's last checkpoint (`spawn_task_reassign`).
    reassign_of     bigint
);

-- Columns added since the first shape of these tables (see spawn_grants).
alter table mission_missions add column if not exists gate text;
alter table mission_missions add column if not exists accept text not null default 'review'
    check (accept in ('review', 'gate'));
alter table mission_missions add column if not exists budget jsonb;
alter table mission_missions add column if not exists baseline text;
alter table mission_missions add column if not exists halted text;
alter table mission_missions add column if not exists scenario_floor integer not null default 0;
alter table mission_missions add column if not exists gate_rejections integer not null default 0;
alter table mission_missions add column if not exists gate_aborts integer not null default 0;
alter table mission_missions add column if not exists gate_room_task bigint;
alter table mission_missions add column if not exists gate_room_since_ms bigint;
alter table mission_missions add column if not exists gate_room_last_ms bigint;
alter table mission_missions add column if not exists gate_room_waits integer not null default 0;
alter table mission_missions add column if not exists gate_room_escalated boolean not null default false;
alter table mission_missions add column if not exists objectives jsonb;
alter table mission_missions add column if not exists gate_host_faults integer not null default 0;
alter table mission_missions add column if not exists gate_host_task bigint;
alter table mission_missions add column if not exists gate_host_due_ms bigint;
alter table mission_missions add column if not exists gate_base_disagrees integer not null default 0;
alter table mission_missions add column if not exists gate_rejection_objective integer;
alter table mission_missions add column if not exists scenario_names jsonb;
alter table mission_missions add column if not exists halt_event bigint;
alter table mission_missions add column if not exists halt_at_ms bigint;
alter table mission_missions add column if not exists halt_gone jsonb;
alter table mission_missions add column if not exists pause_event bigint;
alter table mission_missions add column if not exists pause_at_ms bigint;
alter table mission_missions add column if not exists pause_reason text;
alter table mission_missions add column if not exists unpause_event bigint;
alter table mission_missions add column if not exists unpause_at_ms bigint;
-- Self-healing abort backoff + bounded auto-resume (PR 2026-12-05,
-- production task #4): `gate_abort_due_ms` is the recorded `due_ms` of the
-- latest infrastructure `aborted` (exit 3 / setup refusal) verdict, spacing
-- the three abort hits (15/60/180 s by default) so they cannot weld the
-- mission halt inside 63 s. `auto_resume_count`/`last_auto_resume_ms` bound
-- the automatic `mission.resumed(by='auto-recovery')` recoveries (default
-- at most 3 per human-reset episode, 10 min apart); a human/owner resume
-- resets the budget.
alter table mission_missions add column if not exists gate_abort_due_ms bigint;
alter table mission_missions add column if not exists auto_resume_count integer not null default 0
    check (auto_resume_count >= 0);
alter table mission_missions add column if not exists last_auto_resume_ms bigint;
-- A mission halted before its halt was folded: its latest `mission.halted`.
update mission_missions m
   set halt_event = h.id, halt_at_ms = h.recorded_at_ms,
       halt_gone = case when jsonb_typeof(h.r -> 'gone') = 'array' then h.r -> 'gone' end
  from (select distinct on (e.kind -> 'detail' -> 'record' ->> 'id')
               e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.halted'
         order by e.kind -> 'detail' -> 'record' ->> 'id', e.id desc) h
 where m.halted is not null and m.halt_event is null and h.r ->> 'id' = m.id::text;
alter table mission_tasks add column if not exists base text;
alter table mission_tasks add column if not exists candidate text;
alter table mission_tasks add column if not exists gate_log text;
alter table mission_tasks add column if not exists metric text;
alter table mission_tasks add column if not exists objective integer;
alter table mission_tasks add column if not exists scenario text;
alter table mission_tasks add column if not exists delivered_at_ms bigint;
-- Work stealing (objective 239): a resident's pool (null: none, it neither
-- takes nor gives a task), from its `resident.proposed`. The task's
-- columns of objective 239 come after the others (below), so a migrated
-- schema keeps a fresh one's column order.
alter table mission_residents add column if not exists pool text;
alter table mission_tasks add column if not exists model text not null default 'default'
    check (model in ('default', 'cheap'));
alter table mission_tasks add column if not exists held_by bigint;
alter table mission_tasks add column if not exists reissue_of bigint;
alter table mission_tasks add column if not exists continues bigint;
alter table mission_tasks add column if not exists reassign_of bigint;
-- The re-judge bound of a load-sensitive regression (sync/design-load-
-- sensitive-bound.md): the task's pushed commit (its branch head, never
-- the merge with main the gate runs) whose gate last said a regression is
-- load-sensitive (gate.sh's `load_sensitive`, recorded as a `host_fault`
-- with evidence `load_sensitive`), every scenario it named across those
-- judgings, and the pushed commit the second one parked (evidence
-- `load_sensitive_parked`): not judged again until a new commit is pushed
-- or a person's `task.released`.
alter table mission_tasks add column if not exists gate_load_sensitive_pushed text;
alter table mission_tasks add column if not exists gate_load_sensitive_scenarios jsonb;
alter table mission_tasks add column if not exists gate_parked_pushed text;
-- Work stealing (objective 239): a task pinned to its worker (`spawn task
-- assign --pin`), from its `task.assigned`; when it last moved (its
-- `task.stolen`), null if never.
alter table mission_tasks add column if not exists pinned boolean not null default false;
alter table mission_tasks add column if not exists stolen_at_ms bigint;
-- Agent grading (docs/agent-grading.md). `difficulty`: the rank the task
-- was assigned at (1 to 3: `l1` to `l3`, `l2` unless the assigner said).
-- `preset_id`: the graded preset it runs on (`grading_presets`; null:
-- assigned without the grading catalog); a `task.rerouted` (rework stepped
-- up to a stronger preset) moves it and `model`. `first_preset_id`: the
-- preset it was first assigned to, set once by its `task.assigned` (a
-- re-issue or reassign carries it) and never moved by a reroute: the
-- preset calibration counts the task for. `quality_rejections`: how many
-- times the task was sent back for its quality, a review's `revise` or a
-- gate's `rejected` (never a gate's `conflict` or `incompatible`, which
-- `revisions` also counts); a re-issue or reassign carries it. Rework
-- steps up and calibration scores first pass on it. Added here only, after
-- every other column, so a migrated table keeps a fresh one's column order.
alter table mission_tasks add column if not exists difficulty smallint not null default 2
    check (difficulty in (1, 2, 3));
alter table mission_tasks add column if not exists preset_id text;
alter table mission_tasks add column if not exists first_preset_id text;
alter table mission_tasks add column if not exists quality_rejections integer not null default 0;
alter table mission_tasks add column if not exists engine text;
alter table mission_tasks add column if not exists model_label text;
-- The contract digest the task's latest report was sealed under (its
-- handoff's `contract`, `task.reported`); null for a prose report. A
-- gated read compares it with the latest contract: a candidate is judged
-- only under the contract it passed.
alter table mission_tasks add column if not exists report_contract text;
-- A record's id as the fold reads it: PostgreSQL's own bigint cast
-- (`(record ->> 'id')::bigint`), so every spelling it takes ("0001", " +1 ",
-- "1_000", "0x3e9", 19 digits) is the same id here; null, never an error,
-- for text it refuses or a value past bigint. The over-budget backfill and
-- spawn_integrator_record's choice of mission lock read ids with it, so
-- each names the task (or mission) the writer and the fold act on. Not
-- parallel safe: its exception block is a subtransaction.
create or replace function spawn_record_id(p_value text) returns bigint
language plpgsql immutable as $$
begin
    return p_value::bigint;
exception
    when invalid_text_representation or numeric_value_out_of_range then
        return null;
end
$$;
revoke execute on function spawn_record_id(text) from public;

-- Whether the task went over its budget (`task.over_budget`): only such a
-- task of an objective is continued (`continues`), and only its leases pass
-- to its continuation (spawn_coord_handover_predecessor). Added after every
-- other column, so a migrated table keeps a fresh one's column order; a
-- schema from before it reads its over-budget tasks from the log, once, as
-- a refold would.
do $$
begin
    if not exists (select 1 from pg_attribute
                    where attrelid = 'mission_tasks'::regclass and attname = 'over_budget'
                      and not attisdropped) then
        alter table mission_tasks add column over_budget boolean not null default false;
        update mission_tasks k set over_budget = true
         where exists (select 1 from spawn_events e
                        where e.session_id = 'session_control'
                          and e.event_name = 'control.recorded'
                          and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.over_budget'
                          -- By value, as the fold reads it: "0001" is task 1.
                          and spawn_record_id(e.kind -> 'detail' -> 'record' ->> 'id') = k.id);
    end if;
end
$$;

-- Agent grading: a grade or difficulty's rank from its wire name (`l1` to
-- `l3`), or from a bare rank (`1` to `3`) as a record might hold it; null
-- for anything else.
create or replace function spawn_grade_rank(p_grade text) returns smallint
language sql immutable as $$
    select case p_grade when 'l1' then 1 when 'l2' then 2 when 'l3' then 3
                        when '1' then 1 when '2' then 2 when '3' then 3 end::smallint
$$;
revoke execute on function spawn_grade_rank(text) from public;

-- The first task states had no landing: a check from then is replaced, once.
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conrelid = 'mission_tasks'::regclass
                      and conname = 'mission_tasks_state_check'
                      and pg_get_constraintdef(oid) like '%''landed''%') then
        alter table mission_tasks drop constraint if exists mission_tasks_state_check;
        alter table mission_tasks add constraint mission_tasks_state_check
            check (state in ('assigned', 'delivered', 'reported', 'revise',
                             'accepted', 'cancelled', 'landing', 'landed'));
    end if;
end
$$;

create index if not exists mission_tasks_agent on mission_tasks (agent_id, id);

create index if not exists mission_tasks_mission_id on mission_tasks (mission_id, id);

create index if not exists mission_tasks_state_updated on mission_tasks (state, updated_at_ms);

create index if not exists mission_tasks_session on mission_tasks (session_id)
    where session_id is not null;

create index if not exists mission_tasks_agent_created on mission_tasks (agent_id, created_at_ms desc);

-- Multi-agent coordination (`spawn_core::coord`): three projections of the
-- control log, as the mission tables are: refolded with them
-- (spawn_control_refold), written only by spawn_control_apply.
--
-- `coord_contracts`: every revision of every task's contract
-- (`task.contracted`), as recorded: `digest` is the sha256 of its
-- canonical spawn-context-v1 bytes, `contract` their JSON.
-- `valid_digests`: the contract digests a drift of the task may name while
-- this revision is its latest (spawn_coord_valid_digests): this one's, and
-- those of the revisions it only extends with shared leases (an automatic
-- extension answers no drift); a substantive revision starts it again. An
-- empty one (a row an older binary folded) holds what that rule gives it,
-- walked back through such rows (spawn_coord_held_digests).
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
    primary key (task, revision)
);
alter table coord_contracts add column if not exists valid_digests text[] not null
    default array[]::text[];
create index if not exists coord_contracts_digest on coord_contracts (digest);

-- `coord_leases`: the leases of each open task's latest contract revision,
-- on its source: a file, or a directory and everything below it, held
-- exclusive or shared. A task's leases go when it closes (landed,
-- cancelled, aborted, accepted with no gate), except an objective's task
-- over budget: the task that continues it takes them over with its first
-- contract (they go if the objective is solved or retired instead). An accepted task whose mission's gate is restored takes its
-- latest contract's back.
create table if not exists coord_leases (
    source   text    not null,
    kind     text    not null check (kind in ('file', 'dir')),
    path     text    not null,
    mode     text    not null check (mode in ('exclusive', 'shared')),
    task     bigint  not null,
    revision integer not null,
    primary key (task, kind, path)
);
create index if not exists coord_leases_source on coord_leases (source, path);

-- `coord_decisions`: every decision of the supervisor or the owner
-- (`decision.recorded`), by digest. `supersedes` names the decision it
-- replaced, `superseded_by` the one that replaced it: the decisions in
-- force are those with none.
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
    check ((about = 'fleet') = (about_id is null))
);
create index if not exists coord_decisions_in_force on coord_decisions (about, about_id)
    where superseded_by is null;

-- Whether task `p_task` is open, the one reading of it the leases use: in
-- flight, or accepted on a gated mission (a gate still lands it). The
-- duplicate check of spawn_task_assign reads open tasks the same way.
create or replace function spawn_coord_task_open(p_task bigint) returns boolean
language sql stable as $$
    select exists (
        select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = p_task
           and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
                or (k.state = 'accepted' and m.gate is not null)))
$$;
revoke execute on function spawn_coord_task_open(bigint) from public;

-- Whether contract `p_next` only extends `p_prev` with shared leases, as
-- the dispatcher's automatic extension does (crate spawn-cli's
-- `drift::checkpoints`): every field but `revision` and `leases` the same,
-- every lease of `p_prev` kept, and at least one lease added, each shared.
-- Leases are canonical objects, so array containment is set inclusion.
create or replace function spawn_coord_shared_extension(p_prev jsonb, p_next jsonb)
returns boolean language sql immutable as $$
    select (p_prev - 'revision' - 'leases') = (p_next - 'revision' - 'leases')
       and (p_next -> 'leases') @> (p_prev -> 'leases')
       and jsonb_array_length(p_next -> 'leases') > jsonb_array_length(p_prev -> 'leases')
       and not exists (
           select 1 from jsonb_array_elements(p_next -> 'leases') as l(lease)
            where not (p_prev -> 'leases') @> jsonb_build_array(l.lease)
              and l.lease ->> 'mode' is distinct from 'shared')
$$;
revoke execute on function spawn_coord_shared_extension(jsonb, jsonb) from public;

-- `valid_digests` of revision `p_revision` of task `p_task`'s contract
-- (digest `p_digest`, JSON `p_contract`), as spawn_control_apply folds it:
-- the digests the previous revision holds with this digest appended when
-- this revision only extends it with shared leases
-- (spawn_coord_shared_extension), else this digest alone. A previous
-- revision an older binary folded with an empty `valid_digests` holds what
-- this rule gives it, so the walk goes back through such rows to the last
-- filled one (or a substantive revision): the rule is the same whether a
-- row was folded now, before, or not filled at all. A drift written under
-- any of them stays the task's until it is answered (a merge, a note, a
-- substantive revision, the task's close); spawn_task_drifted takes any of
-- them.
create or replace function spawn_coord_valid_digests(p_task bigint, p_revision integer,
                                                     p_digest text, p_contract jsonb)
returns text[] language sql stable as $$
    with recursive back (revision, digest, contract, valid, later) as (
        select p_revision, p_digest, p_contract, array[]::text[], array[]::text[]
        union all
        select p.revision, p.digest, p.contract, p.valid_digests, b.digest || b.later
          from back b
          join coord_contracts p on p.task = p_task and p.revision = b.revision - 1
         where cardinality(b.valid) = 0
           and spawn_coord_shared_extension(p.contract, b.contract) is true)
    select case when cardinality(b.valid) > 0 then b.valid else array[b.digest] end || b.later
      from back b order by b.revision limit 1
$$;
revoke execute on function spawn_coord_valid_digests(bigint, integer, text, jsonb) from public;

-- The digests a drift of task `p_task` may name while revision
-- `p_revision` is its latest: its `valid_digests`, or, for a row an older
-- binary folded with none, what the fold's rule gives it
-- (spawn_coord_valid_digests). Every reader of the column reads it here.
create or replace function spawn_coord_held_digests(p_task bigint, p_revision integer)
returns text[] language sql stable as $$
    select case when cardinality(c.valid_digests) > 0 then c.valid_digests
                else spawn_coord_valid_digests(c.task, c.revision, c.digest, c.contract) end
      from coord_contracts c where c.task = p_task and c.revision = p_revision
$$;
revoke execute on function spawn_coord_held_digests(bigint, integer) from public;

-- Repair every task's `valid_digests` by the fold's own forward-chain rule
-- (the same rule spawn_coord_valid_digests applies on read): each chain
-- starts at a revision with no `revision - 1` predecessor (revision 1, or a
-- gap), carries the previous expected chain forward when the next contract
-- only extends it with shared leases (spawn_coord_shared_extension), and
-- otherwise resets to that revision's digest alone. The update writes only
-- rows whose stored chain differs from the recomputed one, so it repairs
-- both the empty rows an older binary folded and the truncated rows an old
-- main backfill left already filled (e.g. rev1 [d1], rev2 [d1,d2], rev3
-- [d3]); on every later apply `is distinct from` matches nothing and the
-- statement updates zero rows.
with recursive chain (task, revision, digest, contract, expected) as (
    select c.task, c.revision, c.digest, c.contract, array[c.digest]::text[]
      from coord_contracts c
     where not exists (
               select 1 from coord_contracts p
                where p.task = c.task and p.revision = c.revision - 1)
    union all
    select n.task, n.revision, n.digest, n.contract,
           case when spawn_coord_shared_extension(ch.contract, n.contract) is true
                then ch.expected || n.digest
                else array[n.digest]::text[] end
      from chain ch
      join coord_contracts n on n.task = ch.task and n.revision = ch.revision + 1
)
update coord_contracts c
   set valid_digests = ch.expected
  from chain ch
 where c.task = ch.task
   and c.revision = ch.revision
   and c.valid_digests is distinct from ch.expected;

-- Whether lease (`p_kind`, `p_root`) covers `p_path`: the file itself, or
-- the directory or anything below it, component by component (`src/a`
-- never covers `src/ab`). Mirrors `coord::LeasePath::covers`.
create or replace function spawn_coord_lease_covers(p_kind text, p_root text, p_path text)
returns boolean language sql immutable parallel safe as $$
    select p_path = p_root or (p_kind = 'dir' and starts_with(p_path, p_root || '/'))
$$;
revoke execute on function spawn_coord_lease_covers(text, text, text) from public;

-- Whether two leases collide: one covers the other's root, and either is
-- exclusive (shared with shared never collides). Mirrors
-- `coord::leases_conflict`.
create or replace function spawn_coord_leases_conflict(
    p_kind text, p_root text, p_mode text, p_other_kind text, p_other_root text, p_other_mode text)
returns boolean language sql immutable parallel safe as $$
    select (spawn_coord_lease_covers(p_kind, p_root, p_other_root)
            or spawn_coord_lease_covers(p_other_kind, p_other_root, p_root))
       and 'exclusive' in (p_mode, p_other_mode)
$$;
revoke execute on function spawn_coord_leases_conflict(text, text, text, text, text, text)
    from public;

-- The lock of a source's leases: a control-namespace key below zero, apart
-- from the mission keys (0 and up, spawn_mission_lock_key). Leases are
-- checked per source, since two missions on one source can collide.
create or replace function spawn_coord_source_lock_key(p_source text) returns integer
language sql immutable parallel safe as $$
    select -1 - (hashtext(p_source) & 2147483647)
$$;
revoke execute on function spawn_coord_source_lock_key(text) from public;

-- The leases mission `p_mission`'s accepted tasks take back when a gate is
-- restored (a gate lands them again, so they are open again): each
-- accepted task holding none takes its latest contract's, a path leased
-- both ways held exclusive. spawn_mission_configure checks them before the
-- gate is recorded; the `mission.configured` fold takes them.
create or replace function spawn_coord_reopened_leases(p_mission bigint)
returns table (task bigint, revision integer, source text, kind text, path text, mode text)
language sql stable as $$
    select c.task, c.revision, c.source, p.kind, p.root #>> '{}', min(l.lease ->> 'mode')
      from (select distinct on (x.task) x.task, x.revision, x.source, x.contract
              from coord_contracts x join mission_tasks k on k.id = x.task
             where k.mission_id = p_mission and k.state = 'accepted'
               and not exists (select 1 from coord_leases h where h.task = k.id)
             order by x.task, x.revision desc) c
     cross join lateral jsonb_array_elements(c.contract -> 'leases') as l(lease)
     cross join lateral jsonb_each(l.lease -> 'path') as p(kind, root)
     group by c.task, c.revision, c.source, p.kind, p.root #>> '{}'
$$;
revoke execute on function spawn_coord_reopened_leases(bigint) from public;

-- The grading catalog (docs/agent-grading.md): every graded preset a task
-- may be routed to, its cost rank, state and grades (1 to 3: `l1` to `l3`).
-- The fold of the `grading.recorded` events of the control session (agent
-- `agent_control`, source `control`), outside the control fold: written
-- only by `spawn_grading_apply` in the same transaction as its event
-- (`spawn_grading_record`), rebuilt from them by `spawn_grading_refold`,
-- and never read or cleared by `spawn_control_refold`. Not a
-- `ModelProfile`: `model_profile` is the one it maps to, and in phase 1
-- the only part of it a worker runs on; `engine_label` and `model_label`
-- are labels. `window_start_ms`: where its calibration window starts (the
-- last change of its calibrated or locked grade, or of its state to a
-- routed one); calibration reads only the tasks assigned since.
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
    last_event       bigint  not null
);

-- Agent grading phase 2: the named execution profile a preset stands for
-- (`opus-max`, `local-qwen`, ...: any name of a preset id's shape but the
-- two model profiles' own), run on `model_profile`; null: its profile is
-- its `model_profile`, as in phase 1. Added here only, so a migrated
-- table keeps a fresh one's column order.
alter table grading_presets add column if not exists execution_profile text
    check (execution_profile ~ '^[a-z0-9][a-z0-9_-]{0,63}$'
           and execution_profile not in ('default', 'cheap'));

-- Calibration's window: the tasks first assigned to a preset, at one
-- difficulty, newest first (spawn-postgres grading.rs `OUTCOMES`).
create index if not exists mission_tasks_first_preset
    on mission_tasks (first_preset_id, difficulty, updated_at_ms)
    where first_preset_id is not null;

-- The owner's holds on mission sources (docs/fleet-architecture.md §10.3,
-- "Landing: the owner's hold"): the fold of `source.held` (keyed by source:
-- a source has at most one active hold, and a new one renews it) less the
-- `source.released` or `source.hold_expired` naming its hold. While a source
-- has a row here, no task lands on it: the integrator reads the row under
-- the landing lock before any push. `hold` is the `source.held` record's
-- event id, `main` the source's main when it was taken, `held_at_ms` its
-- record's time and `expires_ms` that time plus its bound, written into the
-- record by the store. Only a record ends a hold, never the clock.
create table if not exists mission_source_holds (
    source     text   primary key,
    hold       bigint not null,
    main       text   not null,
    by         text   not null,
    reason     text,
    held_at_ms bigint not null,
    expires_ms bigint not null
);

-- The objectives retired by hand (objective 210, GitHub #65): the fold of
-- `objective.retired` (`spawn objective retire`, through
-- spawn_objective_retire), keyed by mission and objective, the first record
-- winning. A retired objective is closed whatever its kind: no task of it
-- is assigned again. `caller` is the login that recorded it (`owner` or
-- `spawn_supervisor`), `event` the record's event id and `at_ms` its time.
create table if not exists mission_retired_objectives (
    mission_id bigint  not null,
    objective  integer not null,
    by         text    not null,
    reason     text    not null,
    caller     text    not null,
    event      bigint  not null,
    at_ms      bigint  not null,
    primary key (mission_id, objective)
);

-- The task whose leases task `p_task` takes over with its contract: the
-- one it continues (`continues`), when that one is of the same mission and
-- the same (real) objective, not retired, went over its budget and is
-- closed; else null.
-- The one rule the contract writer's collision check, the `task.contracted`
-- fold and spawn_objective_assign's `p_continues` share, so an open task's
-- leases never pass to another, nor count for nothing against it.
create or replace function spawn_coord_handover_predecessor(p_task bigint) returns bigint
language sql stable as $$
    select p.id
      from mission_tasks k join mission_tasks p on p.id = k.continues
     where k.id = p_task and p.mission_id = k.mission_id
       and k.objective is not null and p.objective = k.objective
       and p.over_budget and not spawn_coord_task_open(p.id)
       and not exists (select 1 from mission_retired_objectives r
                        where r.mission_id = p.mission_id and r.objective = p.objective)
$$;
revoke execute on function spawn_coord_handover_predecessor(bigint) from public;

-- A source whose main is red on a check (docs/fleet-architecture.md §10.3,
-- "Main is red"; issue #373): the fold of the integrator's `source.main_red`
-- records, one row per red EPISODE whose real identity is `(source,
-- scenario)` — "this scenario is red on this source's main" — less the
-- scenario-scoped `source.main_green` that ends that episode. A source can be
-- red on several checks at once (the gate's main-red fact names the check
-- that failed twice on the base); the old source-only primary key fused those
-- two concepts and last-writer-won, collapsing concurrent scenarios into one
-- row (the cardinality defect fixed with the composite identity). The fold
-- keeps the first record's `since_ms` and `event` for each `(source,
-- scenario)` episode while later red records for the same episode move
-- `main`/`failures` on and advance `red_ms`; `tasks` accumulates the tasks
-- whose gates found it, in order.
create table if not exists mission_source_reds (
    source             text   not null,
    scenario           text   not null,
    event              bigint not null,
    main               text   not null,
    failures           jsonb  not null,
    since_ms           bigint not null,
    red_ms             bigint not null,
    tasks              jsonb  not null default '[]'::jsonb,
    primary key (source, scenario)
);

-- The SOURCE-LEVEL probe ledger for the red-main condition (issue #373):
-- `source.main_probe` answers "has this candidate SHA already been probed on
-- this source's red main?" and the due interval runs between probes/reds on
-- that main. Both are source/main-level questions, independent of which
-- scenario's episode drove the gate, so this is one record per source with
-- its own correct key — NOT probe columns duplicated onto every
-- `(source, scenario)` red row (that would fuse two concepts with two
-- natural keys and duplicate the candidate ledger per scenario). `probed_ms`
-- is the latest probe's time; `probed_candidates` is the append-only ledger
-- of candidate SHAs spent on this red main. The row is created by the first
-- `source.main_probe` and reaped by `source.main_green` only when the last
-- `(source, scenario)` red row for the source ends. While a source has a red
-- row and its main is still `main`, the integrator judges task candidates
-- under SPAWN_GATE_RED_UNSOLVED diff semantics: a candidate SHA this ledger
-- has not probed starts immediately (the fresh-SHA bypass of the hourly
-- interval), while a SHA already probed keeps the one-interval backoff.
create table if not exists mission_source_red_probes (
    source             text   primary key,
    probed_ms          bigint,
    probed_candidates  jsonb  not null default '[]'::jsonb
);

-- One-time, catalog-guarded in-place migration for the composite identity
-- (PR #521 R2). The episode table is NOT new: it shipped in f57186e75
-- (2026-11-09) with `PRIMARY KEY (source)` and the fused `probed_ms`
-- column, and d577a35ce (#456) appended `probed_candidates`; the live
-- control plane runs be5549499, which has that legacy shape. The canonical
-- `create table if not exists` above is a no-op on such a database, so
-- without this block the composite `on conflict (source, scenario)` fold
-- fails ("no unique or exclusion constraint matching the ON CONFLICT
-- specification") and the upgrade oracle
-- (rsi/scenarios/check-schema-upgrade.sh) sees the old column order and the
-- fused probe columns. The block is idempotent: a table whose primary key is
-- already `(source, scenario)` (a fresh install, or a database this block
-- already migrated) takes the early return, so every later start applies the
-- whole file and changes nothing. On a legacy table it (1) backfills the
-- source-keyed probe ledger from the fused columns, guarding each column's
-- existence because the f57186e75 birth shape has no `probed_candidates`,
-- then (2) rebuilds the episode table in the canonical column order with
-- the canonical constraint/index name, dropping the fused columns (their
-- accounting now lives in `mission_source_red_probes`). No view, foreign
-- key or trigger depends on the table (checked at the migration's writing);
-- the later GRANT/REVOKE statements in this file apply to the rebuilt
-- table. The whole schema file runs in one transaction
-- (`PostgresStore::migrate_once`), so a failure rolls the rebuild back.
do $migrate_mission_source_reds_r2$
declare
    v_legacy_pk boolean := false;
    v_has_probed_ms boolean := false;
    v_has_probed_candidates boolean := false;
begin
    if to_regclass('mission_source_reds') is null then
        return;
    end if;

    -- Legacy identity: the primary key is exactly the single `source`
    -- column (every shape from f57186e75 through 92a768369). The canonical
    -- key is `(source, scenario)`; any other key shape is left untouched.
    select exists (
        select 1
          from pg_constraint c
          join pg_attribute a
            on a.attrelid = c.conrelid and a.attnum = c.conkey[1]
         where c.conrelid = 'mission_source_reds'::regclass
           and c.contype = 'p'
           and array_length(c.conkey, 1) = 1
           and a.attname = 'source'
    ) into v_legacy_pk;
    if not v_legacy_pk then
        return;
    end if;

    select exists (
        select 1 from information_schema.columns
         where table_schema = current_schema()
           and table_name = 'mission_source_reds'
           and column_name = 'probed_ms'
    ) into v_has_probed_ms;
    select exists (
        select 1 from information_schema.columns
         where table_schema = current_schema()
           and table_name = 'mission_source_reds'
           and column_name = 'probed_candidates'
    ) into v_has_probed_candidates;

    -- 1) Backfill the source-level probe ledger from the fused columns. The
    -- probe table is created by the statement above and is empty on a legacy
    -- database; the legacy source-only key guarantees one row per source.
    -- The DML is STATIC PL/pgSQL on purpose: the lock-order guard
    -- (tests/lock_order_guard.rs) audits every DML statement in a DO block
    -- and forbids DML hidden inside dynamic EXECUTE strings. Each branch
    -- references only fused columns that exist for its shape; PL/pgSQL
    -- prepares a static statement on first execution, so the birth shape
    -- (f57186e75: probed_ms, no probed_candidates) never prepares the
    -- candidates branch and the absent column never resolves.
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

    -- 2) Rebuild the episode table in the canonical shape and physical
    -- order (the upgrade harness compares raw ordinal positions and the
    -- oracle renumbers but still compares names/order, so an in-place
    -- drop of the fused columns would leave the old column order and fail
    -- both). The new table's inline key is named
    -- `mission_source_reds_new_pkey`; dropping the old table drops the old
    -- `mission_source_reds_pkey` index/constraint, and renaming the new
    -- backing index renames its primary-key constraint to the canonical
    -- `mission_source_reds_pkey` as well.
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
    -- Static copy (same lock-order-audit reason as the backfill above): all
    -- eight columns exist in every legacy shape from f57186e75 onward.
    insert into mission_source_reds_new
        (source, scenario, event, main, failures, since_ms, red_ms, tasks)
    select source, scenario, event, main, failures, since_ms, red_ms, tasks
      from mission_source_reds;
    execute 'drop table mission_source_reds';
    execute 'alter table mission_source_reds_new rename to mission_source_reds';
    execute 'alter index mission_source_reds_new_pkey rename to mission_source_reds_pkey';
end
$migrate_mission_source_reds_r2$;

-- Issue #523: the idempotent upgrade reconcile of red ledgers orphaned by
-- missions that closed before the fold gained source-red cleanup runs with
-- the canonical gating predicate `spawn_source_has_gating_mission`. The
-- predicate and the reconcile statements are defined together just after
-- `spawn_task_may_continue` below, because the predicate calls that function.

-- What went wrong, in the record (docs/fleet-architecture.md, "Alerts";
-- docs/storage.md, "Alerts"). One row per occurrence, keyed by the key its
-- `alert.fired` and `alert.cleared` records share: an alert fires once and
-- clears at most once, across loop restarts and two loops at once. A notice
-- is a `fired` that never clears. The loop writes the records
-- (`spawn_alert_record`, owner only); the table is their fold, so a
-- restarted loop reads its alerts back and fires nothing twice.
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
    cleared_evidence jsonb
);

create index if not exists spawn_alerts_time on spawn_alerts (fired_at_ms);

-- The owner's judgement of an alert (objective 092, `spawn alert judge`):
-- `right` (a real need, objective 148), `false`, `stale` or `duplicate`,
-- and when. An alert's outcome is its verdict when judged, `cleared` when
-- its condition cleared it, none while open (and for a notice). "Needs you
-- is right" (objective 148) is right over judged, of the needs fired in 7
-- days: a clearing is never evidence.
alter table spawn_alerts add column if not exists verdict text;
alter table spawn_alerts add column if not exists judged_at_ms bigint;

-- When each open agent_stuck alert's session was last scored (its latest
-- judgement carrying `stuck`): the alerts window's `scored_at_ms`, so a
-- score that stands while the judge is down shows its age. A view, read
-- with its owner's rights: a login that may read the alerts (the
-- supervisor's `spawn alerts`) reads it without any grant on spawn_events.
create or replace view spawn_alert_scores as
select a.key,
       (select max(e.recorded_at_ms) from spawn_events e
         where e.session_id = a.subject and e.event_name = 'observation.recorded'
           and e.kind -> 'detail' -> 'observation' ? 'stuck') as scored_at_ms
from spawn_alerts a
where a.kind = 'agent_stuck' and a.state = 'open';

-- What the fleet's model calls cost (objective 041; docs/fleet-architecture.md
-- §3.5): one row per assistant message (the engine's `message.id`), folded by
-- the loop's cost step (`spawn_cost_record`) from the Bridge's `model.usage`
-- events. A message counts once whatever repeats it (its lines, a copy, a
-- restarted loop's read): its largest usage, at its earliest line's time,
-- under its model, for the execution whose transcript first held it, that
-- execution's agent, the task the agent held at the message's time (its
-- latest task assigned at or before it; a message timed before any of them,
-- the latest assigned at or before the execution started; none: no task)
-- and that task's mission. `usd` is priced when the row is recorded, by the
-- rates `rates` names (US dollars per million tokens, SPAWN_MODEL_PRICES):
-- a later price leaves it as it is. Null: the model had no price, and its
-- tokens count as unpriced, never as $0.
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
    -- The newest `model.usage` event folded into the row, and its time: where
    -- the next fold starts reading (less a margin for a late commit).
    event_id           bigint  not null,
    event_at_ms        bigint  not null,
    recorded_at_ms     bigint  not null
);

create index if not exists spawn_cost_messages_time on spawn_cost_messages (at_ms);
create index if not exists spawn_cost_messages_mission on spawn_cost_messages (mission_id, at_ms);
create index if not exists spawn_cost_messages_event on spawn_cost_messages (event_at_ms);

-- One message's cost at `p_rates` (`{input, output, cache_write, cache_read}`,
-- US dollars per million tokens): each count times its rate over a million,
-- exact. Null when the model has no rates.
create or replace function spawn_cost_usd(p_rates jsonb, p_input bigint, p_output bigint,
                                          p_cache_write bigint, p_cache_read bigint)
returns numeric language sql immutable as $$
    select case when jsonb_typeof(p_rates) = 'object' then
        (p_input * (p_rates ->> 'input')::numeric
         + p_output * (p_rates ->> 'output')::numeric
         + p_cache_write * (p_rates ->> 'cache_write')::numeric
         + p_cache_read * (p_rates ->> 'cache_read')::numeric) / 1000000 end
$$;

-- The loop's cost step (owner only): fold the `model.usage` events not yet
-- folded into `spawn_cost_messages`, pricing each new message by `p_prices`
-- (`{<model>: {input, output, cache_write, cache_read}}`). It reads the
-- events from ten minutes before the newest one already folded, so an event
-- committed late is still read; one read again changes nothing (a message is
-- rewritten only by a larger usage, repriced then, or an earlier time).
-- Returns how many messages it recorded or changed.
create or replace function spawn_cost_record(p_prices jsonb)
returns integer language plpgsql security definer as $$
declare
    v_since bigint;
    v_count integer;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record costs', session_user using errcode = '42501';
    end if;
    if jsonb_typeof(p_prices) is distinct from 'object' then
        raise exception 'the prices are a JSON object, not %', p_prices;
    end if;
    perform spawn_lock_migrate_shared();
    -- Nothing in the window the fold reads that it would change (`changed`,
    -- the very selection the fold makes below): nothing to write, no lock,
    -- no transaction id (an idle pass holds the commit watermark back for no
    -- one).
    select coalesce(max(event_at_ms), 0) - 600000 into v_since from spawn_cost_messages;
    if not exists (
    with raw as (
        -- A usage line's fields: each count a whole number from 0 to the
        -- largest bigint, its time any bigint, or null (never a cast error
        -- on a malformed line).
        select e.id, e.recorded_at_ms, e.agent_id, e.session_id, e.execution_id,
               x.d ->> 'message_id' as message_id, x.d ->> 'model' as model,
               case when x.d ->> 'at_ms' ~ '^-?[0-9]{1,19}$'
                    then case when (x.d ->> 'at_ms')::numeric
                                   between -9223372036854775808 and 9223372036854775807
                              then (x.d ->> 'at_ms')::bigint end end as at_ms,
               case when x.d ->> 'input_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'input_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'input_tokens')::bigint end end as i,
               case when x.d ->> 'output_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'output_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'output_tokens')::bigint end end as o,
               case when x.d ->> 'cache_write_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'cache_write_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'cache_write_tokens')::bigint end end as w,
               case when x.d ->> 'cache_read_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'cache_read_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'cache_read_tokens')::bigint end end as r
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' as d offset 0) x
         where e.event_name = 'model.usage' and e.recorded_at_ms >= v_since
           and e.execution_id is not null and nullif(x.d ->> 'message_id', '') is not null
    ), fresh as (
        -- A line without its model, its time or one of its four counts is no
        -- usage.
        select * from raw
         where nullif(model, '') is not null and at_ms is not null and i is not null
           and o is not null and w is not null and r is not null
    ), messages as (
        -- The execution whose transcript held it first, its earliest line's
        -- time and model, its largest usage.
        select b.message_id, f.execution_id, f.agent_id, f.session_id, t.model, t.at_ms,
               b.i, b.o, b.w, b.r, g.event_id, g.event_at_ms
          from (select distinct on (message_id) message_id, i, o, w, r
                  from fresh
                 order by message_id, i::numeric + o::numeric + w::numeric + r::numeric
                          desc nulls last, id) b
          join (select distinct on (message_id) message_id, execution_id, agent_id, session_id
                  from fresh order by message_id, id) f using (message_id)
          join (select distinct on (message_id) message_id, model, at_ms
                  from fresh order by message_id, at_ms, id) t using (message_id)
          join (select message_id, max(id) as event_id, max(recorded_at_ms) as event_at_ms
                  from fresh group by message_id) g using (message_id)
    ), changed as (
        select m.*
          from messages m
          left join spawn_cost_messages c on c.message_id = m.message_id
         where c.message_id is null
            or m.i::numeric + m.o::numeric + m.w::numeric + m.r::numeric
               > c.input_tokens::numeric + c.output_tokens::numeric
                 + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric
            or m.at_ms < c.at_ms
    )
    select 1 from changed) then
        return 0;
    end if;
    -- The cost record's lock (cost coverage 1b): the engine folds and the
    -- sessions' record commit one after another on every connection, so a
    -- message is never taken by both sides at once.
    perform pg_advisory_xact_lock(1399957341);
    select coalesce(max(event_at_ms), 0) - 600000 into v_since from spawn_cost_messages;
    with raw as (
        -- A usage line's fields: each count a whole number from 0 to the
        -- largest bigint, its time any bigint, or null (never a cast error
        -- on a malformed line).
        select e.id, e.recorded_at_ms, e.agent_id, e.session_id, e.execution_id,
               x.d ->> 'message_id' as message_id, x.d ->> 'model' as model,
               case when x.d ->> 'at_ms' ~ '^-?[0-9]{1,19}$'
                    then case when (x.d ->> 'at_ms')::numeric
                                   between -9223372036854775808 and 9223372036854775807
                              then (x.d ->> 'at_ms')::bigint end end as at_ms,
               case when x.d ->> 'input_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'input_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'input_tokens')::bigint end end as i,
               case when x.d ->> 'output_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'output_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'output_tokens')::bigint end end as o,
               case when x.d ->> 'cache_write_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'cache_write_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'cache_write_tokens')::bigint end end as w,
               case when x.d ->> 'cache_read_tokens' ~ '^[0-9]{1,19}$'
                    then case when (x.d ->> 'cache_read_tokens')::numeric <= 9223372036854775807
                              then (x.d ->> 'cache_read_tokens')::bigint end end as r
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' as d offset 0) x
         where e.event_name = 'model.usage' and e.recorded_at_ms >= v_since
           and e.execution_id is not null and nullif(x.d ->> 'message_id', '') is not null
    ), fresh as (
        -- A line without its model, its time or one of its four counts is no
        -- usage.
        select * from raw
         where nullif(model, '') is not null and at_ms is not null and i is not null
           and o is not null and w is not null and r is not null
    ), messages as (
        -- The execution whose transcript held it first, its earliest line's
        -- time and model, its largest usage.
        select b.message_id, f.execution_id, f.agent_id, f.session_id, t.model, t.at_ms,
               b.i, b.o, b.w, b.r, g.event_id, g.event_at_ms
          from (select distinct on (message_id) message_id, i, o, w, r
                  from fresh
                 order by message_id, i::numeric + o::numeric + w::numeric + r::numeric
                          desc nulls last, id) b
          join (select distinct on (message_id) message_id, execution_id, agent_id, session_id
                  from fresh order by message_id, id) f using (message_id)
          join (select distinct on (message_id) message_id, model, at_ms
                  from fresh order by message_id, at_ms, id) t using (message_id)
          join (select message_id, max(id) as event_id, max(recorded_at_ms) as event_at_ms
                  from fresh group by message_id) g using (message_id)
    ), changed as (
        select m.*
          from messages m
          left join spawn_cost_messages c on c.message_id = m.message_id
         where c.message_id is null
            or m.i::numeric + m.o::numeric + m.w::numeric + m.r::numeric
               > c.input_tokens::numeric + c.output_tokens::numeric
                 + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric
            or m.at_ms < c.at_ms
    ), placed as (
        select m.*, t.task_id, k.mission_id, p_prices -> m.model as rates
          from changed m
         cross join lateral (
               select coalesce(
                   -- A remote agent job's execution is `exec_<job_id>` (AR-5C):
                   -- its job's task.
                   (select j.task_id from spawn_remote_jobs j
                     where left(m.execution_id, 5) = 'exec_'
                       and j.job_id = substr(m.execution_id, 6) and j.kind = 'agent'),
                   (select k.id from mission_tasks k
                     where k.agent_id = m.agent_id and k.created_at_ms <= m.at_ms
                     order by k.created_at_ms desc, k.id desc limit 1),
                   (select k.id from mission_tasks k
                     where k.agent_id = m.agent_id
                       and k.created_at_ms <= (
                           select min(s.recorded_at_ms) from spawn_events s
                            where s.session_id = m.session_id
                              and s.event_name = 'execution.started'
                              and s.execution_id = m.execution_id)
                     order by k.created_at_ms desc, k.id desc limit 1)) as task_id) t
          left join mission_tasks k on k.id = t.task_id
    ), upserted as (
    insert into spawn_cost_messages as c
        (message_id, execution_id, agent_id, session_id, task_id, mission_id, model, at_ms,
         input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, rates,
         event_id, event_at_ms, recorded_at_ms)
    select p.message_id, p.execution_id, p.agent_id, p.session_id, p.task_id, p.mission_id,
           p.model, p.at_ms, p.i, p.o, p.w, p.r,
           spawn_cost_usd(p.rates, p.i, p.o, p.w, p.r),
           p.rates, p.event_id, p.event_at_ms, spawn_now_ms()
      from placed p
    on conflict (message_id) do update set
        at_ms = least(c.at_ms, excluded.at_ms),
        event_id = greatest(c.event_id, excluded.event_id),
        event_at_ms = greatest(c.event_at_ms, excluded.event_at_ms),
        input_tokens = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.input_tokens else c.input_tokens end,
        output_tokens = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.output_tokens else c.output_tokens end,
        cache_write_tokens = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.cache_write_tokens else c.cache_write_tokens end,
        cache_read_tokens = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.cache_read_tokens else c.cache_read_tokens end,
        usd = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.usd else c.usd end,
        rates = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.rates else c.rates end,
        recorded_at_ms = case when (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                 + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                 > c.input_tokens::numeric + c.output_tokens::numeric
                   + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric)
            then excluded.recorded_at_ms else c.recorded_at_ms end
    returning c.message_id
    ), dropped as (
        -- A message an engine's record now holds is the engines' (cost
        -- coverage R2): the sessions' copy, counted first when their pass
        -- read the transcript before this fold, goes, so no message counts
        -- twice. Only this call's messages: an index lookup each.
        delete from spawn_cost_session_messages s
         where s.message_id in (select message_id from upserted)
        returning 1
    )
    select count(*) into v_count from upserted;
    -- The record changed (`/api/hardware`'s tokens and cost read it): say so
    -- on `spawn_cost`, delivered at commit, after the change is visible;
    -- serve's stream tells every page (serve/stream.rs, the `cost` frame).
    -- The payload is the schema of the record that changed
    -- (`PostgresStore::cost_record_schema` reads the same): a server acts
    -- only on its own.
    if v_count > 0 then
        perform pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text from pg_class c
                                         where c.oid = 'spawn_cost_messages'::regclass));
    end if;
    return v_count;
end $$;

-- The transcript archive's part of the cost record (objective 048): the
-- messages of executions the cost step never read (they ended before 041,
-- or their `model.usage` events are gone) are counted from the archive
-- (`<root>/.transcripts/<agent>/<native>[.<n>].jsonl`) each time the loop
-- starts. Each archive file it counted, with its length and modification
-- time then: a file the same as it was is not read again.
create table if not exists spawn_cost_archive_files (
    agent_id      text   not null,
    file          text   not null,
    length        bigint not null,
    modified_ms   bigint not null,
    counted_at_ms bigint not null,
    primary key (agent_id, file)
);

-- The archive's messages into the cost record (owner only): `p_messages`,
-- `[{agent_id, message_id, model, at_ms, input, output, cache_write,
-- cache_read}]`, each message once (the caller folds its lines and copies
-- by 041's rules: its largest usage, its earliest line's time and model).
-- A message counts for the agent whose archive holds it, that agent's
-- execution running at its time (the latest started at or before it; a
-- message timed before all of them, the agent's first), the task the agent
-- held then (its latest task assigned at or before the message; a message
-- timed before any, the latest assigned at or before that execution
-- started; none: no task) and that task's mission, priced by `p_prices` as
-- `spawn_cost_record` prices. A message the record already holds keeps what
-- it holds; one of an agent with no execution is not counted. The row's
-- event mark is 0, so the cost step's fold still starts where it did.
-- Returns `{counted, unplaced}`: the messages it added, and those of
-- agents with no execution. A call none of whose messages has an execution
-- to count for writes nothing, so it answers without the cost record's lock:
-- it never waits for, nor holds up, the cost step or the sessions' record.
create or replace function spawn_cost_archive_record(p_prices jsonb, p_messages jsonb)
returns jsonb language plpgsql security definer as $$
declare
    v_counted bigint;
    v_unplaced bigint;
    v_given bigint;
    v_placeable bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record costs', session_user using errcode = '42501';
    end if;
    if jsonb_typeof(p_prices) is distinct from 'object' then
        raise exception 'the prices are a JSON object, not %', p_prices;
    end if;
    if jsonb_typeof(p_messages) is distinct from 'array' then
        raise exception 'the messages are a JSON array, not %', p_messages;
    end if;
    perform spawn_lock_migrate_shared();
    -- The messages it was given, and how many of them have an agent with an
    -- execution (`placed` below finds one for exactly those): read before
    -- the lock, which only the writes below need.
    with given as (
        select distinct on (x.message_id) x.agent_id
          from rows from (jsonb_to_recordset(p_messages)
                          as (agent_id text, message_id text, model text, at_ms bigint))
               with ordinality as x(agent_id, message_id, model, at_ms, ord)
         where nullif(x.message_id, '') is not null and nullif(x.agent_id, '') is not null
           and nullif(x.model, '') is not null and x.at_ms is not null
         order by x.message_id, x.at_ms, x.ord
    )
    select count(*),
           count(*) filter (where exists (
               select 1 from spawn_events s
                where s.agent_id = g.agent_id and s.event_name = 'execution.started'
                  and s.execution_id is not null))
      into v_given, v_placeable
      from given g;
    if v_placeable = 0 then
        return jsonb_build_object('counted', 0, 'unplaced', v_given);
    end if;
    -- The cost record's lock (cost coverage 1b): the engine folds and the
    -- sessions' record commit one after another on every connection, so a
    -- message is never taken by both sides at once.
    perform pg_advisory_xact_lock(1399957341);
    with given as (
        -- A message given twice: its earliest, then its first in the array
        -- (the same tie-breaker as the count before the lock).
        select distinct on (x.message_id) x.*
          from rows from (jsonb_to_recordset(p_messages)
                          as (agent_id text, message_id text, model text, at_ms bigint,
                              input bigint, output bigint, cache_write bigint,
                              cache_read bigint))
               with ordinality as x(agent_id, message_id, model, at_ms, input, output,
                                    cache_write, cache_read, ord)
         where nullif(x.message_id, '') is not null and nullif(x.agent_id, '') is not null
           and nullif(x.model, '') is not null and x.at_ms is not null
         order by x.message_id, x.at_ms, x.ord
    ), placed as (
        select g.*, e.execution_id, e.session_id, e.started_at_ms
          from given g
         cross join lateral (
               select u.execution_id, u.session_id, u.started_at_ms
                 from ((select s.execution_id, s.session_id, s.recorded_at_ms as started_at_ms,
                               1 as rank
                          from spawn_events s
                         where s.agent_id = g.agent_id and s.event_name = 'execution.started'
                           and s.execution_id is not null and s.recorded_at_ms <= g.at_ms
                         order by s.recorded_at_ms desc, s.id desc limit 1)
                       union all
                       (select s.execution_id, s.session_id, s.recorded_at_ms, 2
                          from spawn_events s
                         where s.agent_id = g.agent_id and s.event_name = 'execution.started'
                           and s.execution_id is not null
                         order by s.recorded_at_ms, s.id limit 1)) u
                order by u.rank limit 1) e
    ), tasked as (
        select p.*, t.task_id, k.mission_id, p_prices -> p.model as rates
          from placed p
         cross join lateral (
               select coalesce(
                   (select k.id from mission_tasks k
                     where k.agent_id = p.agent_id and k.created_at_ms <= p.at_ms
                     order by k.created_at_ms desc, k.id desc limit 1),
                   (select k.id from mission_tasks k
                     where k.agent_id = p.agent_id and k.created_at_ms <= p.started_at_ms
                     order by k.created_at_ms desc, k.id desc limit 1)) as task_id) t
          left join mission_tasks k on k.id = t.task_id
    ), added as (
        insert into spawn_cost_messages
            (message_id, execution_id, agent_id, session_id, task_id, mission_id, model, at_ms,
             input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, rates,
             event_id, event_at_ms, recorded_at_ms)
        select t.message_id, t.execution_id, t.agent_id, t.session_id, t.task_id, t.mission_id,
               t.model, t.at_ms, coalesce(t.input, 0), coalesce(t.output, 0),
               coalesce(t.cache_write, 0), coalesce(t.cache_read, 0),
               spawn_cost_usd(t.rates, coalesce(t.input, 0), coalesce(t.output, 0),
                              coalesce(t.cache_write, 0), coalesce(t.cache_read, 0)),
               t.rates, 0, 0, spawn_now_ms()
          from tasked t
        on conflict (message_id) do nothing
        returning message_id
    ), dropped as (
        -- As in spawn_cost_record: the engines' record holds it now, so the
        -- sessions' copy goes (cost coverage R2).
        delete from spawn_cost_session_messages s
         where s.message_id in (select message_id from added)
        returning 1
    )
    select (select count(*) from added),
           (select count(*) from given) - (select count(*) from placed)
      into v_counted, v_unplaced;
    -- As spawn_cost_record says a change of the record.
    if v_counted > 0 then
        perform pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text from pg_class c
                                         where c.oid = 'spawn_cost_messages'::regclass));
    end if;
    return jsonb_build_object('counted', v_counted, 'unplaced', v_unplaced);
end $$;


-- The other Claude Code sessions on this host (cost coverage, lead's scope
-- OK 2026-11-17 16:39): the people's and reviewers' sessions, whose model
-- calls no engine's `model.usage` event carries. Counted from Claude Code's
-- own transcripts (`~/.claude/projects/<project>/<session>.jsonl`, read
-- only, appended bytes only) and KEPT APART from `spawn_cost_messages`: no
-- engine figure (the window's total, a mission, dollars per landing, U3)
-- changes. One row per assistant message (`message.id`), by 041's rules:
-- its largest usage, at its earliest line's time, under that line's model;
-- priced when it is recorded. `project` is the project directory's name
-- alone (no other path, no message text, no tool input is stored).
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
    recorded_at_ms     bigint  not null
);

create index if not exists spawn_cost_session_messages_time on spawn_cost_session_messages (at_ms);

-- Each transcript file the sessions' count read, and how far: `file` is
-- `<project>/<session>.jsonl`, `offset_bytes` the end of its last whole
-- line read, with the file's inode, length and modification time then. The
-- next count reads from that offset only; a file whose inode changed or
-- that is now shorter than the offset is read from 0 once.
create table if not exists spawn_cost_session_files (
    file          text   primary key,
    inode         bigint not null,
    offset_bytes  bigint not null check (offset_bytes >= 0),
    length        bigint not null check (length >= 0),
    modified_ms   bigint not null,
    read_at_ms    bigint not null
);

-- The sessions' messages and how far their files were read, in one
-- transaction (owner only), so a mark never runs ahead of what it counted:
-- `p_messages` `[{project, session_id, message_id, model, at_ms, input,
-- output, cache_write, cache_read}]`, `p_files` `[{file, inode,
-- offset_bytes, length, modified_ms}]`. Lines of one message in one call are
-- folded by 041's rules: its largest usage, at its earliest line's time,
-- under that line's model, project and session. A message an engine's
-- record already holds (`spawn_cost_messages`) is not counted again, and a
-- copy of it held here goes; an engine fold that takes one later removes
-- it from here too, so no message counts twice. One already held
-- here keeps its model and takes a larger usage, repriced by `p_prices`
-- under that model; a smaller or equal usage never replaces it; an earlier
-- time moves its time and nothing else. A line without a message id,
-- project, session, model or time is not counted (`invalid`: the caller
-- decides what its mark then means). Returns `{counted, changed, engine,
-- invalid}`: messages added, held messages that grew or moved earlier,
-- messages left to the engines' record, lines not counted.
create or replace function spawn_cost_session_record(p_prices jsonb, p_messages jsonb,
                                                     p_files jsonb)
returns jsonb language plpgsql security definer as $$
declare
    v_counted bigint;
    v_changed bigint;
    v_engine bigint;
    v_invalid bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record costs', session_user using errcode = '42501';
    end if;
    if jsonb_typeof(p_prices) is distinct from 'object' then
        raise exception 'the prices are a JSON object, not %', p_prices;
    end if;
    if jsonb_typeof(p_messages) is distinct from 'array'
       or jsonb_typeof(p_files) is distinct from 'array' then
        raise exception 'the messages and the files are JSON arrays';
    end if;
    perform spawn_lock_migrate_shared();
    if jsonb_array_length(p_messages) = 0 and jsonb_array_length(p_files) = 0 then
        return jsonb_build_object('counted', 0, 'changed', 0, 'engine', 0, 'invalid', 0);
    end if;
    -- The cost record's lock (cost coverage 1b): the engine folds and the
    -- sessions' record commit one after another on every connection, so a
    -- message is never taken by both sides at once. A call with a file's
    -- mark alone takes it too, before it touches a file's row: the order
    -- of the two locks is the same on every call.
    perform pg_advisory_xact_lock(1399957341);
    with lines as (
        select x.project, x.session_id, x.message_id, x.model, x.at_ms,
               coalesce(x.input, 0) as input, coalesce(x.output, 0) as output,
               coalesce(x.cache_write, 0) as cache_write, coalesce(x.cache_read, 0) as cache_read,
               coalesce(x.input, 0)::numeric + coalesce(x.output, 0)::numeric
                 + coalesce(x.cache_write, 0)::numeric + coalesce(x.cache_read, 0)::numeric
                 as total
          from jsonb_to_recordset(p_messages)
               as x(project text, session_id text, message_id text, model text, at_ms bigint,
                    input bigint, output bigint, cache_write bigint, cache_read bigint)
         where nullif(x.message_id, '') is not null and nullif(x.project, '') is not null
           and nullif(x.session_id, '') is not null and nullif(x.model, '') is not null
           and x.at_ms is not null
    ), given as (
        -- 041's fold of one call's lines: the largest usage, and the
        -- earliest line's time, model, project and session.
        select t.message_id, t.project, t.session_id, t.model, t.at_ms,
               b.input, b.output, b.cache_write, b.cache_read, b.total
          from (select distinct on (message_id) message_id, project, session_id, model, at_ms
                  from lines order by message_id, at_ms, total desc) t
          join (select distinct on (message_id) message_id, input, output, cache_write,
                       cache_read, total
                  from lines order by message_id, total desc, at_ms) b using (message_id)
    ), engine as (
        select g.message_id from given g
         where exists (select 1 from spawn_cost_messages c where c.message_id = g.message_id)
    ), yielded as (
        -- Held here but in an engine's record now (a fold on another
        -- connection that raced this one): the engines' alone.
        delete from spawn_cost_session_messages s
         where s.message_id in (select message_id from engine)
        returning 1
    ), held as (
        select h.message_id, h.at_ms,
               h.input_tokens::numeric + h.output_tokens::numeric
                 + h.cache_write_tokens::numeric + h.cache_read_tokens::numeric as total
          from spawn_cost_session_messages h
         where h.message_id in (select message_id from given)
           and h.message_id not in (select message_id from engine)
    ), added as (
        insert into spawn_cost_session_messages
            (message_id, project, session_id, model, at_ms, input_tokens, output_tokens,
             cache_write_tokens, cache_read_tokens, usd, rates, recorded_at_ms)
        select g.message_id, g.project, g.session_id, g.model, g.at_ms,
               g.input, g.output, g.cache_write, g.cache_read,
               spawn_cost_usd(p_prices -> g.model, g.input, g.output, g.cache_write,
                              g.cache_read),
               p_prices -> g.model, spawn_now_ms()
          from given g
         where g.message_id not in (select message_id from engine)
           and g.message_id not in (select message_id from held)
        on conflict (message_id) do nothing
        returning 1
    ), grown as (
        -- A larger usage replaces the held one, priced under the held
        -- model; an earlier time moves the time alone.
        update spawn_cost_session_messages m
           set input_tokens = case when g.total > h.total then g.input else m.input_tokens end,
               output_tokens = case when g.total > h.total then g.output else m.output_tokens end,
               cache_write_tokens = case when g.total > h.total then g.cache_write
                                         else m.cache_write_tokens end,
               cache_read_tokens = case when g.total > h.total then g.cache_read
                                        else m.cache_read_tokens end,
               usd = case when g.total > h.total
                          then spawn_cost_usd(p_prices -> m.model, g.input, g.output,
                                              g.cache_write, g.cache_read)
                          else m.usd end,
               rates = case when g.total > h.total then p_prices -> m.model else m.rates end,
               at_ms = least(m.at_ms, g.at_ms),
               recorded_at_ms = spawn_now_ms()
          from given g join held h on h.message_id = g.message_id
         where m.message_id = g.message_id and (g.total > h.total or g.at_ms < h.at_ms)
        returning 1
    ), marked as (
        insert into spawn_cost_session_files
            (file, inode, offset_bytes, length, modified_ms, read_at_ms)
        select f.file, f.inode, f.offset_bytes, f.length, f.modified_ms, spawn_now_ms()
          from jsonb_to_recordset(p_files)
               as f(file text, inode bigint, offset_bytes bigint, length bigint,
                    modified_ms bigint)
         where nullif(f.file, '') is not null and f.inode is not null
           and f.offset_bytes is not null and f.length is not null and f.modified_ms is not null
        on conflict (file) do update
           set inode = excluded.inode, offset_bytes = excluded.offset_bytes,
               length = excluded.length, modified_ms = excluded.modified_ms,
               read_at_ms = excluded.read_at_ms
        returning 1
    )
    -- `marked` runs whether read or not (a data-modifying WITH always does).
    select (select count(*) from added), (select count(*) from grown),
           (select count(*) from engine),
           jsonb_array_length(p_messages) - (select count(*) from lines)
      into v_counted, v_changed, v_engine, v_invalid;
    return jsonb_build_object('counted', v_counted, 'changed', v_changed, 'engine', v_engine,
                              'invalid', v_invalid);
end $$;

-- Who may call the mission functions: the owner (humans' CLI, the
-- controller) and the supervisor's login; not the reader's, and not the web
-- page's typing login (`human`, which may only call `spawn_human_input`,
-- `spawn_human_key`, `spawn_human_task`, `spawn_human_resume` and
-- `spawn_human_master_message`).
create or replace function spawn_mission_caller() returns text
language sql stable as $$
    select case when x.p is null or x.p in ('spawn_reader', 'human') then null
                -- The node gateway's login (spawn-node v1) calls only its
                -- four spawn_node_gw_* functions, and is nobody here.
                when x.p = spawn_login_role('spawn_node_gateway') then null
                when x.p = 'spawn_supervisor' then 'spawn_supervisor'
                else 'owner' end
      from (select spawn_principal() as p) x
$$;

-- The commit map of a history rewrite (objective 173). The owner rewrites
-- the history of a source (git filter-repo: every changed commit gets a new
-- id) while the event log keeps the old ids, so every reader that compares
-- a recorded id with git reads it through the map: `spawn commit-map load`
-- loads filter-repo's commit-map once (`spawn_commit_map_load`, owner only),
-- and `spawn_commit_now` reads a recorded id as the commit it is now. `old`
-- is the commit before the rewrite, `new` the one after it (null: the
-- rewrite dropped it). The map is never changed: a statement trigger
-- refuses every update, delete and truncate, and a load is either the
-- first or exactly the pairs loaded already.
create table if not exists spawn_commit_map (
    old text collate "C" primary key check (old ~ '^[0-9a-f]{40}$'),
    new text collate "C" check (new ~ '^[0-9a-f]{40}$')
);
revoke all on spawn_commit_map from public;
-- Byte order, not the database's locale (objective 190): the ids are hex,
-- and comparing them through the locale (strcoll) was most of a lookup's
-- cost. A map made before is altered once; its rows stay as they are.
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

create or replace function spawn_commit_map_unchanged() returns trigger
language plpgsql as $$
begin
    raise exception 'the commit map is never changed (objective 173): % refused', lower(tg_op)
        using errcode = '42501';
end $$;
drop trigger if exists spawn_commit_map_unchanged on spawn_commit_map;
create trigger spawn_commit_map_unchanged
    before update or delete or truncate on spawn_commit_map
    for each statement execute function spawn_commit_map_unchanged();
revoke execute on function spawn_commit_map_unchanged() from public;

-- A recorded commit id as the commit it is now: the map's `new` for an id
-- the map names (any case; null for a dropped commit), otherwise the id
-- itself. Null stays null. Every reader and fold that compares a recorded
-- id (a baseline, a base, a request's commit, a move's from and to) reads
-- it through this, both sides alike.
--
-- Fast (objective 190): SECURITY DEFINER with a SET clause cost about
-- 5.5 us a call on live. It is plpgsql run with the caller's rights and
-- no SET clause, its plan kept per session; the map is named with this
-- schema when it is made, so no caller's search_path reads another table.
-- `spawn_commit_now_rows` is the same translation as an SQL set-returning
-- function, which PostgreSQL inlines into a caller that joins it LATERAL
-- (an index scan on the map per row, no call): the polled readers use it.
-- (A scalar SQL function with a subquery is never inlined.) The callers
-- read the map with their own rights: the owner, and the restricted logins
-- granted SELECT on it. The map stays insert-once and owner-only: only
-- `spawn_commit_map_load` writes it.
do $$
begin
    execute format($f$
create or replace function spawn_commit_now(p_commit text) returns text
language plpgsql stable as $b$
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
create or replace function spawn_commit_now_rows(p_commit text) returns table (now text)
language sql stable as $b$
    select case when count(*) = 0 then p_commit else max(m.new) end
      from %1$I.spawn_commit_map m
     where m.old = lower(p_commit)
$b$
$f$, current_schema());
    -- Not public's (the gateway's ACL holds no store reader): the restricted
    -- logins read recorded commits through them as the owner does.
    execute 'revoke execute on function spawn_commit_now(text) from public';
    execute 'revoke execute on function spawn_commit_now_rows(text) from public';
    execute format('grant execute on function spawn_commit_now(text), spawn_commit_now_rows(text) to %I, %I',
                   spawn_login_role('spawn_supervisor'), spawn_login_role('spawn_reader'));
    execute format('grant select on spawn_commit_map to %I, %I',
                   spawn_login_role('spawn_supervisor'), spawn_login_role('spawn_reader'));
end
$$;

-- Load filter-repo's commit map (owner only): `p_pairs` a non-empty array
-- of `[old, new]` pairs, each old 40 hex characters, each new 40 hex or null
-- (a dropped commit), no old twice. On an empty map it inserts them and
-- returns how many; given exactly the pairs loaded already it returns that
-- count and changes nothing; any other map is refused: a map is loaded once
-- and never changed. The table is locked, so two loads never both insert.
create or replace function spawn_commit_map_load(p_pairs jsonb) returns integer
language plpgsql security definer as $$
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
                where jsonb_typeof(p) is distinct from 'array'
                   or jsonb_array_length(p) <> 2
                   or jsonb_typeof(p -> 0) is distinct from 'string'
                   or lower(p ->> 0) !~ '^[0-9a-f]{40}$'
                   or (jsonb_typeof(p -> 1) is distinct from 'null'
                       and (jsonb_typeof(p -> 1) is distinct from 'string'
                            or lower(p ->> 1) !~ '^[0-9a-f]{40}$'))) then
        raise exception 'a commit map pair is [old, new]: old 40 hex characters, new 40 hex characters or null (a dropped commit)';
    end if;
    if (select count(distinct lower(p ->> 0)) from jsonb_array_elements(p_pairs) p)
       <> jsonb_array_length(p_pairs) then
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
    if v_loaded = v_given
       and not exists (select 1 from jsonb_array_elements(p_pairs) p
                        where not exists (select 1 from spawn_commit_map m
                                           where m.old = lower(p ->> 0)
                                             and m.new is not distinct from lower(p ->> 1))) then
        return v_loaded;
    end if;
    raise exception 'a different commit map is loaded (% pairs): a map is loaded once and never changed',
                    v_loaded;
end $$;
do $$
begin
    execute format('alter function spawn_commit_map_load(jsonb) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_commit_map_load(jsonb) from public';
end
$$;

-- Closure: whether a task may be in `p_state`, given its mission's state,
-- whether the mission has a gate, and its resident's state (null for an
-- ephemeral worker). The one rule that closing a mission, retiring a
-- resident, the integrator's selection (the `GATED` query) and every task
-- transition follow:
-- - a closed state (cancelled, landed, accepted without a gate) always holds;
-- - an open mission's task, with a worker that is not retired, may be in any;
-- - a done mission with a gate takes in the work already handed out, and
--   asks nothing new of a worker: delivered (its report still comes),
--   reported (judged by the gate or reviewed), accepted and landing;
-- - a retired resident's work goes on only where it needs nothing more from
--   the worker: accepted and landing, for a mission with a gate that is not
--   dropped;
-- - a dropped mission's work goes on in no state.
-- Anything else is cancelled when the mission closes or the resident
-- retires, and no transition moves a task into it.
create or replace function spawn_task_may_continue(p_state text, p_mission_state text,
                                                   p_gated boolean, p_resident_state text)
returns boolean language sql immutable as $$
    select p_state in ('cancelled', 'landed')
        or (p_state = 'accepted' and not p_gated)
        or (p_mission_state in ('open', 'active') and p_resident_state is distinct from 'retired')
        or (p_gated and p_mission_state <> 'dropped' and p_state in ('accepted', 'landing'))
        or (p_gated and p_mission_state = 'done' and p_state in ('delivered', 'reported')
            and p_resident_state is distinct from 'retired')
$$;

-- The ONE canonical definition of whether a source still has a mission that
-- can gate its red-main condition. It matches the GATED projection in
-- spawn-postgres `missions.rs` exactly: a mission is gating while it is
-- `open`/`active`, or while it is `done` but still has a task the closure
-- rule lets continue (a non-cancelled/non-landed task for which
-- `spawn_task_may_continue` holds, e.g. a `delivered`/`reported` task whose
-- resident is not retired). Every red-ledger lifecycle site — the upgrade
-- reconcile, `mission.closed`, terminal task/resident transitions and the
-- `source.main_red`/`source.main_probe` inserts — uses this predicate so the
-- fold, the read projection and the integrator's retirement scan agree.
create or replace function spawn_source_has_gating_mission(p_source text)
returns boolean language sql stable as $$
    select exists (
        select 1
          from mission_missions m
         where m.sources ->> 0 = p_source
           and (
             m.state in ('open', 'active')
             or exists (
               select 1
                 from mission_tasks k
                 left join mission_residents r on r.agent_id = k.agent_id
                where k.mission_id = m.id
                  and k.state not in ('cancelled', 'landed')
                  and spawn_task_may_continue(k.state, m.state, true, r.state)
             )
           )
    );
$$;

-- Reap one source's red episode and probe ledger once the canonical
-- gating predicate is false. Called from the `mission.closed` and terminal
-- task branches after their state updates, so the ledger is removed the
-- instant the last continuing task ends; `spawn_control_refold` replays the
-- same branches and reproduces the empty ledger.
create or replace function spawn_reap_source_reds_if_ungated(p_source text)
returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    if p_source is not null and not spawn_source_has_gating_mission(p_source) then
        delete from mission_source_reds where source = p_source;
        delete from mission_source_red_probes where source = p_source;
    end if;
end $$;

-- Resolve a task's source and reap its ledger when that source no longer has
-- a gating mission. Used by every task transition that can end a continuing
-- task (gate verdict, landing, abort, over-budget, human decision, cancel).
create or replace function spawn_reap_source_reds_for_task(p_task bigint)
returns void language plpgsql as $$
declare
    v_source text;
begin
    select m.sources ->> 0 into v_source
      from mission_tasks k
      join mission_missions m on m.id = k.mission_id
     where k.id = p_task;
    perform spawn_reap_source_reds_if_ungated(v_source);
end $$;

-- Set-based reconcile for transitions that can affect many sources at once
-- (a resident retirement cancels that resident's tasks across missions):
-- reap red episodes for sources that have mission rows but no gating
-- mission, then probe ledgers for such sources once no red row remains.
-- Sources with no mission rows (mission-less standalone fixtures) keep both
-- their red and probe rows.
create or replace function spawn_reap_ungated_source_reds()
returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    delete from mission_source_reds r
     where exists (select 1 from mission_missions m
                   where m.sources ->> 0 = r.source)
       and not spawn_source_has_gating_mission(r.source);
    delete from mission_source_red_probes p
     where exists (select 1 from mission_missions m
                   where m.sources ->> 0 = p.source)
       and not exists (select 1 from mission_source_reds r where r.source = p.source);
end $$;

-- These lifecycle helpers are internal to the control fold (the store never
-- calls them directly); keep them out of the PUBLIC executable inventory
-- pinned by the api.rs ACL test, like the other fold internals.
revoke execute on function spawn_source_has_gating_mission(text) from public;
revoke execute on function spawn_reap_source_reds_if_ungated(text) from public;
revoke execute on function spawn_reap_source_reds_for_task(bigint) from public;
revoke execute on function spawn_reap_ungated_source_reds() from public;

-- Idempotent upgrade reconcile (moved here so it can call the canonical
-- predicate above): reap red episodes orphaned by missions that closed
-- before the fold gained this cleanup, then their probe ledgers. Runs on
-- every schema apply; a fresh schema has empty tables.
delete from mission_source_reds r
 where exists (select 1 from mission_missions m
               where m.sources ->> 0 = r.source)
   and not spawn_source_has_gating_mission(r.source);
delete from mission_source_red_probes p
 where exists (select 1 from mission_missions m
               where m.sources ->> 0 = p.source)
   and not exists (select 1 from mission_source_reds r where r.source = p.source);

-- Whether task `p_task` may move to `p_to` under the closure rule: its
-- current state and `p_to` both hold. False for a task that does not exist.
create or replace function spawn_task_may_move(p_task bigint, p_to text)
returns boolean language sql stable as $$
    select coalesce((
        select spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state)
               and spawn_task_may_continue(p_to, m.state, m.gate is not null, r.state)
          from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          left join mission_residents r on r.agent_id = k.agent_id
         where k.id = p_task), false)
$$;

-- Whether delivered task `p_task` may be reassigned: its mission is open or
-- active and the closure rule lets it end (`spawn_task_reassign_as` refuses
-- with 55000 otherwise). A gated mission closed `done` keeps its delivered
-- task, which may be restarted and not reassigned. The fleet board offers
-- the reassign by it (spawn-postgres `fleet::FLEET_BOARD`), so the reader
-- runs it, as its definer: the one rule, read where it is offered and
-- applied where it is taken.
create or replace function spawn_task_may_reassign(p_task bigint)
returns boolean language sql stable security definer as $$
    select exists (select 1 from mission_tasks k
                     join mission_missions m on m.id = k.mission_id
                    where k.id = p_task and m.state in ('open', 'active'))
       and spawn_task_may_move(p_task, 'cancelled')
$$;

-- The control stream (docs/fleet-architecture.md §10.1). Every change to a
-- mission, task or resident is one `control.recorded` event of session
-- `session_control`; the `mission_*` tables are its fold, written only by
-- `spawn_control_apply`, in the same transaction as the event. The checked
-- functions below validate against the tables, then record. Applying a
-- record never validates: the log is the truth, and replaying it must give
-- the same tables. `p_at` is the record's time and `p_event` its event's id
-- (a hold is named by its `source.held` event).
drop function if exists spawn_control_apply(jsonb, bigint);
create or replace function spawn_control_apply(p_record jsonb, p_at bigint, p_event bigint)
returns void language plpgsql as $$
declare
    v_type text := p_record ->> 'type';
    v_id bigint := (p_record ->> 'id')::bigint;
    v_accepted boolean;
    v_verdict text;
    v_mission bigint;
    v_accept text;
    v_source text;
begin
    perform spawn_lock_migrate_shared();
    case v_type
    when 'mission.added' then
        insert into mission_missions (id, text, origin, sources, created_at_ms, updated_at_ms)
        values (v_id, p_record ->> 'text', p_record ->> 'origin',
                coalesce(p_record -> 'sources', '[]'::jsonb), p_at, p_at);
    when 'mission.closed' then
        update mission_missions set state = p_record ->> 'state', summary = p_record ->> 'summary',
                                    updated_at_ms = p_at
         where id = v_id;
        -- Its work that the closure rule does not let go on is dropped.
        update mission_tasks k set state = 'cancelled', updated_at_ms = p_at
          from mission_missions m
         where m.id = k.mission_id and k.mission_id = v_id
           and not spawn_task_may_continue(k.state, m.state, m.gate is not null,
                   (select r.state from mission_residents r where r.agent_id = k.agent_id));
        -- Its closed tasks give their leases up, and so does a task over
        -- budget: no task of a closed mission continues it.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.mission_id = v_id and not spawn_coord_task_open(k.id);
        -- Issue #523 exit path A: reap the source-wide red ledger exactly
        -- when closing this mission leaves the source with no gating mission
        -- under the canonical invariant. A `done` mission that still has a
        -- continuing delivered/reported task keeps gating (the GATED
        -- projection still lists it), so its red episode and probe ledger
        -- stay and the red condition keeps the normal backoff path; the
        -- terminal task transition reaps them. Replaying the control log
        -- through `spawn_control_refold` runs the same fold and reproduces
        -- the ledger. A second gating mission sharing the source keeps both
        -- tables untouched.
        v_source := (select m.sources ->> 0 from mission_missions m where m.id = v_id);
        perform spawn_reap_source_reds_if_ungated(v_source);
    when 'task.assigned' then
        insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief,
                                   created_by, objective, scenario, model, reissue_of,
                                   continues, reassign_of, pinned, difficulty, preset_id,
                                   first_preset_id, quality_rejections, engine, model_label,
                                   created_at_ms, updated_at_ms)
        values (v_id, (p_record ->> 'mission_id')::bigint, p_record ->> 'kind',
                p_record ->> 'agent_id', p_record ->> 'session_id', p_record ->> 'brief',
                p_record ->> 'created_by', (p_record ->> 'objective')::integer,
                p_record ->> 'scenario', coalesce(p_record ->> 'model', 'default'),
                (p_record ->> 'reissue_of')::bigint, (p_record ->> 'continues')::bigint,
                (p_record ->> 'reassign_of')::bigint,
                coalesce((p_record ->> 'pinned')::boolean, false),
                -- Agent grading: a record from before it, or assigned
                -- without the catalog, names none of these (`l2`, no
                -- preset, no rejection). A re-issue or reassign names
                -- `first_preset_id` when it is not its `preset_id`, and
                -- the rejections it carries.
                coalesce(spawn_grade_rank(p_record ->> 'difficulty'), 2),
                p_record ->> 'preset_id',
                coalesce(p_record ->> 'first_preset_id', p_record ->> 'preset_id'),
                coalesce((p_record ->> 'quality_rejections')::integer, 0),
                p_record ->> 'engine',
                p_record ->> 'model_label',
                p_at, p_at);
        update mission_missions set state = 'active', updated_at_ms = p_at
         where id = (p_record ->> 'mission_id')::bigint and state = 'open';
    when 'mission.configured' then
        update mission_missions set gate = p_record ->> 'gate', accept = p_record ->> 'accept',
                                    budget = p_record -> 'budget',
                                    objectives = p_record -> 'objectives', updated_at_ms = p_at
         where id = v_id;
        -- A gate removed closes the mission's accepted tasks (nothing will
        -- land them): their leases go. A gate restored opens them again:
        -- they take their latest contract's leases back
        -- (spawn_coord_reopened_leases; spawn_mission_configure refused the
        -- gate if any collides).
        if p_record ->> 'gate' is null then
            delete from coord_leases l using mission_tasks k
             where l.task = k.id and k.mission_id = v_id and k.state = 'accepted';
        else
            insert into coord_leases (source, kind, path, mode, task, revision)
            select r.source, r.kind, r.path, r.mode, r.task, r.revision
              from spawn_coord_reopened_leases(v_id) r
            on conflict (task, kind, path) do nothing;
        end if;
    when 'mission.halted' then
        -- The halt the mission is in: this record, and the scenarios it
        -- names gone (a halt on the scenario floor).
        update mission_missions set halted = p_record ->> 'reason', halt_event = p_event,
                                    halt_at_ms = p_at,
                                    halt_gone = case when jsonb_typeof(p_record -> 'gone') = 'array'
                                                     then p_record -> 'gone' end,
                                    updated_at_ms = p_at
         where id = v_id;
    when 'mission.resumed' then
        -- The next gate records the source's main as the new baseline, and
        -- the scenario count as the new floor: a human who resumes has seen
        -- the scenarios as they are (only the owner changes them).
        -- The owner's resume and a person's from the page
        -- (`spawn_human_resume`, `by` human, naming its `halt`) fold alike.
        -- An automatic recovery (`by = 'auto-recovery'`, PR self-heal) counts
        -- against the bounded budget and stamps its time; any human/owner
        -- resume resets the budget and the cooldown anchor.
        update mission_missions set halted = null, baseline = null, gate_rejections = 0,
                                    gate_aborts = 0, gate_abort_due_ms = null,
                                    scenario_floor = 0, scenario_names = null,
                                    halt_event = null, halt_at_ms = null, halt_gone = null,
                                    gate_room_task = null,
                                    gate_room_since_ms = null,
                                    gate_room_last_ms = null, gate_room_waits = 0,
                                    gate_room_escalated = false, gate_host_faults = 0,
                                    gate_host_task = null, gate_host_due_ms = null,
                                    gate_base_disagrees = 0, gate_rejection_objective = null,
                                    auto_resume_count = case when p_record ->> 'by' = 'auto-recovery'
                                                             then auto_resume_count + 1 else 0 end,
                                    last_auto_resume_ms = case when p_record ->> 'by' = 'auto-recovery'
                                                               then p_at else null end,
                                    updated_at_ms = p_at
         where id = v_id;
    when 'mission.paused' then
        -- The owner holds the mission (`spawn_mission_pause`): the pause it
        -- is in is this record. Its halt, if any, stays as it is.
        update mission_missions set pause_event = p_event, pause_at_ms = p_at,
                                    pause_reason = p_record ->> 'reason',
                                    unpause_event = null, unpause_at_ms = null,
                                    updated_at_ms = p_at
         where id = v_id;
    when 'mission.unpaused' then
        -- The owner's resume of a paused mission: it clears the pause alone
        -- (a halt stays, for a second resume).
        update mission_missions set pause_event = null, pause_at_ms = null, pause_reason = null,
                                    unpause_event = p_event, unpause_at_ms = p_at,
                                    updated_at_ms = p_at
         where id = v_id;
    when 'source.moved' then
        -- The owner moved a source's main on purpose: a deploy behind
        -- Spawn's back (`spawn mission moved`), forward from where the last
        -- landing left it, or the integrator's landing of the owner's
        -- request (`spawn mission push`; the record names the `request`):
        -- the missions on that source take the new main as their baseline
        -- instead of halting at the next pass. The record names them (never
        -- a halted one, unless its halt was this very move: `clear`); a
        -- record from before it did moved every mission on the source at
        -- that baseline.
        -- The integrator's landing of an owner's request (it names the
        -- `request`) is the owner changing the scenario set, as a resume is
        -- (P28): the missions it moves take the scenarios as they are after
        -- it, so the floor starts again (0, no names) and their next gate sets
        -- it. The floor guards against a task's candidate deleting its judge:
        -- an owner's retirement of scenarios is not one, and halted every
        -- mission on the source at its next pass. A task judging does not
        -- start on a main ahead of its controller (P22's controller_behind),
        -- so the next gate counts the deployed scenarios. A move with no
        -- request (`spawn mission moved`) keeps the floor.
        update mission_missions set baseline = p_record ->> 'to', updated_at_ms = p_at,
                                    scenario_floor = case when p_record ? 'request' then 0
                                                          else scenario_floor end,
                                    scenario_names = case when p_record ? 'request' then null
                                                          else scenario_names end
         where sources ->> 0 = p_record ->> 'source'
           -- Both read through the commit map (objective 173): a baseline
           -- recorded before a history rewrite is the commit it is now.
           and spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'from')
           and (p_record -> 'missions' is null
                or id in (select m::bigint
                            from jsonb_array_elements_text(p_record -> 'missions') m));
        -- The `clear` list: missions whose only halt was the integrator's
        -- reading of this very move (main away from their baseline with no
        -- record). The owner's record is that explanation, so they are not
        -- halted any more and are judged again at the next pass.
        update mission_missions set halted = null, halt_event = null, halt_at_ms = null,
                                    halt_gone = null, updated_at_ms = p_at
         where jsonb_typeof(p_record -> 'clear') = 'array'
           and id in (select m::bigint
                        from jsonb_array_elements_text(p_record -> 'clear') m);
        -- An owner's landing also names the missions on the source with no
        -- baseline yet (new, or resumed), not halted: they take the new main
        -- as their first baseline, so a gate of theirs that was judging
        -- against the old main when it landed does not leave them at it.
        update mission_missions set baseline = p_record ->> 'to', updated_at_ms = p_at,
                                    scenario_floor = 0, scenario_names = null
         where sources ->> 0 = p_record ->> 'source' and baseline is null
           and jsonb_typeof(p_record -> 'without_baseline') = 'array'
           and id in (select m::bigint
                        from jsonb_array_elements_text(p_record -> 'without_baseline') m);
    when 'source.held' then
        -- The owner holds landings on a source (spawn_source_hold): the
        -- source's active hold is this one. A hold on a source already held
        -- renews it: the previous one ends here, with no record of its own.
        insert into mission_source_holds (source, hold, main, by, reason, held_at_ms, expires_ms)
        values (p_record ->> 'source', p_event, p_record ->> 'main', p_record ->> 'by',
                p_record ->> 'reason', p_at, (p_record ->> 'expires_ms')::bigint)
        on conflict (source) do update
           set hold = excluded.hold, main = excluded.main, by = excluded.by,
               reason = excluded.reason, held_at_ms = excluded.held_at_ms,
               expires_ms = excluded.expires_ms;
    when 'source.released', 'source.hold_expired' then
        -- The record that ends a hold: only the one naming the active hold.
        delete from mission_source_holds
         where source = p_record ->> 'source' and hold = (p_record ->> 'hold')::bigint;
    when 'source.main_red' then
        -- Main of a source is red on a check (the integrator, after a gate
        -- found it failing twice on the base with the same tests): the first
        -- record for the `(source, scenario)` episode starts the row, a later
        -- one for the SAME episode (another task's gate, or a later main red
        -- the same way) moves `main` and `failures` on and keeps
        -- `since_ms` and `event`. A red on a second scenario is a separate
        -- row with its own identity, not an overwrite.
        --
        -- The insert is skipped only when the source has mission rows but
        -- none of them still gate it under the canonical
        -- `spawn_source_has_gating_mission` invariant: no `open`/`active`
        -- mission and no `done` mission with a task the closure rule keeps
        -- continuing (delivered/reported, or accepted/landing). Such a
        -- ledger would have no later close to reap it and refold replays the
        -- same guard. A source with no mission rows (standalone fixtures
        -- that record a red directly) keeps the historical insert path; a
        -- `done` mission with a continuing reported task still gates, so the
        -- episode is inserted and the red condition keeps its normal
        -- backoff instead of spinning on a suppressed ledger.
        if not (
            exists (select 1 from mission_missions m
                     where m.sources ->> 0 = p_record ->> 'source')
            and not spawn_source_has_gating_mission(p_record ->> 'source')
        ) then
        insert into mission_source_reds (source, scenario, event, main, failures, since_ms,
                                         red_ms, tasks)
        values (p_record ->> 'source', p_record ->> 'scenario', p_event, p_record ->> 'main',
                p_record -> 'failures', p_at, p_at,
                jsonb_build_array((p_record ->> 'task')::bigint))
        on conflict (source, scenario) do update
           set main = excluded.main,
               failures = excluded.failures, red_ms = excluded.red_ms,
               tasks = mission_source_reds.tasks || excluded.tasks;
        end if;
    when 'source.main_probe' then
        -- A task candidate is judged while the source's main is red on a
        -- check, under red-unsolved diff semantics (issue #373): the next
        -- probe of the SAME candidate SHA is due an interval after this one.
        -- The probe ledger is source-level (one row per source, see the
        -- table comment): a probe may name a fresh candidate SHA; append it
        -- to the ledger so the fresh-SHA bypass fires exactly once per SHA on
        -- this red main and the store's due guard accepts the immediate
        -- probe. Records without a candidate (the legacy interval-only
        -- probe) leave the candidate list alone but still advance
        -- `probed_ms`.
        --
        -- Same canonical gating guard as `source.main_red`: never create a
        -- source probe ledger for a source that has mission rows but no
        -- gating mission under `spawn_source_has_gating_mission`.
        if not (
            exists (select 1 from mission_missions m
                     where m.sources ->> 0 = p_record ->> 'source')
            and not spawn_source_has_gating_mission(p_record ->> 'source')
        ) then
        insert into mission_source_red_probes (source, probed_ms, probed_candidates)
        values (p_record ->> 'source', p_at,
                case when coalesce(p_record ->> 'candidate', '') = ''
                     then '[]'::jsonb
                     else jsonb_build_array(p_record ->> 'candidate')
                end)
        on conflict (source) do update
           set probed_ms = excluded.probed_ms,
               probed_candidates = case
                   when coalesce(p_record ->> 'candidate', '') = ''
                       then mission_source_red_probes.probed_candidates
                   -- Parenthesize the ->> operand: the generic `?` operator
                   -- and `->>` share left-associative precedence, so without
                   -- parens this parses as (ledger ? p_record) ->> 'candidate'
                   -- and fails with "operator does not exist: jsonb ? jsonb".
                   when mission_source_red_probes.probed_candidates
                            ? (p_record ->> 'candidate')
                       then mission_source_red_probes.probed_candidates
                   else mission_source_red_probes.probed_candidates
                        || jsonb_build_array(p_record ->> 'candidate')
               end;
        end if;
    when 'source.main_green' then
        -- The red check passed on main's base (a probe's, or a later main's):
        -- green is SCENARIO-SCOPED — the producer emits this only when the
        -- gate's base_check equals this episode's scenario (integrate.rs),
        -- so delete exactly that `(source, scenario)` row; a red on another
        -- scenario stays. The source-level probe ledger ends with the last
        -- open red episode for the source.
        delete from mission_source_reds
         where source = p_record ->> 'source'
           and scenario = p_record ->> 'scenario';
        delete from mission_source_red_probes p
         where p.source = p_record ->> 'source'
           and not exists (select 1 from mission_source_reds r
                            where r.source = p.source);
    when 'task.rerouted' then
        -- Agent grading's rework step-up (docs/agent-grading.md,
        -- `spawn_task_reroute`): a task sent back runs its next revision on
        -- the stronger preset the record names, on that preset's model.
        -- `first_preset_id` stays: calibration counts the task for the
        -- preset it was first assigned to.
        update mission_tasks set preset_id = p_record ->> 'preset_id',
                                 model = p_record ->> 'model'
         where id = v_id;
    when 'task.held' then
        -- A landing that pushed nothing: its source is held. It stays
        -- `landing`, waiting behind that hold.
        update mission_tasks set held_by = (p_record ->> 'hold')::bigint where id = v_id;
    when 'task.delivered' then
        update mission_tasks set state = 'delivered', command_id = (p_record ->> 'command_id')::bigint,
                                 delivered_at_ms = p_at, updated_at_ms = p_at
         where id = v_id;
    when 'task.gated' then
        v_verdict := p_record ->> 'verdict';
        -- A verdict names the revision of the report it judged; one on
        -- another revision (or a task gone) moves nothing. A record from
        -- before it named none applies as it did.
        select k.mission_id, m.accept into v_mission, v_accept
          from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = v_id
           and (p_record ->> 'revision' is null
                or k.revisions = (p_record ->> 'revision')::integer);
        if v_mission is null then
            return;
        end if;
        update mission_tasks
           set state = case v_verdict
                         when 'accepted' then 'landing'
                         when 'rejected' then 'revise'
                         when 'conflict' then 'revise'
                         -- `incompatible`: the head passes the gate alone and
                         -- fails only merged with main (the integrator judged
                         -- both): sent back like `conflict`, never counted as
                         -- a rejection (docs/fleet-architecture.md §10.3).
                         when 'incompatible' then 'revise'
                         when 'stale' then case when v_accept = 'gate' then 'reported' else 'accepted' end
                         else state end,
               base = coalesce(p_record ->> 'base', base),
               candidate = case when v_verdict = 'accepted' then p_record ->> 'candidate'
                                when v_verdict in ('aborted', 'no_room', 'host_fault')
                                     then candidate end,
               gate_log = coalesce(p_record ->> 'log', gate_log),
               metric = case when v_verdict = 'accepted' then p_record ->> 'metric' else metric end,
               review_note = case when v_verdict in ('rejected', 'conflict', 'incompatible') then p_record ->> 'note'
                                  else review_note end,
               revisions = revisions + case when v_verdict in ('rejected', 'conflict', 'incompatible') then 1 else 0 end,
               -- Agent grading: only a quality rejection, never a conflict
               -- or an incompatible head (docs/agent-grading.md).
               quality_rejections = quality_rejections
                                    + case when v_verdict = 'rejected' then 1 else 0 end,
               -- The load-sensitive bound: set by its two evidences, kept
               -- by `no_room` and `stale` (no judging), cleared by every
               -- other verdict on the task (a released task's next gate
               -- starts the count again).
               gate_load_sensitive_pushed = case
                   when v_verdict in ('no_room', 'stale') then gate_load_sensitive_pushed
                   when v_verdict = 'host_fault'
                        and p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                       then p_record ->> 'pushed' end,
               gate_load_sensitive_scenarios = case
                   when v_verdict in ('no_room', 'stale') then gate_load_sensitive_scenarios
                   when v_verdict = 'host_fault'
                        and p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                        and jsonb_typeof(p_record -> 'sensitive') = 'array'
                       then p_record -> 'sensitive' end,
               gate_parked_pushed = case
                   when v_verdict in ('no_room', 'stale') then gate_parked_pushed
                   when v_verdict = 'host_fault'
                        and p_record ->> 'evidence' = 'load_sensitive_parked'
                       then p_record ->> 'pushed' end,
               -- A source-wide `main_red` observation (`host_fault` with
               -- evidence `main_red`, backoff 0) holds every gate on the
               -- source; it is not a per-task host fault and must not bump
               -- this task's wait timestamp, or the `(updated_at_ms, id)`
               -- fairness order would reorder two ready tasks across passes
               -- and starve the older one (issue: baseline database tests).
               updated_at_ms = case
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red'
                       then updated_at_ms
                   else p_at end
         where id = v_id;
        -- A verdict that leaves the task closed (a stale one accepting it by
        -- review once its mission's gate is gone) takes its leases with it.
        if not spawn_coord_task_open(v_id) then
            delete from coord_leases where task = v_id;
        end if;
        update mission_missions
           set baseline = coalesce(baseline, p_record ->> 'base'),
               gate_rejections = case v_verdict when 'rejected' then gate_rejections + 1
                                                when 'accepted' then 0 else gate_rejections end,
               -- The run's objective: the first rejection's task's, kept
               -- while every later one is a task of the same objective, null
               -- once one is not (null stays null for the run).
               gate_rejection_objective = case
                   when v_verdict = 'rejected' and gate_rejections = 0
                       then (select k.objective from mission_tasks k where k.id = v_id)
                   when v_verdict = 'rejected'
                       then case when gate_rejection_objective
                                      = (select k.objective from mission_tasks k where k.id = v_id)
                                 then gate_rejection_objective end
                   when v_verdict = 'accepted' then null
                   else gate_rejection_objective end,
               -- `no_room`: no room to judge (TMPDIR's free space, the
               -- host's memory or the test database, measured before the
               -- gate or by the gate's own floor), a fact about the host,
               -- not the work. It moves neither count.
               -- `host_fault`: the gate failed because the host did (the
               -- test database): neither count grows nor resets.
               gate_aborts = case v_verdict when 'aborted' then gate_aborts + 1
                                            when 'stale' then gate_aborts
                                            when 'no_room' then gate_aborts
                                            when 'host_fault' then gate_aborts
                                            else 0 end,
               -- The abort backoff due time: an aborted record carrying the
               -- server-stamped due_ms sets it; stale/no_room/host_fault leave
               -- the abort run and its wait as they were; every verdict that
               -- resets gate_aborts (accepted/rejected/...) clears the wait.
               gate_abort_due_ms = case
                   when v_verdict = 'aborted'
                        and jsonb_typeof(p_record -> 'due_ms') = 'number'
                       then (p_record ->> 'due_ms')::bigint
                   when v_verdict in ('stale', 'no_room', 'host_fault')
                       then gate_abort_due_ms
                   else null end,
               -- The mission's host faults in a row: a landing or a real
               -- verdict ends the run; `no_room` and `stale` leave it. The
               -- task waits until the record's `due_ms`.
               -- A red main (evidence `main_red`) is no host fault of the run:
               -- it leaves the run as it was, as `no_room` does; the
               -- source's red holds the gates instead of a backoff.
               -- A task parked by the load-sensitive bound ends the run:
               -- it is not judged again, so nothing waits behind it.
               gate_host_faults = case when v_verdict = 'host_fault'
                                            and p_record ->> 'evidence' = 'main_red'
                                           then gate_host_faults
                                       when v_verdict = 'host_fault'
                                            and p_record ->> 'evidence' = 'load_sensitive_parked'
                                           then 0
                                       when v_verdict = 'host_fault' then gate_host_faults + 1
                                       when v_verdict in ('no_room', 'stale') then gate_host_faults
                                       else 0 end,
               gate_host_task = case when v_verdict = 'host_fault'
                                          and p_record ->> 'evidence' = 'main_red'
                                         then gate_host_task
                                     when v_verdict = 'host_fault'
                                          and p_record ->> 'evidence' = 'load_sensitive_parked'
                                         then null
                                     when v_verdict = 'host_fault' then v_id
                                     when v_verdict in ('no_room', 'stale') then gate_host_task end,
               gate_host_due_ms = case when v_verdict = 'host_fault'
                                            and p_record ->> 'evidence' = 'main_red'
                                           then gate_host_due_ms
                                       when v_verdict = 'host_fault'
                                            and p_record ->> 'evidence' = 'load_sensitive_parked'
                                           then null
                                       when v_verdict = 'host_fault'
                                           then (p_record ->> 'due_ms')::bigint
                                       when v_verdict in ('no_room', 'stale')
                                           then gate_host_due_ms end,
               -- The mission's base disagreements in a row (objective 033):
               -- + 1 on a host fault with that evidence, kept by `no_room`
               -- and `stale`, ended by every other verdict (020's host faults
               -- included), a landing and a resume. The record that makes it
               -- 3 carries `alert`.
               gate_base_disagrees = case
                   when v_verdict = 'host_fault'
                        and p_record ->> 'evidence' = 'base_disagrees'
                       then gate_base_disagrees + 1
                   when v_verdict = 'host_fault' and p_record ->> 'evidence' = 'main_red'
                       then gate_base_disagrees
                   when v_verdict in ('no_room', 'stale') then gate_base_disagrees
                   else 0 end,
               -- The run is this task's: a `no_room` on another task starts
               -- a new one (no inherited backoff or age).
               gate_room_task = case v_verdict when 'no_room' then v_id
                                               when 'stale' then gate_room_task end,
               gate_room_since_ms = case when v_verdict = 'no_room' and gate_room_task = v_id
                                              then coalesce(gate_room_since_ms, p_at)
                                         when v_verdict = 'no_room' then p_at
                                         when v_verdict = 'stale' then gate_room_since_ms end,
               gate_room_last_ms = case v_verdict when 'no_room' then p_at
                                                  when 'stale' then gate_room_last_ms end,
               gate_room_waits = case when v_verdict = 'no_room' and gate_room_task = v_id
                                           then gate_room_waits + 1
                                      when v_verdict = 'no_room' then 1
                                      when v_verdict = 'stale' then gate_room_waits else 0 end,
               gate_room_escalated = case when v_verdict = 'no_room' and gate_room_task = v_id
                                               then gate_room_escalated
                                                    or coalesce((p_record ->> 'escalate')::boolean, false)
                                          when v_verdict = 'no_room'
                                               then coalesce((p_record ->> 'escalate')::boolean, false)
                                          when v_verdict = 'stale' then gate_room_escalated
                                          else false end,
               -- The floor rises only from a gating on the mission's baseline
               -- (P28, rev-e F1): one in flight across an owner's landing ends
               -- on the old main (`stale`, or any verdict) with the old
               -- controller's count, and must not raise the floor the landing
               -- started again. A `stale` one on the baseline counts as before.
               scenario_floor = case
                   when baseline is null
                        or spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'base')
                       then greatest(scenario_floor,
                                     coalesce((p_record ->> 'scenarios')::integer, 0))
                   else scenario_floor end,
               -- The names of the gating that set the floor: the latest at
               -- it (one at the floor with other names replaces them).
               scenario_names = case
                   when (baseline is null
                         or spawn_commit_now(baseline) = spawn_commit_now(p_record ->> 'base'))
                        and p_record ? 'scenarios'
                        and (p_record ->> 'scenarios')::integer >= scenario_floor
                        and (p_record ->> 'scenarios')::integer > 0
                       then case when jsonb_typeof(p_record -> 'scenario_names') = 'array'
                                 then p_record -> 'scenario_names' end
                   else scenario_names end,
               updated_at_ms = p_at
         where id = v_mission;
        -- A gate verdict can move the last continuing task of a done
        -- mission out of the gating set (e.g. reported -> revise); reap
        -- the source ledger through the canonical invariant.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.landed' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- A task that ends leaves the load-sensitive bound (rev-e F2): no
        -- board line, no release, for a task no gate judges again.
        update mission_tasks set state = 'landed',
                                 gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null,
                                 updated_at_ms = p_at
         where id = v_id;
        -- A landing ends its mission's run of host faults, and its run of
        -- bases that disagreed with themselves.
        update mission_missions set gate_host_faults = 0, gate_host_task = null,
                                    gate_host_due_ms = null, gate_base_disagrees = 0
         where id = (select mission_id from mission_tasks where id = v_id);
        -- Every mission on the same source sees the same main: the landing
        -- moves its own mission's baseline, and those of the other missions
        -- it names (spawn_integrator_record: the ones whose baseline was its
        -- `from`, not halted). A record from before it named them moved
        -- every mission on the source that had a baseline.
        update mission_missions m set baseline = p_record ->> 'to', updated_at_ms = p_at
          from mission_missions own join mission_tasks k on k.mission_id = own.id
         where k.id = v_id
           and (m.id = own.id
                or (p_record -> 'missions' is null
                    and m.baseline is not null and m.sources ->> 0 = own.sources ->> 0)
                or m.id in (select x::bigint
                              from jsonb_array_elements_text(p_record -> 'missions') x));
        -- The landed task is no longer continuing; reap if its source has
        -- no gating mission left.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.aborted' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- Over budget: the work is dropped, and it counts toward the abort halt.
        update mission_tasks set state = 'cancelled', review_note = p_record ->> 'reason',
                                 gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null,
                                 updated_at_ms = p_at
         where id = v_id;
        update mission_missions set gate_aborts = gate_aborts + 1, updated_at_ms = p_at
         where id = (select mission_id from mission_tasks where id = v_id);
        -- A task that leaves the gate ends its run of `no_room`.
        update mission_missions set gate_room_task = null, gate_room_since_ms = null,
                                    gate_room_last_ms = null, gate_room_waits = 0,
                                    gate_room_escalated = false, updated_at_ms = p_at
         where gate_room_task = v_id;
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.over_budget' then
        -- Over budget: the task is bigger than its budget, not a failed
        -- gate. Its work is kept on its branch and its objective's next
        -- task continues it (`task.assigned` naming `continues`), so the
        -- task leaves flight and counts toward no halt: the mission's
        -- gate_aborts and gate_rejections stay as they were
        -- (docs/fleet-architecture.md §10.4).
        update mission_tasks set state = 'cancelled', review_note = p_record ->> 'reason',
                                 gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null,
                                 over_budget = true, updated_at_ms = p_at
         where id = v_id;
        -- Its leases wait for its continuation; a task of no objective has
        -- none (spawn_coord_handover_predecessor), so its leases go.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.id = v_id and k.objective is null;
        -- A task that leaves the gate ends its run of `no_room`.
        update mission_missions set gate_room_task = null, gate_room_since_ms = null,
                                    gate_room_last_ms = null, gate_room_waits = 0,
                                    gate_room_escalated = false, updated_at_ms = p_at
         where gate_room_task = v_id;
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.reported' then
        update mission_tasks set state = 'reported', report = p_record ->> 'report',
                                 report_contract = p_record -> 'handoff' ->> 'contract',
                                 updated_at_ms = p_at
         where id = v_id;
    when 'task.reviewed' then
        v_accepted := (p_record ->> 'accepted')::boolean;
        -- A review names the revision of the report it judged; one on another
        -- revision moves nothing (a record from before it named none applies).
        update mission_tasks
           set state = case when v_accepted then 'accepted' else 'revise' end,
               review_note = case when v_accepted then review_note else p_record ->> 'note' end,
               revisions = revisions + case when v_accepted then 0 else 1 end,
               quality_rejections = quality_rejections + case when v_accepted then 0 else 1 end,
               updated_at_ms = p_at
         where id = v_id
           and (p_record ->> 'revision' is null
                or revisions = (p_record ->> 'revision')::integer);
        -- Accepted with no gate to land it, the task is closed: its leases go.
        delete from coord_leases where task = v_id and not spawn_coord_task_open(v_id);
        -- A human accept/reject verdict can move the task to accepted/revise
        -- and thus out of the done-mission continuing set.
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.released' then
        -- A person releases a task the load-sensitive bound parked
        -- (`spawn task release`): its next gate judges it, and the count
        -- starts again. Only its own columns move.
        update mission_tasks set gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null,
                                 gate_parked_pushed = null, updated_at_ms = p_at
         where id = v_id;
    when 'task.cancelled' then
        -- A closed task gives its leases up.
        delete from coord_leases where task = v_id;
        -- `by` names who cancelled (spawn_task_cancel_by), read by the
        -- scorecard, not by the fold.
        update mission_tasks set state = 'cancelled',
                                 gate_load_sensitive_pushed = null,
                                 gate_load_sensitive_scenarios = null, gate_parked_pushed = null,
                                 updated_at_ms = p_at
         where id = v_id;
        -- A cancel of a task of the objective every rejection of the
        -- mission's run was ends that run, whoever cancels it: a yield
        -- (either rule's: three rejections of one objective, or its failed
        -- attempts), the owner's cancel, or the objective solved on the base.
        -- The objective's work is set aside, so the next rejection starts a
        -- run of its own and is not mixed with a run whose objective is gone.
        update mission_missions m set gate_rejections = 0, gate_rejection_objective = null,
                                      updated_at_ms = p_at
          from mission_tasks k
         where k.id = v_id and m.id = k.mission_id
           and m.gate_rejection_objective = k.objective;
        -- A task that leaves the gate ends its run of `no_room`.
        update mission_missions set gate_room_task = null, gate_room_since_ms = null,
                                    gate_room_last_ms = null, gate_room_waits = 0,
                                    gate_room_escalated = false, updated_at_ms = p_at
         where gate_room_task = v_id;
        perform spawn_reap_source_reds_for_task(v_id);
    when 'task.stolen' then
        -- A queued task moved, unstarted, to an idle resident of its pool
        -- (objective 239, spawn_task_steal): its worker is the taker now.
        update mission_tasks set session_id = p_record ->> 'to_session',
                                 agent_id = p_record ->> 'to_agent', stolen_at_ms = p_at,
                                 updated_at_ms = p_at
         where id = v_id;
    when 'resident.proposed' then
        insert into mission_residents (name, agent_id, session_id, charter, proposed_by,
                                       pool, created_at_ms, updated_at_ms)
        values (p_record ->> 'name', 'agent_resident_' || (p_record ->> 'name'),
                'session_resident_' || (p_record ->> 'name'), p_record ->> 'charter',
                p_record ->> 'proposed_by', p_record ->> 'pool', p_at, p_at)
        on conflict (name) do update
           set charter = excluded.charter, pool = excluded.pool, updated_at_ms = p_at;
    when 'resident.approved' then
        update mission_residents set state = 'approved', approved_by = 'human', updated_at_ms = p_at
         where name = p_record ->> 'name';
    when 'resident.retired' then
        update mission_residents set state = 'retired', updated_at_ms = p_at
         where name = p_record ->> 'name';
        -- Its work that the closure rule does not let go on is dropped.
        update mission_tasks k set state = 'cancelled', updated_at_ms = p_at
          from mission_missions m, mission_residents r
         where m.id = k.mission_id and r.agent_id = k.agent_id
           and r.name = p_record ->> 'name'
           and not spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state);
        -- Its closed tasks give their leases up.
        delete from coord_leases l using mission_tasks k, mission_residents r
         where l.task = k.id and r.agent_id = k.agent_id and r.name = p_record ->> 'name'
           and not spawn_coord_task_open(k.id);
        -- Retiring a resident can end the continuing-task predicate for
        -- sources across its tasks; run the set-based reconcile.
        perform spawn_reap_ungated_source_reds();
    when 'host.disk' then
        -- A fact about this host's free disk (spawn loop, crate disk.rs):
        -- read from the log, folded into no table.
        null;
    when 'host.storage' then
        -- A sample of what the transcript archive and Claude Code's own
        -- transcripts hold (spawn loop, crate storage.rs): read from the
        -- log by `/api/fleet`'s storage figures, folded into no table.
        null;
    when 'host.core_lines' then
        -- An hourly sample of every Core lines figure that has a value
        -- (spawn loop, crate core_lines_sample.rs, objective 090): read from
        -- the log by `/api/core-lines`' 7-day trends, folded into no table.
        null;
    when 'host.storage_bytes' then
        -- A daily reading of the real bytes on disk of each storage source,
        -- each extent counted once (spawn loop, crate storage_bytes.rs,
        -- objective 180): read from the log, folded into no table.
        null;
    when 'host.judge' then
        -- The model judge's calls began failing (`down`) or answered again
        -- (`up`): one record per crossing (spawn loop, crate judge_watch.rs),
        -- read from the log by the alert step, folded into no table.
        null;
    when 'host.gc' then
        -- One systemic auto-GC sweep audit record (`spawn_gc_sweep` /
        -- `spawn gc --apply`), read from the log for audit, folded into no
        -- table.
        null;
    when 'alert.fired' then
        -- An alert's one occurrence (spawn loop, crate alerts.rs): one row
        -- per key, and a second `fired` for it is refused (also by
        -- `spawn_alert_record`, the writer). A notice never clears.
        if exists (select 1 from spawn_alerts where key = p_record ->> 'key') then
            raise exception 'alert % was already fired', p_record ->> 'key';
        end if;
        insert into spawn_alerts (key, kind, subject, state, notice, text, evidence,
                                  fired_event_id, fired_at_ms)
        values (p_record ->> 'key', p_record ->> 'kind', p_record ->> 'subject',
                case when coalesce((p_record ->> 'notice')::boolean, false)
                     then 'notice' else 'open' end,
                coalesce((p_record ->> 'notice')::boolean, false),
                p_record ->> 'text', coalesce(p_record -> 'evidence', '{}'::jsonb),
                p_event, p_at);
    when 'deploy.finished' then
        -- How a deploy of the live system ended (deploy/deploy.sh, through
        -- spawn_deploy_record): read by the alert step (`deploy_failed`),
        -- folded into no table.
        null;
    when 'objective.verified' then
        -- A look at the running product after an objective landed (`spawn
        -- verify`, through spawn_verification_record, objective 133): read
        -- by `spawn verify list` and /api/verifications, folded into no table.
        null;
    when 'backup.dumped', 'backup.bundled', 'backup.verified', 'backup.stored',
         'backup.drilled.transcripts', 'backup.drilled.missions',
         'backup.drilled.controllers', 'backup.drilled.sync' then
        -- What `spawn backup` did (crate backup.rs; `backup.stored`: a
        -- `spawn store put` run, its manifest's key): read from the log by the
        -- next run, folded into no table. What a copy holds is in its record
        -- (its events, watermark and sha256), so the drill compares a
        -- restore with the record and not with the live database
        -- (docs/storage.md, "Where state lives").
        null;
    when 'alert.judged' then
        -- The owner's verdict on an alert (`spawn alert judge`, objective
        -- 092): `right` (objective 148), `false`, `stale` or `duplicate`,
        -- once, never on a notice. `right` changes nothing else: an open
        -- alert stays open (its condition clears it later, and it keeps its
        -- verdict), a cleared one keeps its clearing. Every other verdict
        -- clears an open alert (cleared evidence {judged}); a cleared one
        -- keeps its cleared evidence and gains the verdict.
        if p_record ->> 'verdict' is null
           or p_record ->> 'verdict' not in ('right', 'false', 'stale', 'duplicate') then
            raise exception 'an alert verdict is right, false, stale or duplicate: %', p_record;
        end if;
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and not notice and verdict is null) then
            raise exception 'alert % cannot be judged: no such alert, a notice, or judged already',
                            p_record ->> 'key';
        end if;
        if p_record ->> 'verdict' = 'right' then
            update spawn_alerts
               set verdict = 'right', judged_at_ms = p_at
             where key = p_record ->> 'key';
        else
            update spawn_alerts
               set verdict = p_record ->> 'verdict', judged_at_ms = p_at,
                   state = 'cleared',
                   cleared_event_id = coalesce(cleared_event_id, p_event),
                   cleared_at_ms = coalesce(cleared_at_ms, p_at),
                   cleared_evidence = coalesce(cleared_evidence,
                                               jsonb_build_object('judged', p_record ->> 'verdict'))
             where key = p_record ->> 'key';
        end if;
    when 'alert.updated' then
        -- An open alert's text and evidence as its condition is now
        -- (objective 219: `unverified_landings` says the count of the
        -- current reading). Only those two change: its fire, state and
        -- verdict stay. Checked by spawn_alert_record before it is written;
        -- a row that is not the open alert of that kind and subject is left
        -- as it is.
        update spawn_alerts
           set text = p_record ->> 'text',
               evidence = coalesce(p_record -> 'evidence', '{}'::jsonb)
         where key = p_record ->> 'key' and state = 'open' and not notice
           and kind = p_record ->> 'kind' and subject = p_record ->> 'subject';
    when 'alert.cleared' then
        -- What cleared an alert, once: the row must be open (a notice never
        -- clears, and a cleared alert is cleared at most once).
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and state = 'open') then
            raise exception 'alert % is not open: nothing to clear', p_record ->> 'key';
        end if;
        update spawn_alerts
           set state = 'cleared', cleared_event_id = p_event, cleared_at_ms = p_at,
               cleared_evidence = coalesce(p_record -> 'evidence', '{}'::jsonb)
         where key = p_record ->> 'key';
    when 'host.messages_marked' then
        -- The first `spawn loop` whose Bridge types each message's marker
        -- started (spawn_host_record writes one, once): a command never
        -- typed is a message whose taking is tracked from then on
        -- (spawn_command_message). Read from the log, folded into no table.
        null;
    when 'host.loop_started' then
        -- `spawn loop` started (its boot id and start time): the recovery
        -- reads it to tell an execution whose end this loop found after a
        -- host restart from one it watched fail (spawn_host_record).
        null;
    when 'execution.interrupted' then
        -- One interruption of one execution: how it ended (or how a turn
        -- failed) with its cause, its evidence and the path back. Read from
        -- the log by the next pass, this one and after a restart, folded
        -- into no table (spawn_host_record).
        null;
    when 'execution.cleared' then
        -- The wait an interruption opened is over: what showed the cause
        -- gone and how long it held. Read from the log, folded into no
        -- table (spawn_host_record).
        null;
    when 'task.restarted' then
        -- A delivered task's worker is given a fresh execution of its own
        -- native session (spawn_task_restart): the dispatcher stops the
        -- running one and resumes the session, reading the record from the
        -- log. The task stays delivered, so nothing is folded.
        -- A remote-dead restart (PR self-heal root cause 7: the task's latest
        -- remote agent job is dead_letter and `spawn task restart` re-dispatches
        -- it) carries `redispatch: true` and `revisions`; fold the task back
        -- to `assigned` (first delivery) or `revise` (a revision round) so the
        -- CLI's fresh agent delivery (or the automatic remote-redispatch pass)
        -- can enqueue a new job. The reset is folded here so
        -- spawn_control_refold replays it.
        if coalesce((p_record ->> 'redispatch')::boolean, false) then
            -- This record's legacy shape names the task `task` (not `id`),
            -- unlike the other task.* records; the fold's v_id is null here.
            update mission_tasks
               set state = case when coalesce((p_record ->> 'revisions')::integer, 0) > 0
                                then 'revise' else 'assigned' end,
                   updated_at_ms = p_at
             where id = (p_record ->> 'task')::bigint;
        end if;
    when 'task.report_unfinished' then
        -- A report still a draft, not taken (spawn_task_report_unfinished):
        -- the task stays delivered, so nothing is folded.
        null;
    when 'task.fork_failed' then
        -- The dispatcher could not fork an objective task's workspace from
        -- its predecessor's work (spawn_task_fork_failed): read from the
        -- log, folded into no table.
        null;
    when 'source.push_requested' then
        -- The owner asked for a commit on a source's main (`spawn mission
        -- push`): a request the integrator applies between its steps, read
        -- from the log, folded into no table. Its outcome names it: a
        -- `source.moved` (which moves the baselines) or a
        -- `source.push_refused`.
        null;
    when 'source.push_refused' then
        -- The integrator could not apply an owner's request (a conflict, a
        -- commit not in the source, main moving under it twice): main and
        -- every baseline stay where they were.
        null;
    when 'source.push_no_verdict' then
        -- An owner judging of a request ended with no verdict (the host's
        -- fault, an abort, a base that disagreed with itself, ...): the
        -- request stays pending, judged again after its backoff. It names
        -- the request, the reason and where the gate's log is kept
        -- (spawn-cli integrate/retained.rs). No outcome: folded into no table.
        null;
    when 'integrator.draining', 'integrator.drained', 'integrator.drain_expired' then
        -- The integrator's drain (spawn_integrator_record): read from the
        -- log, folded into no table.
        null;
    when 'integrator.started' then
        -- Who an integrator start that took the lock is (objective 234,
        -- spawn_integrator_record): read from the log, folded into no table.
        null;
    when 'objective.solved' then
        -- The objective's scenario passes at a base commit main already
        -- holds, so no task of it can change anything: the assignment rule
        -- reads this record as a landing (OBJECTIVE_LANDINGS), and the task
        -- it ends is cancelled on it. No task of it is continued, so the
        -- leases its closed tasks kept (over budget) go. The record names
        -- the mission by `id` (integrate/landing.rs), the task by `task`.
        if v_id is not null and p_record ->> 'objective' ~ '^[0-9]{1,6}$' then
            delete from coord_leases l using mission_tasks k
             where l.task = k.id
               and k.mission_id = v_id
               and k.objective = (p_record ->> 'objective')::integer
               and not spawn_coord_task_open(k.id);
        end if;
    when 'objective.retired' then
        -- An objective retired by hand (spawn_objective_retire, objective
        -- 210): closed whatever its kind. The first record wins.
        insert into mission_retired_objectives (mission_id, objective, by, reason, caller,
                                                event, at_ms)
        values (v_id, (p_record ->> 'objective')::integer, p_record ->> 'by',
                p_record ->> 'reason', p_record ->> 'caller', p_event, p_at)
        on conflict (mission_id, objective) do nothing;
        -- No task of it is continued: the leases its closed tasks kept (over
        -- budget) go.
        delete from coord_leases l using mission_tasks k
         where l.task = k.id and k.mission_id = v_id
           and k.objective = (p_record ->> 'objective')::integer
           and not spawn_coord_task_open(k.id);
    when 'task.shadow_gated' then
        -- A gate runner's judging of a copy of what the primary judged
        -- (the shadow track, retired in ADR-008 Purge-2A; its records stay
        -- in the log), beside the primary's verdict: it
        -- decides nothing, so it changes no task, landing, halt or count.
        -- Read from the log (the supervisor's digest), folded into no table.
        null;
    when 'task.contracted' then
        -- A task's contract (spawn_task_contract): every revision is kept,
        -- and the task holds the latest one's leases while it is open. A
        -- continuation's contract takes over the leases its predecessor
        -- kept when it went over budget (spawn_coord_handover_predecessor,
        -- the rule spawn_task_contract exempts it by).
        -- `valid_digests` carries the previous revision's forward when this
        -- one only extends it with shared leases (spawn_coord_valid_digests).
        insert into coord_contracts (task, revision, mission, source, digest, contract,
                                     valid_digests, event, at_ms)
        values (v_id, (p_record ->> 'revision')::integer,
                (p_record -> 'contract' ->> 'mission')::bigint,
                p_record -> 'contract' ->> 'source', p_record ->> 'digest',
                p_record -> 'contract',
                spawn_coord_valid_digests(v_id, (p_record ->> 'revision')::integer,
                                          p_record ->> 'digest', p_record -> 'contract'),
                p_event, p_at)
        on conflict (task, revision) do nothing;
        delete from coord_leases
         where task = v_id or task = spawn_coord_handover_predecessor(v_id);
        insert into coord_leases (source, kind, path, mode, task, revision)
        -- `exclusive` sorts first: a path leased both ways is held exclusive.
        select p_record -> 'contract' ->> 'source', p.kind, p.root #>> '{}',
               min(l.lease ->> 'mode'), v_id, (p_record ->> 'revision')::integer
          from jsonb_array_elements(p_record -> 'contract' -> 'leases') as l(lease)
         cross join lateral jsonb_each(l.lease -> 'path') as p(kind, root)
         where spawn_coord_task_open(v_id)
         group by p.kind, p.root #>> '{}';
    when 'task.drifted' then
        -- What a move under an open task means for it (the integrator's
        -- for main, the dispatcher's for a sibling's checkpoint): the
        -- dispatcher reads it from the log. Folded into no table.
        null;
    when 'decision.recorded' then
        -- A decision of the supervisor or the owner (spawn_decision_record),
        -- in force until one supersedes it. The first record of a digest
        -- wins.
        insert into coord_decisions (digest, about, about_id, supersedes, text, decision,
                                     event, at_ms)
        values (p_record ->> 'digest', p_record -> 'decision' -> 'about' ->> 'type',
                (p_record -> 'decision' -> 'about' ->> 'id')::bigint,
                p_record -> 'decision' -> 'supersedes' ->> 'digest',
                p_record -> 'decision' ->> 'text', p_record -> 'decision', p_event, p_at)
        on conflict (digest) do nothing;
        update coord_decisions set superseded_by = p_record ->> 'digest'
         where digest = p_record -> 'decision' -> 'supersedes' ->> 'digest'
           and superseded_by is null;
    when 'legacy.imported' then
        -- A row from before the control stream, as it was.
        case p_record ->> 'table'
        when 'mission_missions' then
            -- Columns added after the import take their defaults.
            insert into mission_missions
            select * from jsonb_populate_record(null::mission_missions,
                jsonb_build_object('accept', 'review', 'scenario_floor', 0,
                                   'gate_rejections', 0, 'gate_aborts', 0, 'gate_room_waits', 0,
                                   'gate_room_escalated', false, 'gate_host_faults', 0)
                || (p_record -> 'row'));
        when 'mission_residents' then
            insert into mission_residents
            select * from jsonb_populate_record(null::mission_residents, p_record -> 'row');
        when 'mission_tasks' then
            insert into mission_tasks
            select * from jsonb_populate_record(null::mission_tasks,
                jsonb_build_object('model', 'default', 'pinned', false, 'difficulty', 2,
                                   'quality_rejections', 0, 'over_budget', false)
                || (p_record -> 'row'));
        else
            raise exception 'legacy record of unknown table %', p_record ->> 'table';
        end case;
    when 'follow_up.set' then
        -- A follow-up reminder the owner or the supervisor set. The writer
        -- assigns `id` from `spawn_follow_ups_id_seq` and carries it in the
        -- record, so live apply and `spawn_control_refold` insert the same
        -- primary key (the log is the truth; apply never validates).
        insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by,
                                     set_at_ms, status)
        values (v_id, p_record ->> 'session_id', p_record ->> 'key',
                (p_record ->> 'due_ms')::bigint, p_record ->> 'note',
                p_record ->> 'set_by', p_at, 'open');
    when 'follow_up.cancelled' then
        -- Monotone close: only an open row moves to cancelled. A repeated
        -- fold (refold after the row was already closed by an earlier record
        -- in the same replay cannot happen, but the guard keeps the fold
        -- idempotent) writes nothing.
        update spawn_follow_ups
           set status = 'cancelled', closed_at_ms = p_at
         where id = v_id and status = 'open';
    when 'follow_up.told' then
        -- Monotone close with the command that delivered the reminder.
        update spawn_follow_ups
           set status = 'told', closed_at_ms = p_at,
               told_command_id = (p_record ->> 'command_id')::bigint
         where id = v_id and status = 'open';
    else
        raise exception 'unknown control record %', v_type;
    end case;
end $$;

-- Maps a mission id to a strictly positive int4 key in NS_MISSION (1399957402),
-- reserving key 0 exclusively for global / cross-mission control operations.
create or replace function spawn_mission_lock_key(p_mission bigint) returns integer
language sql immutable parallel safe as $$
    select case
             when p_mission is null or p_mission <= 0 then 0
             when p_mission <= 2147483647 then p_mission::integer
             else ((hashtext(p_mission::text) & 2147483647) | 1)
           end
$$;
revoke execute on function spawn_mission_lock_key(bigint) from public;

-- Append one record to the control stream and fold it into the tables.
create or replace function spawn_control_record(p_record jsonb)
returns bigint language plpgsql as $$
declare
    v_id bigint;
    v_at bigint;
begin
    perform spawn_lock_migrate_shared();
    select a.out_id, a.out_at into v_id, v_at
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', null,
                                jsonb_build_object('name', 'control.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    -- A host fault is judged again `backoff_ms` after its own record: its
    -- `due_ms` is the record's time plus that, which only the append knows.
    -- It is written into the record in the transaction that appends it, so
    -- no reader ever sees the record without it.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'host_fault'
       and jsonb_typeof(p_record -> 'backoff_ms') = 'number' then
        p_record := p_record || jsonb_build_object(
            'due_ms', v_at + (p_record ->> 'backoff_ms')::numeric::bigint);
        update spawn_events
           set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    -- Infrastructure `aborted` (gate setup refused, exit 3 / CannotJudge's
    -- abort row) gets the same server-stamped due time from its controlled
    -- 15/60/180 s backoff, so the fold stores `gate_abort_due_ms` and the
    -- integrator's gate_wait spaces the hits instead of welding the mission
    -- halt inside a minute (production task #4: three exit 3 in 63 s).
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'aborted'
       and jsonb_typeof(p_record -> 'backoff_ms') = 'number' then
        p_record := p_record || jsonb_build_object(
            'due_ms', v_at + (p_record ->> 'backoff_ms')::numeric::bigint);
        update spawn_events
           set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    -- An owner's hold expires `bound_s` after its own record, the same way.
    if p_record ->> 'type' = 'source.held' and jsonb_typeof(p_record -> 'bound_s') = 'number' then
        p_record := p_record || jsonb_build_object(
            'expires_ms', v_at + (p_record ->> 'bound_s')::numeric::bigint * 1000);
        update spawn_events
           set kind = jsonb_set(kind, '{detail,record}', p_record)
         where id = v_id;
    end if;
    perform spawn_control_apply(p_record, v_at, v_id);
    return v_id;
end $$;

-- Rebuild the tables from the log. Ids come from the records, so the
-- identity sequences stay ahead of every row.
create or replace function spawn_control_refold()
returns void language plpgsql as $$
declare
    v_event record;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    delete from mission_source_holds;
    delete from mission_retired_objectives;
    delete from mission_source_reds;
    delete from mission_source_red_probes;
    delete from spawn_alerts;
    delete from coord_leases;
    delete from coord_contracts;
    delete from coord_decisions;
    delete from mission_tasks;
    delete from mission_residents;
    delete from mission_missions;
    delete from spawn_follow_ups;
    for v_event in
        select e.id, e.kind -> 'detail' -> 'record' as record, e.recorded_at_ms
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         order by e.session_seq
    loop
        perform spawn_control_apply(v_event.record, v_event.recorded_at_ms, v_event.id);
    end loop;
end $$;

-- Whether `p_source` is a mission source Spawn hands to git: an absolute
-- path, an https:// or ssh:// URL, or ssh's `user@host:path`. Nothing that
-- names another transport (`ext::`, `fd::`, `file://`), nothing relative,
-- nothing that begins like an option, no whitespace or control character in
-- a URL. The controller's git also allows only file, https and ssh
-- (GIT_ALLOW_PROTOCOL), so a source stored before this check still reaches
-- no other transport. Mirrors `MissionSource::parse` in spawn-cli.
create or replace function spawn_source_allowed(p_source text)
returns boolean language sql immutable as $$
    select p_source is not null
       and length(p_source) <= 4096
       and (p_source ~ '^/[^[:cntrl:]]*$'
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
    -- Every source is one git runs as the owner: a checked shape, and from
    -- the supervisor only one a human already gave a mission. The supervisor
    -- reads text other agents write; it never introduces a repository.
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
    perform spawn_control_record(jsonb_build_object(
        'type', 'mission.added', 'id', v_id, 'text', p_text,
        'origin', case when v_caller = 'spawn_supervisor' then 'spawn_supervisor'
                       else coalesce(p_origin, 'human') end,
        'sources', coalesce(p_sources, '[]'::jsonb)));
    return v_id;
end $$;

-- Who cancels, as a `task.cancelled` record names it (`by`): the caller of
-- a checked function, `spawn_supervisor` for the supervisor's login and
-- `human` for the owner's (the CLI; Spawn's loops record their own
-- cancellations under their names: `spawn-integrate`, `spawn-dispatch`).
-- The scorecard tells a person's cancellation from Spawn's by it
-- (docs/design.md §15); a record from before it names none, and counts as
-- a person's.
create or replace function spawn_task_cancel_by() returns text
language sql stable as $$
    select case spawn_mission_caller() when 'spawn_supervisor' then 'spawn_supervisor'
                                       else 'human' end
$$;

-- A close or a retirement cancels, in its fold, the work the closure rule
-- does not let go on. Its writer then gives each task of `p_open` (the ones
-- open before the close) that the fold cancelled its own `task.cancelled`
-- record, so the task's stages end with `cancelled`. The record repeats what
-- the fold did; the fold itself never appends, so replaying the log gives
-- the same tables and adds nothing. Called under the append lock.
-- The record names `by`, the caller (spawn_task_cancel_by).
create or replace function spawn_task_record_cancelled(p_open bigint[])
returns void language plpgsql as $$
declare
    v_task bigint;
begin
    for v_task in
        select id from mission_tasks where id = any(p_open) and state = 'cancelled' order by id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task,
                                                        'by', spawn_task_cancel_by()));
    end loop;
end $$;

create or replace function spawn_mission_close(p_mission bigint, p_state text, p_summary text)
returns void language plpgsql security definer as $$
declare
    v_open bigint[];
begin
    -- A drop waits for a landing push in flight (spawn_landing_hold), so
    -- the push cannot land work of a mission dropped meanwhile.
    if p_state = 'dropped' then
        perform pg_advisory_xact_lock(1399957337);
    end if;
    perform spawn_lock_migrate_shared();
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
    -- A task the close cancels (a drop's, an ungated completion's
    -- delivered task) whose node's return is being published (AR-5C,
    -- spawn_remote_return_locks) holds the close off (55000): its head
    -- would land on the branch of a task cancelled meanwhile.
    if exists (select 1 from mission_tasks k
                 join mission_missions m on m.id = k.mission_id
                 join spawn_remote_return_locks l on l.task_id = k.id
                where k.mission_id = p_mission
                  and not spawn_task_may_continue(k.state, p_state, m.gate is not null,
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

-- Assign one task. A resident must be approved; an ephemeral worker gets a
-- new agent named after the label and the task, used for this task only.
-- `p_model` is the profile the worker runs the task on.
--
-- A duplicate (objective 212, GitHub #63): a task of the same mission in
-- flight whose brief equals this one, both trimmed of space, tab, CR and LF
-- (exact, never "looks alike"; the lowest such id). In flight: assigned,
-- delivered, reported, revise or landing, or accepted in a mission with a
-- gate (it still waits for its gate), as the board counts it. The
-- supervisor's duplicate is refused, naming that task, unless `p_again`
-- (`spawn task assign --again`); the owner's (a person or a script giving
-- several workers one brief means it) is assigned. Whenever there is one,
-- the `task.assigned` record names it (`duplicate_of`).
drop function if exists spawn_task_assign(bigint, text, text, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean,
                                          integer, text);
drop function if exists spawn_task_assign(bigint, text, text, text, text, boolean, boolean,
                                          integer, text, jsonb);
-- `p_pin` (objective 239, `--pin`): the task stays with its worker, never
-- stolen; the record names `pinned` true, and nothing otherwise.
-- Agent grading (docs/agent-grading.md): `p_difficulty` (1 to 3, `l1` to
-- `l3`; 2 by default) and `p_preset`, the graded preset the CLI routed the
-- task to (`spawn_core::grading::route_preset`), or null. A named preset
-- must be in the grading catalog, routable (active or demoted), graded at
-- least `p_difficulty` (its locked grade, else its calibrated one), and
-- `p_model` its model profile. The record names `difficulty` (`l1` to
-- `l3`) and `preset_id` only when a preset is named or the difficulty is
-- not the default, so an assignment without the catalog records what it
-- did before. Phase 2: `p_classification`, the difficulty classifier's
-- decision and its rationale (`spawn_core::grading::classify_difficulty`,
-- an object naming `difficulty`, `score`, `rules` and `signals`) for an
-- unflagged assignment, recorded as `classification` so the record says
-- why it was routed where it was; and a named preset's
-- `execution_profile`, recorded when it has one. Without either the
-- record is as before.
create or replace function spawn_task_assign(p_mission bigint, p_kind text, p_worker text,
                                             p_brief text, p_model text default 'default',
                                             p_again boolean default false,
                                             p_pin boolean default false,
                                             p_difficulty integer default 2,
                                             p_preset text default null,
                                             p_classification jsonb default null,
                                             p_engine text default null,
                                             p_model_label text default null)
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
    if p_classification is not null
       and (jsonb_typeof(p_classification) <> 'object'
            or spawn_grade_wire(p_classification -> 'difficulty') is null
            or jsonb_typeof(p_classification -> 'signals') is distinct from 'array') then
        raise exception 'a classification is an object naming its difficulty and signals, not %',
            p_classification;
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
    if p_preset is not null then
        select * into v_preset from grading_presets where preset_id = p_preset;
        if v_preset.preset_id is null then
            raise exception 'preset % is not in the grading catalog', p_preset;
        end if;
        if v_preset.state not in ('active', 'demoted') then
            raise exception 'preset % is %: only an active or demoted preset is routed',
                p_preset, v_preset.state;
        end if;
        if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_difficulty then
            raise exception 'preset % is graded %, below the l% task it is assigned', p_preset,
                coalesce('l' || coalesce(v_preset.locked_grade, v_preset.calibrated_grade),
                         'nothing'),
                p_difficulty;
        end if;
        if v_preset.model_profile <> p_model then
            raise exception 'preset % runs on the % model profile, not %', p_preset,
                v_preset.model_profile, p_model;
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
     where k.mission_id = p_mission
       and btrim(k.brief, E' \t\r\n') = btrim(p_brief, E' \t\r\n')
       and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
            or (k.state = 'accepted' and m.gate is not null))
     order by k.id
     limit 1;
    if v_duplicate is not null and v_caller = 'spawn_supervisor' and p_again is not true then
        raise exception 'task % of mission % has the same brief and is %: a duplicate is not assigned (cancel it first, or assign again on purpose with --again)',
            v_duplicate, p_mission, v_duplicate_state;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', p_mission, 'kind', p_kind,
        'agent_id', v_agent, 'session_id', v_session, 'brief', p_brief, 'model', p_model,
        'created_by', case when v_caller = 'owner' then 'human' else v_caller end)
        || case when v_duplicate is not null
                then jsonb_build_object('duplicate_of', v_duplicate) else '{}'::jsonb end
        || case when p_pin then jsonb_build_object('pinned', true) else '{}'::jsonb end
        || case when p_preset is not null or p_difficulty <> 2
                then jsonb_strip_nulls(jsonb_build_object(
                         'difficulty', 'l' || p_difficulty,
                         'preset_id', p_preset,
                         'tier_role', case coalesce(
                             case when v_preset.preset_id is not null
                                       and v_preset.state in ('active', 'demoted')
                                  then coalesce(v_preset.locked_grade, v_preset.calibrated_grade) end,
                             p_difficulty)
                             when 1 then 'mechanical-offload'
                             when 2 then 'mainline'
                             when 3 then 'top-decision' end))
                else '{}'::jsonb end
        || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end
        || case when p_classification is not null
                then jsonb_build_object('classification', p_classification)
                else '{}'::jsonb end
        || case when p_engine is not null or p_model_label is not null
                then jsonb_strip_nulls(jsonb_build_object('engine', p_engine,
                                                          'model_label', nullif(trim(p_model_label), '')))
                else '{}'::jsonb end);
    return v_id;
end $$;

-- The dispatcher's bookkeeping, owner only: a task's delivery command was
-- submitted; a delivered task's report arrived. False when the task is not
-- in the state the step needs, and then nothing is recorded. Under the
-- session's admission lock too (1399957404, after the mission's), as
-- spawn_task_delivered_remote takes it: while another task of the session
-- is delivered (a node's work admitted while this delivery's command ran,
-- or one recorded here), this one is not, for the shared workspace holds
-- that task's work.
create or replace function spawn_task_delivered(p_task bigint, p_command bigint)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_session text;
begin
    perform spawn_lock_migrate_shared();
    select mission_id, session_id into v_lock_mission, v_session
      from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || coalesce(v_session, '')));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record deliveries', session_user using errcode = '42501';
    end if;
    -- A task of a closed mission, or of a retired resident, is not
    -- delivered (the closure rule).
    if not exists (select 1 from mission_tasks where id = p_task and state in ('assigned', 'revise'))
       or not spawn_task_may_move(p_task, 'delivered') then
        return false;
    end if;
    if exists (select 1 from mission_tasks sibling
                where sibling.session_id = v_session and sibling.id <> p_task
                  and sibling.state = 'delivered') then
        return false;
    end if;
    -- A delivery planned before a move (objective 239, task.stolen) is
    -- never recorded for the old worker: the command's session must be the
    -- task's worker's now. Only a moved task is checked: a task never moved
    -- keeps the session it was assigned to.
    if exists (select 1 from spawn_commands c join mission_tasks k on k.id = p_task
                where c.id = p_command and k.stolen_at_ms is not null
                  and c.session_id is distinct from k.session_id) then
        return false;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.delivered', 'id', p_task, 'command_id', p_command));
    return true;
end $$;

-- Whether a delivery of task `p_task` to its session on this host is under
-- way or done (AR-5C): a command of the dispatcher's delivery of its
-- current revision (`deliver-<task>-<revision>`, a retry `-retry-<n>` or a
-- deploy's extra attempt `-moved-<event>`, deliver/binding.rs) that is
-- pending, held or finished without failing, or one that failed saying it
-- may have typed the brief all the same (the Bridge's MAY_HAVE_TYPED,
-- spawn_core::bridge, matched whole as deliver/attempts.rs matches it; a
-- test holds the two texts equal: a delivery it names is never sent
-- again). A remote delivery waits
-- for none of them: its worker here may have the brief already.
create or replace function spawn_task_local_delivery_claimed(p_task bigint)
returns boolean language sql stable as $$
    select exists (
        select 1 from spawn_commands c join mission_tasks k on k.id = p_task
         where c.idempotency_key ~ ('^deliver-' || p_task || '-' || k.revisions
                                    || '(-retry-[0-9]+)?(-moved-[0-9]+)?$')
           and ((c.state not in ('failed', 'cancelled') and c.succeeded is distinct from false)
                or (c.state <> 'cancelled'
                    and strpos(coalesce(c.error, ''),
                               'may have been typed and the log cannot tell; it is not typed again')
                        > 0)))
$$;

-- The latest work agent `p_agent` had returned from a node and recorded
-- here (AR-5C): the id of its newest `artifact.committed` with reason
-- `node_returned`, or 0 when it has none. Read from the event log, which no
-- sweep prunes (spawn_gc_sweep deletes settled spawn_remote_jobs rows), so
-- an agent that ever had work collected is told apart for good, and a
-- delivery planned before a newer return is told apart from one after it
-- (spawn_task_delivery_submit's `p_expected_remote_gen`).
create or replace function spawn_agent_remote_return_gen(p_agent text)
returns bigint language sql stable as $$
    select coalesce((select max(e.id) from spawn_events e
                      where e.agent_id = p_agent and e.event_name = 'artifact.committed'
                        and e.kind -> 'detail' ->> 'reason' = 'node_returned'), 0)
$$;

-- Where agent `p_agent`'s sealed handoffs stand in the control log: the
-- newest `task.reported` of its tasks that holds one (Phase 2A), 0 when
-- none does. A remote delivery reads it with the resident memory it packs
-- (coord_read.rs `AGENT_HANDOFFS`, the same rows by the same predicate)
-- and names it as its fence, so a handoff a local sibling seals in between
-- leaves the memory the job carries stale and the delivery answers false.
create or replace function spawn_agent_handoff_gen(p_agent text)
returns bigint language sql stable as $$
    select coalesce((select max(e.session_seq)
                       from mission_tasks k
                       join spawn_events e
                         on e.session_id = 'session_control'
                        and e.event_name = 'control.recorded'
                        and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
                        and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                        and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'handoff') = 'object'
                      where k.agent_id = p_agent), 0)
$$;

-- A delivery's command, submitted by the dispatcher (AR-5C), owner only:
-- under the mission's lock every delivery takes, and only while the task
-- is still `assigned` or `revise`, to its own worker (`p_agent`,
-- `p_session`), for its current revision (`p_key` a delivery key of it,
-- deliver/binding.rs): a delivery planned before the task went to a node
-- (spawn_task_delivered_remote), or before a review sent it back, is never
-- sent. Under the session's admission lock too (1399957404, after the
-- mission's): while the session holds another task delivered (here or to
-- a node: its worker may be at work in the shared workspace, and a
-- delivery planned before it is stale; the dispatcher's plan waits for it
-- too, deliver/work.rs `blocked`), or another task of the session still
-- waiting for its delivery has one under way or done here
-- (spawn_task_local_delivery_claimed: its command may have finished before
-- spawn_task_delivered records it), or this task was sent back from a
-- node's work (it stays there until `spawn task remote` delivers its
-- revision), nothing is sent. Nor while a publication of the agent's work
-- returned from a node is reserved (spawn_remote_return_locks, any task of
-- the agent's: its head is on its way to the agent's branch), or when the
-- agent's work returned from a node is newer than the dispatcher saw
-- before it brought the agent's branch here up to it
-- (`p_expected_remote_gen`, spawn_agent_remote_return_gen read before;
-- null asks nothing): the delivery would start on a branch behind that
-- work, and a later pass brings the branch up first. The command's id
-- (spawn_submit's, the same for the same key), or null when nothing was
-- submitted.
drop function if exists spawn_task_delivery_submit(bigint, text, text, text, text, jsonb);
create or replace function spawn_task_delivery_submit(p_task bigint, p_principal text,
                                                      p_key text, p_agent text,
                                                      p_session text, p_action jsonb,
                                                      p_expected_remote_gen bigint default null)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not deliver tasks', session_user using errcode = '42501';
    end if;
    if exists (select 1 from mission_tasks k
                where k.session_id = p_session and k.id <> p_task and k.state = 'delivered')
       or exists (select 1 from mission_tasks k
                   where k.session_id = p_session and k.id <> p_task
                     and k.state in ('assigned', 'revise')
                     and spawn_task_local_delivery_claimed(k.id))
       or exists (select 1 from mission_tasks k
                   where k.id = p_task and k.state = 'revise'
                     and spawn_task_is_remote_delivery(k.id))
       or exists (select 1 from spawn_remote_return_locks l
                    join mission_tasks k on k.id = l.task_id
                   where k.agent_id = p_agent)
       or (p_expected_remote_gen is not null
           and spawn_agent_remote_return_gen(p_agent) <> p_expected_remote_gen) then
        return null;
    end if;
    if not exists (select 1 from mission_tasks k
                    where k.id = p_task and k.state in ('assigned', 'revise')
                      and k.agent_id = p_agent and k.session_id = p_session
                      and p_key ~ ('^deliver-' || p_task || '-' || k.revisions
                                   || '(-retry-[0-9]+)?(-moved-[0-9]+)?$')) then
        return null;
    end if;
    select s.out_id into v_id from spawn_submit(p_principal, p_key, p_agent, p_session, p_action) s;
    return v_id;
end $$;

-- A command the dispatcher or the recovery sends a session of this host
-- that delivers no task (a nudge, a restart's resume, a pause's stop or
-- resume, a revival, a notice), owner only (AR-5C): under the session's
-- admission lock (1399957404), which spawn_task_delivered_remote takes for
-- the session it delivers from, so a plan made before a task of the
-- session went to a node is judged after. While the session holds a task
-- delivered to a node, nothing but a `discard` or a `stop` that is no
-- pause's (`pause-<mission>-<pause>-<execution>`) is sent: the session
-- here runs none of that task, and a pause holds no remote work. The
-- command's id (spawn_submit's), or null when nothing was submitted.
create or replace function spawn_session_local_submit(p_principal text, p_key text,
                                                      p_agent text, p_session text,
                                                      p_action jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_type text := coalesce(p_action ->> 'type', '');
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not send commands to sessions', session_user using errcode = '42501';
    end if;
    if (v_type not in ('stop', 'discard') or (v_type = 'stop' and p_key like 'pause-%'))
       and exists (select 1 from mission_tasks k
                    where k.session_id = p_session and k.state = 'delivered'
                      and spawn_task_is_remote_delivery(k.id)) then
        return null;
    end if;
    select s.out_id into v_id from spawn_submit(p_principal, p_key, p_agent, p_session, p_action) s;
    return v_id;
end $$;

-- The agent job task `p_task`'s latest `task.delivered` names (AR-5C),
-- carried along the recoveries of that delivery, or null when it was
-- never delivered to a node or its latest delivery was to its session
-- here.
--
-- A recovery is the same delivery: `spawn_remote_job_recover` cancels the
-- job the delivery named and enqueues its successor carrying
-- `spec.recovered_from_job_id`, at most one of them
-- (`spawn_remote_jobs_recovered_from_unique`), and records nothing of the
-- task. The task's job is the end of that chain, so the successor's
-- return is this delivery's return (`spawn_task_remote_return_current`,
-- the collection's own `facts.remote_job`) and the predecessor's is not.
-- A hop swept since (`spawn_gc_sweep` keeps no cancelled job forever) is
-- read from the append-only record its recovery wrote: only one recorded
-- after this delivery began, only one the record binds to this task and
-- this delivery (or binds to neither, as a record written before Phase
-- 2A does), and only while the ledger holds no job of that id bound to
-- another task, to work that is no agent's, or to another predecessor.
-- The live rows and the records are read as one set of hops, never the
-- records only when no row answers: a row and a record that disagree are
-- a fork, and taking the row would walk one of two chains as the only
-- one.
--
-- Everything else is null, and nothing is current: a chain of more than
-- 64 hops, a chain that comes back on itself, and a hop with more than
-- one successor to choose between. Null leaves the task waiting rather
-- than naming a job that may not be the one running — a predecessor read
-- as current would have a fenced job's return published as this
-- delivery's. A task whose chain reads as nothing is still a delivery to
-- a node (`spawn_task_is_remote_delivery`), so none of what only a local
-- delivery may do is admitted in its place. The writer refuses the
-- recovery that would make a chain longer than this walks, or a second
-- successor of a job one was already recorded for, so the two never
-- disagree.
-- `plpgsql` because `spawn_remote_jobs` is defined below.
create or replace function spawn_task_remote_job(p_task bigint)
returns text language plpgsql stable as $$
declare
    v_job text;
    v_next text;
    v_fan bigint;
    v_seen text[];
    v_delivery bigint;
begin
    select e.kind -> 'detail' -> 'record' ->> 'remote_job', e.id
      into v_job, v_delivery
      from spawn_events e
     where e.session_id = 'session_control'
       and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
       and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text
     order by e.id desc
     limit 1;
    if v_job is null then
        return null;
    end if;
    v_seen := array[v_job];
    for v_hop in 1..65 loop
        -- One hop's successors: the live rows of this task's agent jobs
        -- that name this job as the one they recovered, and the hops the
        -- append-only log records of it, as one set. Read together, never
        -- the record only when no row answers: a live row saying one
        -- thing and a record another is a fork nobody can read, and
        -- taking the row would walk one of two chains as though it were
        -- the only one. `union` makes the hop that is both one.
        select count(distinct cand.next_job_id), min(cand.next_job_id)
          into v_fan, v_next
          from (
              select j.job_id as next_job_id
                from spawn_remote_jobs j
               where (j.spec ->> 'recovered_from_job_id') = v_job
                 and j.task_id = p_task and j.kind = 'agent'
              union
              select r.new_job_id
                from (
                    select e.kind -> 'detail' -> 'record' ->> 'new_job_id' as new_job_id
                      from spawn_events e
                     where e.session_id = 'session_control'
                       and e.event_name = 'node.recorded'
                       and e.kind -> 'detail' -> 'record' ->> 'type'
                           = 'remote_job.recovery_enqueued'
                       and e.kind -> 'detail' -> 'record' ->> 'old_job_id' = v_job
                       and e.id > v_delivery
                       and ((e.kind -> 'detail' -> 'record' ->> 'task_id') is null
                            or (e.kind -> 'detail' -> 'record' ->> 'task_id') = p_task::text)
                       and ((e.kind -> 'detail' -> 'record' ->> 'delivery_event_id') is null
                            or (e.kind -> 'detail' -> 'record' ->> 'delivery_event_id')
                               = v_delivery::text)
                ) r
               where r.new_job_id is not null
                 -- The ledger has the last word on a job it still holds:
                 -- one bound to another task, to work that is no agent's,
                 -- or to a predecessor other than this hop is not what
                 -- the record says it is, so the record is passed over.
                 and not exists (select 1 from spawn_remote_jobs j
                                  where j.job_id = r.new_job_id
                                    and (j.task_id is distinct from p_task
                                         or j.kind is distinct from 'agent'
                                         or (j.spec ->> 'recovered_from_job_id')
                                            is distinct from v_job))
          ) cand;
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

-- Whether task `p_task`'s latest delivery went to a node (AR-5C): its
-- latest `task.delivered` names a remote job, whatever became of that
-- job's recovery chain since.
--
-- This, not `spawn_task_remote_job(p_task) is not null`, is what tells a
-- remote delivery from a local one. The chain reader is fail-closed: a
-- chain it cannot trust (longer than it walks, back on itself, forked)
-- reads as null, which is right for anything that must name the job
-- running now — a return is refused and the task waits — and wrong for
-- anything that asks whether the task is a node's at all. Asked of the
-- chain, a broken chain would read as a task nobody delivered, and a
-- local report, a local delivery, a session command, a new contract or a
-- restart would be admitted for work a node may still be doing.
create or replace function spawn_task_is_remote_delivery(p_task bigint)
returns boolean language sql stable as $$
    select coalesce(
        (select (e.kind -> 'detail' -> 'record' ->> 'remote_job') is not null
           from spawn_events e
          where e.session_id = 'session_control'
            and e.event_name = 'control.recorded'
            and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
            and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text
          order by e.id desc
          limit 1),
        false)
$$;

-- Whether remote job `p_job` (of `p_kind`, in `p_state`, for task
-- `p_task`) is a dead-lettered agent job its task still waits on (the task
-- delivered, its latest delivery naming the job) whose alert
-- (`remote_agent_dead:<job>`, agent_jobs' dead letter) is not recorded
-- yet: what spawn_gc_sweep never deletes, so the alert is raised first.
create or replace function spawn_remote_job_dead_unalerted(
    p_job text, p_kind text, p_state text, p_task bigint
) returns boolean language sql stable as $$
    select coalesce(p_kind = 'agent' and p_state = 'dead_letter' and p_task is not null
                    and not exists (select 1 from spawn_alerts a
                                     where a.key = 'remote_agent_dead:' || p_job)
                    and exists (select 1 from mission_tasks k
                                 where k.id = p_task and k.state = 'delivered'
                                   and spawn_task_remote_job(k.id) = p_job),
                    false)
$$;

-- A task delivered to a remote agent (AR-5C, `spawn task remote`), owner
-- only, atomic: the same lock and checks as spawn_task_delivered, then the
-- task's own `agent` job queued (spawn_remote_job_enqueue's `p_job`) and
-- `task.delivered` recorded naming it. False, with nothing queued or
-- recorded, when the task is not `assigned` or `revise`, or a delivery of
-- it or of any task of its session still waiting for one is under way or
-- done on this host (spawn_task_local_delivery_claimed: a sibling's
-- command may have finished before spawn_task_delivered records it), or
-- any command of the session on
-- this host, of whatever task or none, is still outstanding (pending or
-- held, spawn_commands_open's rows): a sibling's delivery queued in a
-- shared session is never runnable beside the node's work, or another task
-- of the session is delivered (here or to a node: its worker may be at
-- work in the shared workspace though its command finished), or it is no
-- longer the task the
-- delivery read (`p_revisions`, its worker `p_agent` and `p_session`): a
-- review or a reassign while its base was published makes the job stale.
-- A task with a contract goes only with its context pack named
-- (`inputs.context_digest`; 22023 otherwise), and only under the contract
-- the delivery packed (`p_expected_contract_digest`, its latest revision's
-- digest when the delivery read it, '' when it read none): a contract
-- revised or attached meanwhile makes the job stale, false and nothing
-- queued, and a contracted task delivered without it named at all is
-- refused (22023), so no caller may deliver one unfenced. Null asks
-- nothing of a task with no contract. Taken
-- under the session's admission lock too (1399957404, after the
-- mission's, as spawn_task_delivery_submit and spawn_session_local_submit
-- take it): a local command planned for the session before this delivery
-- is judged after it. Nor while a publication of the agent's work
-- returned from a node is reserved (spawn_remote_return_locks, any task of
-- the agent's: its head is on its way to the agent's branch), or when the
-- agent's work returned from a node is newer than the delivery saw before
-- it published the base (`p_expected_remote_gen`,
-- spawn_agent_remote_return_gen read before; null asks nothing): the job
-- would start from a base behind that work.
drop function if exists spawn_task_delivered_remote(bigint, jsonb);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint);
drop function if exists spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint, text);
create or replace function spawn_task_delivered_remote(p_task bigint, p_revisions integer,
                                                       p_agent text, p_session text,
                                                       p_job jsonb,
                                                       p_expected_remote_gen bigint default null,
                                                       p_expected_contract_digest text default null,
                                                       p_expected_handoff_seq bigint default null)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_latest_contract_digest text;
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || p_session));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record deliveries', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_tasks
                    where id = p_task and state in ('assigned', 'revise')
                      and revisions = p_revisions and agent_id = p_agent
                      and session_id = p_session)
       or not spawn_task_may_move(p_task, 'delivered')
       or exists (select 1 from mission_tasks k
                   where k.session_id = p_session and k.state in ('assigned', 'revise')
                     and spawn_task_local_delivery_claimed(k.id))
       or exists (select 1 from spawn_commands c
                   where c.session_id = p_session
                     and c.state not in ('finished', 'failed', 'cancelled'))
       or exists (select 1 from mission_tasks sibling
                   where sibling.session_id = p_session and sibling.id <> p_task
                     and sibling.state = 'delivered')
       or exists (select 1 from spawn_remote_return_locks l
                    join mission_tasks k on k.id = l.task_id
                   where k.agent_id = p_agent)
       or (p_expected_remote_gen is not null
           and spawn_agent_remote_return_gen(p_agent) <> p_expected_remote_gen)
       -- The resident memory this job carries is still the agent's latest:
       -- a handoff sealed locally since it was read makes the job's memory
       -- stale, so nothing is queued and a later pass packs the new one.
       or (p_expected_handoff_seq is not null
           and spawn_agent_handoff_gen(p_agent) <> p_expected_handoff_seq) then
        return false;
    end if;
    -- The contract the delivery packed is still the task's latest (a
    -- contract is written under the mission's lock held here).
    select c.digest into v_latest_contract_digest from coord_contracts c
     where c.task = p_task order by c.revision desc limit 1;
    if p_expected_contract_digest is not null
       and v_latest_contract_digest is distinct from nullif(p_expected_contract_digest, '') then
        return false;
    end if;
    if p_job ->> 'kind' is distinct from 'agent'
       or (p_job ->> 'task_id')::bigint is distinct from p_task then
        raise exception 'a remote delivery queues an agent job for its own task'
            using errcode = '22023';
    end if;
    -- A contracted task goes to a node with its context (Phase 2A): its
    -- job names the context pack its contract is in, its delivery names
    -- the contract that pack was built from, and its report is the handoff
    -- the collection seals from the returned commit.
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
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.delivered', 'id', p_task, 'remote_job', p_job ->> 'job_id'));
    return true;
end $$;

-- Record a report. `p_commit` names the agent's checkpoint the report's
-- turn ended with (its latest `artifact.committed` when the turn's end was
-- recorded): the integrator judges the report against it, never against an
-- older checkpoint. Null only when the agent has no checkpoint at all; the
-- first version took none, and still records a null commit.
--
-- A sealed report also names its handoff (`coord::HandoffPacket`):
-- `p_handoff`, the packet's JSON as the dispatcher sealed it, and
-- `p_handoff_digest`, the sha256 of its canonical spawn-context-v1 bytes.
-- The two come together; the packet is a valid one, exactly the JSON of
-- its canonical text (spawn_coord_canonical_handoff), and the digest is of
-- that text; it is of this task, its summary is the report and its commit
-- the report's. Anything else is refused with 22023 and moves nothing. A
-- report without them is recorded as it always was, for a task with no
-- contract only: under the mission's lock, a task with a contract takes a
-- handoff sealed under its latest revision, and prose is refused (22023).
--
-- A task whose latest delivery is a remote agent's job (AR-5C) takes no
-- report here: its session on this host (a resident's reused workspace
-- included) is not the one doing its work. Its report is the collection's,
-- spawn_task_reported_remote. False, and nothing recorded.
drop function if exists spawn_task_reported(bigint, text, text);
create or replace function spawn_task_reported(p_task bigint, p_report text, p_commit text,
                                               p_handoff jsonb default null,
                                               p_handoff_digest text default null)
returns boolean language plpgsql security definer as $$
begin
    return spawn_task_report_record(p_task, p_report, p_commit, p_handoff, p_handoff_digest,
                                    null);
end $$;

-- The mission's lock every delivery and report of task `p_task` takes, and
-- the owner-only rule of a report.
create or replace function spawn_task_report_lock(p_task bigint)
returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record reports', session_user using errcode = '42501';
    end if;
end $$;

-- The publications of nodes' returns under way (AR-5C collection), one per
-- task: the job, the epoch its result was stored at, the head being pushed
-- to the agent's branch, and the collector publishing it: `writer_id`
-- names it (for a person reading the row), `fence_token` is the fence only
-- it knows, and `deadline_ms` the end of its hold, past the bound of its
-- push. Reserved before the push and released once the return is recorded
-- or the push is known not to have landed; no git runs while a transaction
-- or a lock is held. While a task holds one, a cancel, a reassign, a close
-- or a retirement that would cancel it and the integrator's cancel or
-- abort of it wait for the publication to settle (55000), so the head
-- never lands on the branch of a task moved on meanwhile. Until its
-- deadline no other collector reserves, takes over or releases it; past
-- it, another takes it over and settles it by the branch. `state` says
-- what a branch without the head proves: `publishing`, no push of it was
-- ever started (marked before the first), so the branch alone settles it;
-- `uncertain`, a push was or may have been started (to any source: a
-- collector that dies mid-push leaves its git running, and a source
-- elsewhere runs a receiving side no kill here reaches), which may still
-- take the head: only the branch holding the head, a push of it refused
-- while the branch lacks it, or the first push's own refusal by the
-- receiving side, settles it (spawn_task_remote_return_settled), never a
-- branch read without it. No foreign key: spawn_control_refold rebuilds
-- mission_tasks, and a reservation outlives it.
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
        check (state in ('publishing', 'uncertain'))
);
revoke all on spawn_remote_return_locks from public;
-- A table an earlier version made is brought up to date here, once: one
-- made before `state` (R9), or one whose check still names
-- `uncertain_remote` or is not the named check (R10). Their reservations
-- become `uncertain`: an R9 or R10 collector left a started local push
-- `publishing`, and such a push may still land, so none of them is taken
-- for unpushed. The column is added with that default for the rows it
-- finds and then defaults to `publishing` for new ones; once the named
-- check stands, applying the schema again changes no row.
do $$
declare
    v_table regclass := format('%I.spawn_remote_return_locks', current_schema())::regclass;
    v_check text;
    v_upgrading boolean := false;
begin
    if not exists (select 1 from pg_attribute a
                    where a.attrelid = v_table and a.attname = 'state'
                      and a.attnum > 0 and not a.attisdropped) then
        alter table spawn_remote_return_locks
            add column state text not null default 'uncertain';
        alter table spawn_remote_return_locks alter column state set default 'publishing';
        v_upgrading := true;
    end if;
    for v_check in
        select c.conname from pg_constraint c
         where c.conrelid = v_table and c.contype = 'c'
           and pg_get_constraintdef(c.oid) like '%uncertain_remote%'
    loop
        execute format('alter table spawn_remote_return_locks drop constraint %I', v_check);
        v_upgrading := true;
    end loop;
    if not exists (select 1 from pg_constraint c
                    where c.conrelid = v_table
                      and c.conname = 'spawn_remote_return_locks_state_check') then
        v_upgrading := true;
    end if;
    if v_upgrading then
        update spawn_remote_return_locks set state = 'uncertain';
    end if;
    if not exists (select 1 from pg_constraint c
                    where c.conrelid = v_table
                      and c.conname = 'spawn_remote_return_locks_state_check') then
        alter table spawn_remote_return_locks add constraint spawn_remote_return_locks_state_check
            check (state in ('publishing', 'uncertain'));
    end if;
end $$;

-- Whether job `p_job`'s return stored at `p_lease_epoch` may still be
-- published for task `p_task`: the ledger holds it completed at that epoch
-- with its result unjudged (the epoch a judging moves past, as
-- `remote_agent_jobs_completed` reads it), and the task is still delivered
-- as the job and may be reported. PL/pgSQL, read when called: the ledger
-- (spawn_remote_jobs) is made further down.
create or replace function spawn_task_remote_return_current(p_task bigint, p_job text,
                                                            p_lease_epoch bigint)
returns boolean language plpgsql stable as $$
begin
    return p_job is not null
       and exists (select 1 from spawn_remote_jobs j
                    where j.job_id = p_job and j.kind = 'agent' and j.task_id = p_task
                      and j.state = 'completed' and j.lease_epoch = p_lease_epoch
                      and j.result ->> 'lease_epoch' = j.lease_epoch::text)
       and exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'delivered')
       and spawn_task_remote_job(p_task) is not distinct from p_job
       and spawn_task_may_move(p_task, 'reported');
end $$;

-- Reserve the publication of job `p_job`'s return (`p_head`, stored at
-- `p_lease_epoch`) for task `p_task` as writer `p_writer` with its fence
-- `p_fence`, held `p_hold_ms` (at least 90 s: the push's bound and a
-- margin), owner only, under the mission's lock every delivery and report
-- takes (spawn_task_report_lock), the job's ledger row held (for share)
-- so no judging moves its epoch meanwhile. Reserved while the return is
-- current (spawn_task_remote_return_current) and the task holds no other
-- live publication: the reservation is made, is this writer's already
-- (renewed; a later epoch of the job replaces its earlier one, the branch,
-- pushed without force, keeping whichever head landed), or is taken over
-- from a writer whose hold is past its deadline (it settles that
-- publication by the branch); the answer is the reservation's state
-- (`publishing` or `uncertain`, which a renewal or a takeover
-- keeps). `busy` while another writer's hold is live, whatever is asked,
-- or while an `uncertain` reservation of another job or head waits
-- to be settled: nothing changes. Otherwise `stale` when the return is not
-- current: nothing is reserved, and a `publishing` reservation of exactly
-- that return by this writer, or one past its deadline of a task no longer
-- delivered as its job, is dropped, since nothing of it is published; an
-- `uncertain` one stays.
drop function if exists spawn_task_remote_return_reserve(bigint, text, bigint, text);
create or replace function spawn_task_remote_return_reserve(p_task bigint, p_job text,
                                                            p_lease_epoch bigint, p_head text,
                                                            p_writer text, p_fence text,
                                                            p_hold_ms bigint)
returns text language plpgsql security definer as $$
declare
    v_held spawn_remote_return_locks%rowtype;
    v_now bigint;
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    if coalesce(p_writer, '') = '' or coalesce(p_fence, '') = ''
       or p_hold_ms is null or p_hold_ms < 90000 then
        raise exception 'a reservation names its writer and fence and holds at least 90 s'
            using errcode = '22023';
    end if;
    v_now := spawn_now_ms();
    perform 1 from spawn_remote_jobs j where j.job_id = p_job for share;
    select * into v_held from spawn_remote_return_locks where task_id = p_task for update;
    if found and v_held.fence_token <> p_fence and v_held.deadline_ms > v_now then
        return 'busy';
    end if;
    if not spawn_task_remote_return_current(p_task, p_job, p_lease_epoch) then
        delete from spawn_remote_return_locks l
         where l.task_id = p_task and l.state = 'publishing'
           and ((l.fence_token = p_fence and l.job_id = p_job
                 and l.lease_epoch = p_lease_epoch)
                or (l.deadline_ms <= v_now
                    and not (exists (select 1 from mission_tasks k
                                      where k.id = p_task and k.state = 'delivered')
                             and spawn_task_remote_job(p_task) is not distinct from l.job_id)));
        return 'stale';
    end if;
    if v_held.task_id is null then
        insert into spawn_remote_return_locks (task_id, job_id, lease_epoch, head, reserved_at_ms,
                                               writer_id, fence_token, deadline_ms)
        values (p_task, p_job, p_lease_epoch, p_head, v_now, p_writer, p_fence,
                v_now + p_hold_ms);
        return 'publishing';
    end if;
    if v_held.state = 'uncertain'
       and (v_held.job_id <> p_job or v_held.head <> p_head) then
        return 'busy';
    end if;
    if v_held.fence_token = p_fence then
        update spawn_remote_return_locks
           set job_id = p_job, lease_epoch = p_lease_epoch, head = p_head,
               deadline_ms = v_now + p_hold_ms
         where task_id = p_task;
        return v_held.state;
    end if;
    update spawn_remote_return_locks
       set job_id = p_job, lease_epoch = p_lease_epoch, head = p_head, reserved_at_ms = v_now,
           writer_id = p_writer, fence_token = p_fence, deadline_ms = v_now + p_hold_ms
     where task_id = p_task;
    return v_held.state;
end $$;

-- Mark task `p_task`'s publication reservation of job `p_job` at
-- `p_lease_epoch`, held by writer fence `p_fence`, `uncertain` (owner
-- only, under the mission's lock): a push of its head is about to start,
-- and once started only its branch holding the head, a push refused while
-- the branch lacks it, or the first push's own refusal by the receiving
-- side, settles it. True when the writer holds it.
create or replace function spawn_task_remote_return_uncertain(p_task bigint, p_job text,
                                                              p_lease_epoch bigint,
                                                              p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    update spawn_remote_return_locks
       set state = 'uncertain'
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch
       and fence_token = p_fence;
    return found;
end $$;

-- Whether task `p_task` holds writer fence `p_fence`'s publication
-- reservation of job `p_job` at `p_lease_epoch` for `p_head`
-- (spawn_task_remote_return_reserve), and the return is still current
-- (spawn_task_remote_return_current), owner only, under the mission's
-- lock and with the job's ledger row held (for share) until the commit
-- ends, so no judging (spawn_remote_job_fault, spawn_remote_job_valid)
-- moves its epoch between this check and the checkpoint: the commit of a
-- publication takes it first, and appends nothing when it is false. Under
-- the session's admission lock too (1399957404, after the mission's), as
-- spawn_task_delivery_submit takes it, so a local delivery to the agent's
-- session (of whatever mission: a resident's session is shared) is judged
-- wholly before the return's checkpoint, or after it.
drop function if exists spawn_task_remote_return_held(bigint, text, bigint, text);
create or replace function spawn_task_remote_return_held(p_task bigint, p_job text,
                                                         p_lease_epoch bigint, p_head text,
                                                         p_fence text)
returns boolean language plpgsql security definer as $$
declare
    v_session text;
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    select session_id into v_session from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957404, hashtext(current_schema() || '/' || coalesce(v_session, '')));
    perform 1 from spawn_remote_jobs j where j.job_id = p_job for share;
    return exists (select 1 from spawn_remote_return_locks
                    where task_id = p_task and job_id = p_job
                      and lease_epoch = p_lease_epoch and head = p_head
                      and fence_token = p_fence)
       and spawn_task_remote_return_current(p_task, p_job, p_lease_epoch);
end $$;

-- Release task `p_task`'s `publishing` reservation of job `p_job` at
-- `p_lease_epoch` held by writer fence `p_fence`, owner only, under the
-- mission's lock: the return is recorded, or its push is known not to
-- have landed. Only its writer releases it, before its deadline or after
-- (another writer takes an expired one over first, and settles it by the
-- branch): true when it was released. An `uncertain` one is never
-- released here (spawn_task_remote_return_settled).
drop function if exists spawn_task_remote_return_release(bigint, text, bigint);
create or replace function spawn_task_remote_return_release(p_task bigint, p_job text,
                                                            p_lease_epoch bigint, p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    delete from spawn_remote_return_locks
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch
       and fence_token = p_fence and state = 'publishing';
    return found;
end $$;

-- Release task `p_task`'s reservation of job `p_job` at `p_lease_epoch`
-- held by writer fence `p_fence`, whatever its state, owner only, under
-- the mission's lock: only on positive evidence that its head never lands
-- (a push of it refused while the source's branch lacks it), or once it
-- is recorded. True when it was released.
create or replace function spawn_task_remote_return_settled(p_task bigint, p_job text,
                                                            p_lease_epoch bigint, p_fence text)
returns boolean language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    delete from spawn_remote_return_locks
     where task_id = p_task and job_id = p_job and lease_epoch = p_lease_epoch
       and fence_token = p_fence;
    return found;
end $$;

-- The publication reservation task `p_task` holds, owner only, under the
-- mission's lock: its job, epoch, head and state, and whether its hold is
-- past its deadline (another collector may take it over), or no row. A
-- collection reads it before it judges a job whose task holds one (a
-- missing result, a task moved on), so a publication under way is settled
-- by the branch first.
drop function if exists spawn_task_remote_return_reservation(bigint);
create or replace function spawn_task_remote_return_reservation(p_task bigint)
returns table (job_id text, lease_epoch bigint, head text, state text, expired boolean)
language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_task_report_lock(p_task);
    return query
        select l.job_id, l.lease_epoch, l.head, l.state, l.deadline_ms <= spawn_now_ms()
          from spawn_remote_return_locks l where l.task_id = p_task;
end $$;

-- The report of task `p_task` checked and recorded, as spawn_task_reported
-- says, under the mission's lock (spawn_task_report_lock), only from the
-- delivery it is of: `p_expected_remote_job` null for a report of the
-- task's session here (refused while its latest delivery is a remote
-- job's), or the remote job it must still be delivered as. False, and
-- nothing recorded, otherwise: no caller (the owner's own included) takes
-- a report past that fence.
drop function if exists spawn_task_report_record(bigint, text, text, jsonb, text);
create or replace function spawn_task_report_record(p_task bigint, p_report text, p_commit text,
                                                    p_handoff jsonb, p_handoff_digest text,
                                                    p_expected_remote_job text)
returns boolean language plpgsql security definer as $$
declare
    v_canonical text;
    v_latest text;
begin
    perform spawn_task_report_lock(p_task);
    -- A local report names no remote job, so it is refused for any task
    -- a node holds — including one whose recovery chain reads as nothing
    -- (`spawn_task_remote_job` is fail-closed), which is a delivery to a
    -- node all the same. A remote report names the job it came from, and
    -- that must be the one the delivery is now.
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
    if p_handoff is not null
       and (p_handoff_digest !~ '^sha256:[0-9a-f]{64}$'
            or p_handoff ->> 'task' is distinct from p_task::text
            or p_handoff ->> 'summary' is distinct from p_report
            or p_handoff ->> 'commit' is distinct from p_commit) then
        raise exception 'the handoff is not task %''s report: its task, summary and commit are the report''s, its digest a sha256',
            p_task using errcode = '22023';
    end if;
    -- Compare and record, under the mission's lock that every contract
    -- revision takes too: a task with a contract is reported by a handoff
    -- sealed under its latest revision only, never by prose, however
    -- recently the contract came (a first contract attached after the
    -- writer read the task included).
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
        -- A handoff sealed under a contract the task has since revised is
        -- not taken.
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
        'type', 'task.reported', 'id', p_task, 'report', p_report, 'commit', p_commit)
        || case when p_handoff is not null
                then jsonb_build_object('handoff', p_handoff, 'handoff_digest', p_handoff_digest)
                else '{}'::jsonb end);
    return true;
end $$;

create or replace function spawn_task_reported(p_task bigint, p_report text)
returns boolean language plpgsql security definer as $$
begin
    return spawn_task_reported(p_task, p_report, null);
end $$;

-- A remote agent's report of task `p_task` (AR-5C collection), owner only:
-- recorded as spawn_task_reported records it, and only while the task's
-- latest delivery is job `p_job`, under the mission's lock every delivery
-- and report takes: a report never lands on a task delivered again since,
-- or delivered here instead. False, and nothing recorded, otherwise. A
-- contracted task's report is the handoff the collection sealed from the
-- returned commit (`p_handoff`, `p_handoff_digest`, checked as
-- spawn_task_reported checks them); prose is refused for it (22023).
drop function if exists spawn_task_reported_remote(bigint, text, text, text);
create or replace function spawn_task_reported_remote(p_task bigint, p_job text,
                                                      p_report text, p_commit text,
                                                      p_handoff jsonb default null,
                                                      p_handoff_digest text default null)
returns boolean language plpgsql security definer as $$
begin
    if p_job is null then
        return false;
    end if;
    return spawn_task_report_record(p_task, p_report, p_commit, p_handoff, p_handoff_digest,
                                    p_job);
end $$;

-- Append one record to the control stream under an idempotency key (the
-- event's source key) and fold it. The same key again is the event already
-- made: nothing is appended or folded twice.
create or replace function spawn_control_record_keyed(p_record jsonb, p_key text)
returns bigint language plpgsql as $$
declare
    v_id bigint;
    v_at bigint;
    v_inserted boolean;
begin
    perform spawn_lock_migrate_shared();
    select a.out_id, a.out_at, a.out_inserted into v_id, v_at, v_inserted
      from spawn_append_trusted('agent_control', 'session_control', null, 'control', p_key,
                                jsonb_build_object('name', 'control.recorded',
                                                   'detail', jsonb_build_object('record', p_record))) a;
    if v_inserted then
        perform spawn_control_apply(p_record, v_at, v_id);
    end if;
    return v_id;
end $$;

-- The JSON of a coordination record's canonical spawn-context-v1 text (the
-- magic line, then the JSON), refused (22023) when it is not one: over
-- 64 KiB (`RECORD_CAP`) before anything parses it, without the magic line,
-- or JSON that does not parse (a number out of PostgreSQL's range too).
create or replace function spawn_coord_record_json(p_text text, p_what text)
returns jsonb language plpgsql immutable as $$
declare
    v_magic constant text := E'spawn-context-v1\n';
begin
    if p_text is null or not starts_with(p_text, v_magic) then
        raise exception 'a % is spawn-context-v1 text', p_what using errcode = '22023';
    end if;
    if octet_length(convert_to(p_text, 'UTF8')) > 65536 then
        raise exception 'a % is at most 65536 bytes of spawn-context-v1 text', p_what
            using errcode = '22023';
    end if;
    return substr(p_text, length(v_magic) + 1)::jsonb;
exception when invalid_text_representation or untranslatable_character
               or numeric_value_out_of_range then
    raise exception 'a % is spawn-context-v1 text: its JSON does not parse', p_what
        using errcode = '22023';
end $$;
revoke execute on function spawn_coord_record_json(text, text) from public;

-- The canonical spawn-context-v1 encoding of coordination records, at the
-- SQL boundary (`spawn_core::coord::Canonical`): each record's JSON is
-- checked against its type's rules (every field present, no other, every
-- bound) and rebuilt as serde writes it: fields in declaration order,
-- `"type"` tags first, sets sorted bytewise and deduplicated, no
-- whitespace. A writer takes a record's text only when it is exactly that
-- rebuild, so the digest the log keeps is the one `Canonical::digest`
-- computes. Every refusal is 22023, naming what was refused and why.
create or replace function spawn_coord_refuse(p_what text, p_why text) returns void
language plpgsql immutable as $$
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
create or replace function spawn_coord_tag(p jsonb, p_what text) returns text
language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'object' or jsonb_typeof(p -> 'type') is distinct from 'string' then
        perform spawn_coord_refuse(p_what, 'not an object tagged with its "type"');
    end if;
    return p ->> 'type';
end $$;

-- `Text<N>`: 1 to `p_cap` bytes, no control character but newline and tab.
-- Its JSON string, escaped as serde escapes it (the two allowed controls
-- as `\n` and `\t`, `"` and `\` escaped, nothing else).
create or replace function spawn_coord_text(p jsonb, p_what text, p_cap integer) returns text
language plpgsql immutable as $$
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

-- An integer from `p_min` to `p_max` (an i64, a u32), written as serde
-- writes it.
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

create or replace function spawn_coord_i64(p jsonb, p_what text) returns text
language sql immutable as $$
    select spawn_coord_int(p, p_what, -9223372036854775808, 9223372036854775807)
$$;

create or replace function spawn_coord_bool(p jsonb, p_what text) returns text
language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'boolean' then
        perform spawn_coord_refuse(p_what, 'not a boolean');
    end if;
    return p::text;
end $$;

-- `Sha256`: `sha256:` and 64 lowercase hex digits.
create or replace function spawn_coord_sha(p jsonb, p_what text) returns text
language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'string' or p #>> '{}' !~ '^sha256:[0-9a-f]{64}$' then
        perform spawn_coord_refuse(p_what, 'not sha256: and 64 lowercase hex digits');
    end if;
    return p::text;
end $$;

-- `CommitId`: 1 to 256 bytes, no control character.
create or replace function spawn_coord_commit(p jsonb, p_what text) returns text
language plpgsql immutable as $$
begin
    if jsonb_typeof(p) is distinct from 'string' or p #>> '{}' = ''
       or octet_length(convert_to(p #>> '{}', 'UTF8')) > 256
       or p #>> '{}' ~ '[\x01-\x1f\x7f-\x9f]' then
        perform spawn_coord_refuse(p_what, 'not a commit of 1 to 256 bytes without a control character');
    end if;
    return p::text;
end $$;

-- `RepoPath`, as `RepoPath::new` reads one: at most 4096 bytes, no
-- control character, `/`-separated names, none empty, `.`, `..` or `.git`
-- (ASCII case ignored, trailing dots and spaces trimmed). The path itself,
-- not its JSON: sets sort by it.
create or replace function spawn_coord_path(p jsonb, p_what text) returns text
language plpgsql immutable as $$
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
    select '[' || coalesce(string_agg(to_json(x.path)::text, ',' order by x.path collate "C"), '') || ']'
      into v
      from (select distinct spawn_coord_path(e, p_what) as path from jsonb_array_elements(p) e) x;
    return v;
end $$;

-- A lease (`FileLockLease`): its sort key (`File` before `Dir`, then the
-- path bytewise, then `exclusive` before `shared`) and its JSON.
create or replace function spawn_coord_lease(p jsonb, out kind_rank integer, out root text,
                                             out mode text, out body text)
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

-- An invariant: its sort key (variant order, then the list's digest) and
-- its JSON.
create or replace function spawn_coord_invariant(p jsonb, out rank integer, out list text,
                                                 out body text)
language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an invariant');
begin
    rank := array_position(array['protected_paths_untouched', 'registry_covers_files',
                                 'base_tests_kept', 'no_build_time_code', 'leases_respected'],
                           v_type) - 1;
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
create or replace function spawn_coord_acceptance(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an acceptance');
begin
    if v_type in ('scenario', 'check', 'test') then
        perform spawn_coord_fields(p, 'an acceptance', array['type', 'name']);
        return format('{"type":"%s","name":%s}', v_type,
                      spawn_coord_text(p -> 'name', 'an acceptance''s name', 200));
    elsif v_type = 'review' then
        perform spawn_coord_fields(p, 'an acceptance', array['type']);
        return '{"type":"review"}';
    end if;
    perform spawn_coord_refuse('an acceptance', format('no acceptance is %s', to_json(v_type)));
    return null;
end $$;

-- The magic line, then `p_json`: a record, refused over 64 KiB
-- (`RECORD_CAP`).
create or replace function spawn_coord_record(p_json text) returns text
language plpgsql immutable as $$
declare
    v text := E'spawn-context-v1\n' || p_json;
begin
    if octet_length(convert_to(v, 'UTF8')) > 65536 then
        perform spawn_coord_refuse('a spawn-context-v1 record', 'over 65536 bytes');
    end if;
    return v;
end $$;

-- The canonical text of the contract `p` (`TaskContract`).
create or replace function spawn_coord_canonical_contract(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_non_goals text;
    v_leases text;
    v_invariants text;
    v_acceptance text;
begin
    perform spawn_coord_fields(p, 'a contract',
        array['task', 'revision', 'mission', 'source', 'base', 'goal', 'non_goals', 'leases',
              'invariants', 'acceptance', 'context']);
    perform spawn_coord_fields(p -> 'base', 'a contract''s base', array['commit', 'snapshot']);
    perform spawn_coord_fields(p -> 'context', 'a contract''s context',
                               array['bundle', 'through_event']);
    perform spawn_coord_list(p -> 'non_goals', 'a contract''s non-goals', false);
    perform spawn_coord_list(p -> 'leases', 'a contract''s leases', false);
    perform spawn_coord_list(p -> 'invariants', 'a contract''s invariants', false);
    perform spawn_coord_list(p -> 'acceptance', 'a contract''s acceptance', true);
    select string_agg(spawn_coord_text(e, 'a non-goal', 200), ',' order by n)
      into v_non_goals from jsonb_array_elements(p -> 'non_goals') with ordinality as x(e, n);
    select string_agg(l.body, ',' order by l.kind_rank, l.root collate "C", l.mode)
      into v_leases
      from (select distinct s.kind_rank, s.root, s.mode, s.body
              from jsonb_array_elements(p -> 'leases') e
             cross join lateral spawn_coord_lease(e) s) l;
    select string_agg(i.body, ',' order by i.rank, i.list collate "C")
      into v_invariants
      from (select distinct s.rank, s.list, s.body
              from jsonb_array_elements(p -> 'invariants') e
             cross join lateral spawn_coord_invariant(e) s) i;
    select string_agg(spawn_coord_acceptance(e), ',' order by n)
      into v_acceptance from jsonb_array_elements(p -> 'acceptance') with ordinality as x(e, n);
    return spawn_coord_record(format(
        '{"task":%s,"revision":%s,"mission":%s,"source":%s,"base":{"commit":%s,"snapshot":%s},'
        '"goal":%s,"non_goals":[%s],"leases":[%s],"invariants":[%s],"acceptance":[%s],'
        '"context":{"bundle":%s,"through_event":%s}}',
        spawn_coord_i64(p -> 'task', 'a contract''s task'),
        spawn_coord_int(p -> 'revision', 'a contract''s revision', 0, 4294967295),
        spawn_coord_i64(p -> 'mission', 'a contract''s mission'),
        spawn_coord_text(p -> 'source', 'a contract''s source', 200),
        spawn_coord_commit(p -> 'base' -> 'commit', 'a contract''s base commit'),
        spawn_coord_sha(p -> 'base' -> 'snapshot', 'a contract''s base snapshot'),
        spawn_coord_text(p -> 'goal', 'a contract''s goal', 4096),
        v_non_goals, v_leases, v_invariants, v_acceptance,
        spawn_coord_sha(p -> 'context' -> 'bundle', 'a contract''s bundle'),
        spawn_coord_i64(p -> 'context' -> 'through_event', 'a contract''s through_event')));
end $$;

-- The canonical text of the decision `p` (`DecisionRecord`): about a
-- mission, a task or the fleet, at most 2 KiB of text (`DECISION_CAP`),
-- superseding nothing or one decision.
create or replace function spawn_coord_canonical_decision(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_about text;
    v_supersedes text;
    v_tag text;
begin
    perform spawn_coord_fields(p, 'a decision', array['about', 'text', 'supersedes']);
    v_tag := spawn_coord_tag(p -> 'about', 'a decision''s subject');
    if v_tag in ('mission', 'task') then
        perform spawn_coord_fields(p -> 'about', 'a decision''s subject', array['type', 'id']);
        v_about := format('{"type":"%s","id":%s}', v_tag,
                          spawn_coord_i64(p -> 'about' -> 'id', 'a decision''s subject'));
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
        perform spawn_coord_fields(p -> 'supersedes', 'what a decision supersedes',
                                   array['type', 'digest']);
        v_supersedes := format('{"type":"decision","digest":%s}',
                               spawn_coord_sha(p -> 'supersedes' -> 'digest',
                                               'a superseded decision'));
    else
        perform spawn_coord_refuse('what a decision supersedes', 'nothing or a decision');
    end if;
    return spawn_coord_record(format('{"about":%s,"text":%s,"supersedes":%s}', v_about,
                                     spawn_coord_text(p -> 'text', 'a decision''s text', 2048),
                                     v_supersedes));
end $$;

-- A blocker: a decision, leased paths, a task, or the environment.
create or replace function spawn_coord_blocker(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'a blocker');
begin
    if v_type in ('decision', 'environment') then
        perform spawn_coord_fields(p, 'a blocker',
            array['type', case v_type when 'decision' then 'question' else 'what' end]);
        return format('{"type":"%1$s","%2$s":%3$s}', v_type,
                      case v_type when 'decision' then 'question' else 'what' end,
                      spawn_coord_text(p -> case v_type when 'decision' then 'question' else 'what' end,
                                       'a blocker''s text', 512));
    elsif v_type = 'lease' then
        perform spawn_coord_fields(p, 'a blocker', array['type', 'paths']);
        return format('{"type":"lease","paths":%s}',
                      spawn_coord_paths(p -> 'paths', 'a blocker''s paths', true));
    elsif v_type = 'dependency' then
        perform spawn_coord_fields(p, 'a blocker', array['type', 'task']);
        return format('{"type":"dependency","task":%s}',
                      spawn_coord_i64(p -> 'task', 'a blocker''s task'));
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
    select string_agg(spawn_coord_blocker(e), ',' order by n)
      into v from jsonb_array_elements(p) with ordinality as x(e, n);
    return '[' || coalesce(v, '') || ']';
end $$;

-- How a turn ended: done, blocked on its blockers, or failed.
create or replace function spawn_coord_outcome(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_type text := spawn_coord_tag(p, 'an outcome');
    v_failure text;
begin
    if v_type = 'done' then
        perform spawn_coord_fields(p, 'an outcome', array['type']);
        return '{"type":"done"}';
    elsif v_type = 'blocked' then
        perform spawn_coord_fields(p, 'an outcome', array['type', 'on']);
        return format('{"type":"blocked","on":%s}',
                      spawn_coord_blockers(p -> 'on', 'what an outcome is blocked on', true));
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

-- A sealed fact: a claim and its evidence (a blob, or a test or check run
-- on a commit).
create or replace function spawn_coord_fact(p jsonb) returns text
language plpgsql immutable as $$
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
        perform spawn_coord_fields(p -> 'evidence', 'a fact''s evidence',
                                   array['type', 'name', 'commit', 'passed']);
        v_evidence := format('{"type":"%s","name":%s,"commit":%s,"passed":%s}', v_type,
            spawn_coord_text(p -> 'evidence' -> 'name', 'a fact''s evidence name', 200),
            spawn_coord_commit(p -> 'evidence' -> 'commit', 'a fact''s evidence commit'),
            spawn_coord_bool(p -> 'evidence' -> 'passed', 'a fact''s evidence result'));
    else
        perform spawn_coord_refuse('a fact''s evidence', format('no evidence is %s', to_json(v_type)));
    end if;
    return format('{"claim":%s,"evidence":%s}',
                  spawn_coord_text(p -> 'claim', 'a fact''s claim', 300), v_evidence);
end $$;

-- A produced file and its blob digest.
create or replace function spawn_coord_artifact(p jsonb) returns text
language plpgsql immutable as $$
begin
    perform spawn_coord_fields(p, 'an artifact', array['path', 'blob']);
    return format('{"path":%s,"blob":%s}',
                  to_json(spawn_coord_path(p -> 'path', 'an artifact''s path')),
                  spawn_coord_sha(p -> 'blob', 'an artifact''s blob'));
end $$;

-- The canonical text of the sealed handoff `p` (`HandoffPacket`).
create or replace function spawn_coord_canonical_handoff(p jsonb) returns text
language plpgsql immutable as $$
declare
    v_facts text;
    v_artifacts text;
begin
    perform spawn_coord_fields(p, 'a handoff',
        array['task', 'contract', 'commit', 'outcome', 'summary', 'facts', 'artifacts',
              'touched', 'open']);
    perform spawn_coord_list(p -> 'facts', 'a handoff''s facts', false);
    perform spawn_coord_list(p -> 'artifacts', 'a handoff''s artifacts', false);
    select string_agg(spawn_coord_fact(e), ',' order by n)
      into v_facts from jsonb_array_elements(p -> 'facts') with ordinality as x(e, n);
    select string_agg(spawn_coord_artifact(e), ',' order by n)
      into v_artifacts from jsonb_array_elements(p -> 'artifacts') with ordinality as x(e, n);
    return spawn_coord_record(format(
        '{"task":%s,"contract":%s,"commit":%s,"outcome":%s,"summary":%s,"facts":[%s],'
        '"artifacts":[%s],"touched":%s,"open":%s}',
        spawn_coord_i64(p -> 'task', 'a handoff''s task'),
        spawn_coord_sha(p -> 'contract', 'a handoff''s contract'),
        spawn_coord_commit(p -> 'commit', 'a handoff''s commit'),
        spawn_coord_outcome(p -> 'outcome'),
        spawn_coord_text(p -> 'summary', 'a handoff''s summary', 2048),
        v_facts, v_artifacts,
        spawn_coord_paths(p -> 'touched', 'a handoff''s touched paths', false),
        spawn_coord_blockers(p -> 'open', 'what a handoff leaves open', false)));
end $$;

revoke execute on function spawn_coord_refuse(text, text), spawn_coord_fields(jsonb, text, text[]),
    spawn_coord_list(jsonb, text, boolean), spawn_coord_tag(jsonb, text),
    spawn_coord_text(jsonb, text, integer), spawn_coord_int(jsonb, text, numeric, numeric),
    spawn_coord_i64(jsonb, text), spawn_coord_bool(jsonb, text), spawn_coord_sha(jsonb, text),
    spawn_coord_commit(jsonb, text), spawn_coord_path(jsonb, text),
    spawn_coord_paths(jsonb, text, boolean), spawn_coord_lease(jsonb),
    spawn_coord_invariant(jsonb), spawn_coord_acceptance(jsonb), spawn_coord_record(text),
    spawn_coord_canonical_contract(jsonb), spawn_coord_canonical_decision(jsonb),
    spawn_coord_blocker(jsonb), spawn_coord_blockers(jsonb, text, boolean),
    spawn_coord_outcome(jsonb), spawn_coord_fact(jsonb), spawn_coord_artifact(jsonb),
    spawn_coord_canonical_handoff(jsonb) from public;

-- The repository task `p_task`'s worker mounts, by the workspace router's
-- rule (`AGENT_SOURCE`): the first source of the mission behind the first
-- task that came to its agent, unless the agent ran before that task came;
-- `default` otherwise (the default repository, or a mission with no
-- source). A task came to its agent when it was created, or when it was
-- last stolen (`stolen_at_ms`, objective 239): never by lowest id, which
-- would move a taker's repository to that of an older task stolen from a
-- busy worker after the taker was mounted elsewhere. A source is an absolute path or a URL, never
-- `default`; the two repositories `default` stands for share one lease
-- namespace, which only ever adds collisions. A contract's source must be
-- this: its leases are taken where its worker works.
create or replace function spawn_coord_task_repo(p_task bigint) returns text
language sql stable as $$
    select coalesce((select m.sources ->> 0
                       from mission_tasks k join mission_missions m on m.id = k.mission_id
                      where k.agent_id = t.agent_id
                        and not exists (select 1 from spawn_events e
                                         where e.agent_id = t.agent_id
                                           and e.event_name = 'execution.started'
                                           and e.recorded_at_ms
                                               < coalesce(k.stolen_at_ms, k.created_at_ms))
                      order by coalesce(k.stolen_at_ms, k.created_at_ms), k.id limit 1),
                    'default')
      from mission_tasks t where t.id = p_task
$$;
revoke execute on function spawn_coord_task_repo(bigint) from public;

-- Record a task's contract (`task.contracted`). `p_contract` is the
-- contract's canonical spawn-context-v1 text, byte for byte
-- (spawn_coord_canonical_contract; anything else is refused with 22023
-- before it spends a revision): the record's digest is the sha256 of
-- exactly those bytes. The owner or the supervisor writes it for an open
-- task, as the task's next revision. Its leases are checked under the lock
-- of its source, which two missions may share: a lease that overlaps one
-- another open task holds, where either is exclusive, is refused with
-- 23P01 naming the holders (shared with shared never collides; the closed
-- task a continuation takes over from, spawn_coord_handover_predecessor,
-- holds nothing against it). The same revision again with the same bytes
-- is the record already made (key `contract-<task>-<revision>`); with
-- other bytes it is refused. Its source must be the repository its
-- task's worker mounts (spawn_coord_task_repo), refused with 22023
-- otherwise; and it is written only while the task is assigned, delivered
-- or sent back (revise): a reported task, or one its gate judges or lands,
-- keeps the contract its report passed (22023), and a task delivered to a
-- remote node (AR-5C), whose agent works under the context it was sent
-- with, takes none until it is sent back or its work returns (22023). One
-- sent back from a node's work takes one: its revision goes to a node with
-- its context pack, and its handoff is sealed from the returned commit.
create or replace function spawn_task_contract(p_contract text)
returns bigint language plpgsql security definer as $$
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
    if spawn_mission_caller() is null then
        raise exception '% may not write contracts', session_user using errcode = '42501';
    end if;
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
        raise exception 'task % is not a task of mission %', v_task, v_mission
            using errcode = '22023';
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
    -- A report waits for its gate under the contract it was sealed under
    -- (or under none, for prose): the contract changes only while the task
    -- is worked on, so a candidate is never judged under another one.
    select k.state into v_state from mission_tasks k where k.id = v_task;
    if v_state not in ('assigned', 'delivered', 'revise') then
        raise exception 'task % is %: its contract changes only while it is assigned, delivered or sent back (revise); send it back first',
            v_task, v_state using errcode = '22023';
    end if;
    -- A task delivered to a node (AR-5C) works under the context pack it
    -- was sent with: a new contract would reach it only with its next
    -- delivery, so none is taken until it is sent back or its work returns.
    if v_state = 'delivered' and spawn_task_is_remote_delivery(v_task) then
        raise exception 'task % is delivered to a remote node: it takes no new contract; send it back or wait for its return first',
            v_task using errcode = '22023';
    end if;
    v_next := coalesce((select max(c.revision) from coord_contracts c where c.task = v_task), 0) + 1;
    if v_revision <> v_next then
        raise exception 'task % takes contract revision %, not %', v_task, v_next, v_revision
            using errcode = '22023';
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
      join coord_leases h
        on h.source = v_source
       and h.task <> v_task
       and h.task is distinct from v_predecessor
       and spawn_coord_leases_conflict(p.kind, p.root #>> '{}', l.lease ->> 'mode',
                                       h.kind, h.path, h.mode);
    if v_holders is not null then
        raise exception 'the leases of task % collide with those task % holds on %',
            v_task, v_holders, v_source using errcode = '23P01';
    end if;
    return spawn_control_record_keyed(jsonb_build_object(
        'type', 'task.contracted', 'id', v_task, 'revision', v_revision,
        'digest', v_digest, 'contract', v_contract),
        format('contract-%s-%s', v_task, v_revision));
end $$;

-- Record a decision of the supervisor or the owner (`decision.recorded`).
-- `p_decision` is its canonical spawn-context-v1 text, byte for byte
-- (spawn_coord_canonical_decision: at most 2 KiB of text; anything else is
-- refused with 22023), whose sha256 is its digest. It is about a mission
-- or a task that exists, or the fleet; one
-- that supersedes another names a recorded decision still in force (the
-- decisions in force are a chain, never a fork). The same bytes again are
-- the record already made (key `decision-<digest>`).
create or replace function spawn_decision_record(p_decision text)
returns bigint language plpgsql security definer as $$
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
            raise exception 'decision % supersedes %, which is not recorded', v_digest, v_supersedes
                using errcode = '22023';
        end if;
        if v_superseded_by is not null then
            raise exception 'decision % was already superseded by %', v_supersedes, v_superseded_by
                using errcode = '23505';
        end if;
    end if;
    return spawn_control_record_keyed(jsonb_build_object(
        'type', 'decision.recorded', 'digest', v_digest, 'decision', v_decision),
        'decision-' || v_digest);
end $$;

-- Record a drift under an open task (`task.drifted`, a
-- `coord::DriftRecord` whose `task` is the record's `id`): what a move under
-- it means for it, decided when the move happens. Owner only: the
-- integrator writes it for a move of main, the dispatcher for a sibling's
-- checkpoint. Every drift names the contract it was judged against, which
-- must be the task's latest (a newer revision already answers it), and
-- the event that caused it, which must be recorded (docs/design.md §14):
-- - `main_moved` names a `task.landed` or `source.moved` record whose
--   `from` and `to` are the drift's: an integrator stopped between its
--   push and its record has no landing to name, so no drift is written;
--   keyed `drift-<task>-main-<to>`;
-- - `sibling_touched` names the `artifact.committed` of the sibling's
--   checkpoint `commit`, in the sibling's session; keyed
--   `drift-<task>-sib-<event>`.
-- The same key again is the record already made: a restarted integrator or
-- dispatcher judges the same move again under the same key. Anything else
-- is refused with 22023. Folded into no table: the dispatcher reads it.
create or replace function spawn_task_drifted(p_record jsonb)
returns bigint language plpgsql security definer as $$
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
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record drifts', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is distinct from 'task.drifted'
       or jsonb_typeof(p_record -> 'id') is distinct from 'number'
       or jsonb_typeof(v_cause -> 'event') is distinct from 'number'
       or p_record -> 'action' ->> 'type' is null
       or p_record -> 'action' ->> 'type' not in ('refresh_facts', 'rebase', 'replan') then
        raise exception 'task.drifted names its task, its cause''s event and its action: %', p_record
            using errcode = '22023';
    end if;
    v_task := (p_record ->> 'id')::bigint;
    v_event := (v_cause ->> 'event')::bigint;
    select mission_id into v_lock_mission from mission_tasks where id = v_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if not spawn_coord_task_open(v_task) then
        raise exception 'task % is closed: nothing drifts under it', v_task using errcode = '22023';
    end if;
    -- The latest revision, or one it only extends with shared leases: an
    -- automatic extension written while the integrator judged answers no
    -- drift (coord_contracts.valid_digests).
    select c.digest, c.revision into v_digest, v_revision from coord_contracts c
     where c.task = v_task order by c.revision desc limit 1;
    if v_digest is null
       or (p_record ->> 'contract' = any(spawn_coord_held_digests(v_task, v_revision))) is not true then
        raise exception 'task %''s drift names contract %, not its latest (%) nor one the latest only extends with shared leases',
            v_task, p_record ->> 'contract', coalesce(v_digest, 'none') using errcode = '22023';
    end if;
    if v_cause ->> 'type' = 'main_moved' then
        select e.kind -> 'detail' -> 'record' into v_caused from spawn_events e
         where e.id = v_event and e.session_id = 'session_control'
           and e.event_name = 'control.recorded';
        if v_caused ->> 'type' is null
           or v_caused ->> 'type' not in ('task.landed', 'source.moved')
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
                where e.id = v_event and e.session_id = v_sibling.session_id
                  and e.event_name = 'artifact.committed'
                  and e.kind -> 'detail' -> 'artifact' ->> 'commit' = v_cause ->> 'commit') then
            raise exception 'task %''s drift names event %, which is no checkpoint % of task %',
                v_task, v_event, v_cause ->> 'commit', v_cause ->> 'task' using errcode = '22023';
        end if;
        v_key := format('drift-%s-sib-%s', v_task, v_event);
    else
        raise exception 'a drift''s cause is main_moved or sibling_touched, not %', v_cause ->> 'type'
            using errcode = '22023';
    end if;
    return spawn_control_record_keyed(p_record, v_key);
end $$;

-- Whether a report of `p_task` whose content has digest `p_digest` was
-- already found unfinished for the task's current revision (its
-- `task.report_unfinished` record): its worker was told, once, for that
-- content.
create or replace function spawn_task_report_unfinished_recorded(p_task bigint, p_digest text)
returns boolean language sql stable security definer as $$
    select exists (
        select 1
          from spawn_events e
          join mission_tasks k on k.id = p_task
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.report_unfinished'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text
           and e.kind -> 'detail' -> 'record' ->> 'digest' = p_digest
           and (e.kind -> 'detail' -> 'record' ->> 'revision')::integer = k.revisions)
$$;

-- Record that a delivered task's report was read and not taken: it is still
-- a draft (crates/spawn-cli/src/deliver/unfinished.rs). The record names the
-- task's revision, the content's `digest`, the `markers` found (each with
-- its line) and the note that tells the worker (`note`, its idempotency key,
-- and `command_id`). Once per revision and content: false, and nothing
-- recorded, when that content was recorded already, or the task is not
-- delivered. The task stays delivered.
create or replace function spawn_task_report_unfinished(p_task bigint, p_digest text,
                                                        p_markers jsonb, p_note text,
                                                        p_command bigint)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record reports', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_tasks where id = p_task and state = 'delivered')
       or spawn_task_report_unfinished_recorded(p_task, p_digest) then
        return false;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.report_unfinished', 'id', p_task,
        'revision', (select revisions from mission_tasks where id = p_task),
        'digest', p_digest, 'markers', p_markers, 'note', p_note, 'command_id', p_command));
    return true;
end $$;

-- The dispatcher's fork of an assigned objective task's workspace from its
-- predecessor's work failed (crates/spawn-cli/src/main_merge.rs
-- `fork_from_prior`). Recorded once per task, the first failure's error,
-- the predecessor and its commit; returns how long ago that first failure
-- was recorded (ms, the database's clock), from which the dispatcher stops
-- holding the task's Start and starts it without the fork. A task that is
-- not assigned records nothing (null).
create or replace function spawn_task_fork_failed(p_task bigint, p_from bigint, p_commit text,
                                                  p_error text)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_first bigint;
begin
    perform spawn_lock_migrate_shared();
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
            'type', 'task.fork_failed', 'id', p_task, 'from', p_from, 'commit', p_commit,
            'error', p_error));
        return 0;
    end if;
    return spawn_now_ms() - v_first;
end $$;

-- Review a report: accept, or send it back with a note. `p_revision` names
-- the revision of the report the reviewer read (`revisions` in the news and
-- the board); a review of another revision is refused, so a decision on an
-- old report never lands on a newer one. Without it, the report as it is
-- now (a human at the command line); the record names that revision either
-- way. A mission whose gate alone accepts takes no review: its gate is
-- judging the report, and a review would send back the revision it judges.
-- The first version named no revision.
drop function if exists spawn_task_review(bigint, boolean, text);
drop function if exists spawn_task_review(bigint, boolean, text, integer);
create or replace function spawn_task_review(p_task bigint, p_accept boolean, p_note text,
                                             p_revision integer default null,
                                             p_by text default null,
                                             p_handoff_digest text default null,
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
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not review tasks', session_user using errcode = '42501';
    end if;
    if not p_accept and coalesce(trim(p_note), '') = '' then
        raise exception 'sending a task back needs a note';
    end if;
    -- A task that is not `reported` is refused naming its state (an
    -- accept on a task its gate already accepted reads "task N is
    -- accepted", one sent back "task N is sent back for revision"), and a
    -- task that does not exist says so (GitHub #63, part 3).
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
        raise exception 'task % is at revision %, not %: read its report again', p_task,
                        v_revision, p_revision;
    end if;
    if exists (select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
                where k.id = p_task and m.gate is not null and m.accept = 'gate') then
        raise exception 'task % belongs to a mission its gate alone accepts: it is not reviewed',
                        p_task;
    end if;
    if coalesce(trim(p_handoff_digest), '') <> '' then
        select e.kind -> 'detail' -> 'record' ->> 'handoff_digest'
          into v_reported_digest
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
           and e.kind -> 'detail' -> 'record' ->> 'id' = p_task::text
         order by e.session_seq desc limit 1;
        if v_reported_digest is distinct from trim(p_handoff_digest) then
            raise exception 'task % latest handoff digest % does not match review %',
                            p_task, coalesce(v_reported_digest, '<none>'), trim(p_handoff_digest);
        end if;
    end if;
    if p_accept and exists (select 1 from coord_contracts where task = p_task) then
        if coalesce(trim(p_by), '') = ''
           or coalesce(trim(p_handoff_digest), '') = ''
           or coalesce(trim(p_attestation_signature), '') = '' then
            raise exception 'contracted task % cannot be accepted without reviewer identity, handoff digest, and attestation signature',
                            p_task;
        end if;
        if not exists (
            select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
             where k.id = p_task and m.gate is not null
        ) and exists (
            select 1
              from (select contract from coord_contracts where task = p_task order by revision desc limit 1) c,
                   jsonb_array_elements(c.contract -> 'acceptance') elem
             where elem ->> 'type' <> 'review'
        ) then
            raise exception 'contracted task % requires machine gate acceptance and cannot be accepted without a mission gate',
                            p_task;
        end if;
    end if;
    -- A closed mission, or a retired resident, takes no new work: the
    -- report is accepted (when its mission still lands work) or cancelled.
    if not spawn_task_may_move(p_task, case when p_accept then 'accepted' else 'revise' end) then
        raise exception 'task % belongs to a closed mission or a retired resident: it may not %',
                        p_task, case when p_accept then 'be accepted' else 'be sent back' end;
    end if;
    v_record := jsonb_build_object(
        'type', 'task.reviewed', 'id', p_task, 'accepted', p_accept, 'note', p_note,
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

-- A grading record's grade: its rank when it is a wire name (`l1` to
-- `l3`), else null. The checked writers take nothing else; the folds also
-- read a bare rank (spawn_grade_rank).
create or replace function spawn_grade_wire(p_grade jsonb) returns smallint
language sql immutable as $$
    select case when jsonb_typeof(p_grade) = 'string'
                then case p_grade #>> '{}' when 'l1' then 1 when 'l2' then 2 when 'l3' then 3 end
           end::smallint
$$;
revoke execute on function spawn_grade_wire(jsonb) from public;

-- Agent grading's rework step-up (docs/agent-grading.md): a task sent back
-- for its quality runs its next revision on a stronger graded preset. The
-- CLI routes it (`route_preset`, at `TaskDifficulty::for_rework` of the
-- task's quality rejections, the review that sent it back counted) and
-- names the preset; this checks and records `task.rerouted` {id,
-- preset_id, model, from_preset_id, revision, routed_difficulty}, the
-- model the preset's own and the difficulty a wire name (`l1` to `l3`).
-- Refused, recording nothing, for a task that is not sent back, at another
-- revision, assigned without the catalog, routed at another difficulty
-- than its quality rejections step it up to, or to its own preset, or to
-- a preset not in the catalog, not routable, or graded below it. Returns
-- the record.
create or replace function spawn_task_reroute(p_task bigint, p_preset text, p_revision integer,
                                              p_routed_difficulty integer)
returns jsonb language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_task mission_tasks%rowtype;
    v_preset grading_presets%rowtype;
    v_needed integer;
    v_record jsonb;
begin
    perform spawn_lock_migrate_shared();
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
        raise exception 'task % is %, not sent back: only a task sent back is rerouted',
            p_task, v_task.state;
    end if;
    if v_task.revisions is distinct from p_revision then
        raise exception 'task % is at revision %, not %: route it again', p_task,
            v_task.revisions, p_revision;
    end if;
    if v_task.preset_id is null then
        raise exception 'task % was assigned without the grading catalog: it is not rerouted',
            p_task;
    end if;
    -- `TaskDifficulty::for_rework`, the same thresholds.
    v_needed := case when v_task.difficulty = 1 and v_task.quality_rejections >= 3 then 3
                     when v_task.difficulty = 1 and v_task.quality_rejections >= 1 then 2
                     when v_task.difficulty = 2 and v_task.quality_rejections >= 2 then 3
                     else v_task.difficulty end;
    if p_routed_difficulty is distinct from v_needed then
        raise exception 'task % of difficulty l% after % quality rejections is routed at l%, not %',
            p_task, v_task.difficulty, v_task.quality_rejections, v_needed,
            coalesce('l' || p_routed_difficulty, 'nothing');
    end if;
    if p_preset is not distinct from v_task.preset_id then
        raise exception 'task % runs on preset % already: a reroute names another', p_task,
            p_preset;
    end if;
    select * into v_preset from grading_presets where preset_id = p_preset;
    if v_preset.preset_id is null then
        raise exception 'preset % is not in the grading catalog', p_preset;
    end if;
    if v_preset.state not in ('active', 'demoted') then
        raise exception 'preset % is %: only an active or demoted preset is routed',
            p_preset, v_preset.state;
    end if;
    if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_routed_difficulty then
        raise exception 'preset % is graded below the l% task % is routed at', p_preset,
            p_routed_difficulty, p_task;
    end if;
    v_record := jsonb_build_object(
        'type', 'task.rerouted', 'id', p_task, 'preset_id', p_preset,
        'model', v_preset.model_profile, 'from_preset_id', v_task.preset_id,
        'revision', p_revision, 'routed_difficulty', 'l' || p_routed_difficulty)
        -- Phase 2: the preset's named execution profile, when it has one.
        || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end;
    perform spawn_control_record(v_record);
    return v_record;
end $$;

-- The grading catalog's log: every change is one `grading.recorded` event
-- of the control session (agent `agent_control`, source `control`), as the
-- nodes' `node.recorded` are, and outside the control fold: no
-- spawn_control_refold reads them, and `grading_presets` is their fold
-- alone. Applying a record never validates: the log is the truth, and
-- replaying it (`spawn_grading_refold`) gives the same table. Grades are
-- wire names (`l1` to `l3`, null for none). Records:
--   preset.registered    {preset_id, engine_label, model_label, model_profile, cost_rank,
--                         execution_profile (phase 2, optional: a named profile)}
--   preset.onboarded     {preset_id, from_state, to_state, to_grade (null: failed l1),
--                         passed, total, failed_cases, suite}
--   preset.regraded      {preset_id, decision, from_grade, to_grade, from_state, to_state,
--                         first_pass, total}                      (calibration)
--   preset.grade_locked  {preset_id, from_grade, to_grade (null: unlocked), from_state,
--                         to_state}
--   preset.state_changed {preset_id, from_state, to_state}
create or replace function spawn_grading_apply(p_record jsonb, p_at bigint, p_event bigint)
returns void language plpgsql as $$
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
        update grading_presets
           set onboarded_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               calibrated_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at,
               last_event = p_event
         where preset_id = v_id;
    when 'preset.regraded' then
        update grading_presets
           set calibrated_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at,
               last_event = p_event
         where preset_id = v_id;
    when 'preset.grade_locked' then
        update grading_presets
           set locked_grade = spawn_grade_rank(p_record ->> 'to_grade'),
               state = p_record ->> 'to_state', window_start_ms = p_at, updated_at_ms = p_at,
               last_event = p_event
         where preset_id = v_id;
    when 'preset.state_changed' then
        -- A preset enabled again starts its calibration window afresh.
        update grading_presets
           set state = p_record ->> 'to_state',
               window_start_ms = case when p_record ->> 'to_state' = 'disabled'
                                      then window_start_ms else p_at end,
               updated_at_ms = p_at, last_event = p_event
         where preset_id = v_id;
    else
        raise exception 'unknown grading record %', p_record ->> 'type';
    end case;
end $$;

-- Check one grading record against the catalog and append it (owner only:
-- the people and scripts that run `spawn grade`). Refused, recording
-- nothing, naming the first rule that fails. Every record but a
-- registration names the state it moves the preset from, which must be its
-- state now, and the state it moves it to, which must be the one the rule
-- gives; none moves a preset to the state it is in. Returns its event's id.
create or replace function spawn_grading_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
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
            array['type', 'preset_id', 'from_state', 'to_state', 'to_grade', 'passed', 'total',
                  'failed_cases', 'suite']
        when 'preset.regraded' then
            array['type', 'preset_id', 'decision', 'from_grade', 'to_grade', 'from_state',
                  'to_state', 'first_pass', 'total']
        when 'preset.grade_locked' then
            array['type', 'preset_id', 'from_grade', 'to_grade', 'from_state', 'to_state']
        when 'preset.state_changed' then array['type', 'preset_id', 'from_state', 'to_state']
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
    if jsonb_typeof(p_record -> 'preset_id') is distinct from 'string'
       or v_id !~ '^[a-z0-9][a-z0-9_-]{0,63}$' then
        raise exception 'a preset id is [a-z0-9][a-z0-9_-]{0,63}, not %', p_record -> 'preset_id';
    end if;
    select * into v_preset from grading_presets where preset_id = v_id;
    if v_type = 'preset.registered' then
        if v_preset.preset_id is not null then
            raise exception 'preset % is already in the grading catalog', v_id;
        end if;
        if exists (select 1 from unnest(array['engine_label', 'model_label']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'string'
                       or char_length(p_record ->> f) not between 1 and 200
                       or p_record ->> f ~ '^[[:space:]]*$') then
            raise exception 'a preset''s engine and model labels are 1 to 200 characters, not blank';
        end if;
        if p_record ->> 'model_profile' is null
           or p_record ->> 'model_profile' not in ('default', 'cheap') then
            raise exception 'a preset runs on the default or cheap model profile, not %',
                p_record -> 'model_profile';
        end if;
        if p_record ? 'execution_profile'
           and (jsonb_typeof(p_record -> 'execution_profile') is distinct from 'string'
                or p_record ->> 'execution_profile' !~ '^[a-z0-9][a-z0-9_-]{0,63}$'
                or p_record ->> 'execution_profile' in ('default', 'cheap')) then
            raise exception 'a preset''s execution profile is a name [a-z0-9][a-z0-9_-]{0,63} other than default and cheap (those are model_profile), not %',
                p_record -> 'execution_profile';
        end if;
        if (case when jsonb_typeof(p_record -> 'cost_rank') = 'number'
                 then (p_record ->> 'cost_rank')::numeric
                          <> trunc((p_record ->> 'cost_rank')::numeric)
                      or (p_record ->> 'cost_rank')::numeric not between 0 and 1000000
                 else true end) then
            raise exception 'a preset''s cost rank is a whole number from 0 to 1000000, not %',
                p_record -> 'cost_rank';
        end if;
    else
        if v_preset.preset_id is null then
            raise exception 'preset % is not in the grading catalog', v_id;
        end if;
        if p_record ->> 'from_state' is distinct from v_preset.state then
            raise exception 'preset % is %, not %', v_id, v_preset.state, p_record -> 'from_state';
        end if;
        case v_type
        when 'preset.onboarded' then
            if not (jsonb_typeof(p_record -> 'to_grade') = 'null'
                    or spawn_grade_wire(p_record -> 'to_grade') is not null) then
                raise exception 'an onboarding grade is l1, l2, l3 or null, not %',
                    p_record -> 'to_grade';
            end if;
            -- A person's disable stands until a person enables it: only a
            -- preset that has never had a grade (it failed l1) is examined
            -- again while disabled.
            if v_preset.state = 'disabled'
               and coalesce(v_preset.onboarded_grade, v_preset.calibrated_grade,
                            v_preset.locked_grade) is not null then
                raise exception 'preset % is disabled: enable it (spawn grade enable %) before onboarding it again',
                    v_id, v_id;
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
                raise exception 'preset % is %: calibration grades only a routed preset', v_id,
                    v_preset.state;
            end if;
            if v_from is null or v_from is distinct from v_preset.calibrated_grade then
                raise exception 'preset % is graded l%, not %', v_id, v_preset.calibrated_grade,
                    p_record -> 'from_grade';
            end if;
            if not coalesce(case p_record ->> 'decision'
                   when 'demote' then v_to = v_from - 1 and p_record ->> 'to_state' = 'demoted'
                   when 'restore' then v_to = v_from + 1 and v_to <= v_preset.onboarded_grade
                                       and p_record ->> 'to_state'
                                           = case when v_to = v_preset.onboarded_grade
                                                  then 'active' else 'demoted' end
                   when 'disable' then v_from = 1 and v_to = 1
                                       and p_record ->> 'to_state' = 'disabled'
                   else false end, false) then
                raise exception 'a calibration of preset % from % to % as % is not one step it takes',
                    v_id, p_record -> 'from_grade', p_record -> 'to_grade', p_record -> 'to_state';
            end if;
            if jsonb_typeof(p_record -> 'first_pass') is distinct from 'number'
               or jsonb_typeof(p_record -> 'total') is distinct from 'number' then
                raise exception 'a calibration names first_pass and total, numbers';
            end if;
        when 'preset.grade_locked' then
            if not (jsonb_typeof(p_record -> 'to_grade') = 'null'
                    or spawn_grade_wire(p_record -> 'to_grade') is not null) then
                raise exception 'a locked grade is l1, l2, l3 or null, not %', p_record -> 'to_grade';
            end if;
            if spawn_grade_wire(p_record -> 'from_grade') is distinct from v_preset.locked_grade
               or (jsonb_typeof(p_record -> 'from_grade') <> 'null'
                   and spawn_grade_wire(p_record -> 'from_grade') is null) then
                raise exception 'preset % has locked grade %, not %', v_id,
                    coalesce('l' || v_preset.locked_grade, 'none'), p_record -> 'from_grade';
            end if;
            v_to := spawn_grade_wire(p_record -> 'to_grade');
            if v_to is not distinct from v_preset.locked_grade then
                raise exception 'preset % has locked grade % already', v_id,
                    coalesce('l' || v_preset.locked_grade, 'none');
            end if;
            -- Unlocking the only grade of a routed preset leaves it
            -- ungraded: unexamined again, never routed on nothing.
            v_state := case when v_to is null and v_preset.calibrated_grade is null
                                 and v_preset.state in ('active', 'demoted')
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
                raise exception 'preset % has no grade: onboard it or lock its grade before enabling it',
                    v_id;
            else
                v_state := case when v_preset.calibrated_grade is null
                                     or v_preset.calibrated_grade = v_preset.onboarded_grade
                                then 'active' else 'demoted' end;
                if p_record ->> 'to_state' is distinct from v_state then
                    raise exception 'preset % enabled is %, not %', v_id, v_state,
                        p_record -> 'to_state';
                end if;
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

-- Rebuild the grading catalog from its log. Idempotent: it starts from an
-- empty table every time.
create or replace function spawn_grading_refold()
returns void language plpgsql as $$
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
         where e.session_id = 'session_control' and e.event_name = 'grading.recorded'
         order by e.session_seq
    loop
        perform spawn_grading_apply(v_event.record, v_event.recorded_at_ms, v_event.id);
    end loop;
end $$;

create or replace function spawn_task_cancel(p_task bigint)
returns void language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if spawn_mission_caller() is null then
        raise exception '% may not cancel tasks', session_user using errcode = '42501';
    end if;
    if not exists (
        select 1
          from mission_tasks k
          join mission_missions m on m.id = k.mission_id
         where k.id = p_task
           and (
               k.state in ('assigned', 'delivered', 'reported', 'revise')
               or (k.state = 'accepted' and m.gate is not null)
               -- An accepted task with a contract on an open ungated
               -- mission would take its leases back with a restored gate
               -- (spawn_coord_reopened_leases): its cancel takes it out of
               -- that set, so the owner can settle a collision first.
               or (k.state = 'accepted' and m.gate is null and m.state in ('open', 'active')
                   and exists (select 1 from coord_contracts c where c.task = k.id))
           )
    ) then
        raise exception 'task % is already closed', p_task;
    end if;
    if exists (select 1 from spawn_remote_return_locks where task_id = p_task) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            p_task using errcode = '55000';
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', p_task,
                                                    'by', spawn_task_cancel_by()));
end $$;

-- The dispatcher's re-issue, owner only (docs/fleet-architecture.md §3,
-- "Deliveries"): a task waiting for its first delivery, whose retries are
-- spent and none of whose attempts may have typed, is cancelled and
-- assigned again, in this one transaction, so its objective (if any) has a
-- task in flight throughout. `p_attempts` is every attempt of the spent
-- delivery, in order (`command`, `key`, `error`), as the dispatcher read
-- them from the queue: the `task.cancelled` record keeps them, names `by`
-- `spawn-dispatch` and `reissued_as` the new task, whose `task.assigned`
-- names `reissue_of` and copies the old task's mission, kind, worker (a
-- resident's; an ephemeral task gets a new worker with the same label, as
-- `spawn_task_assign` names it), brief, model, objective, scenario and
-- `created_by`. Refused for a task that is not `assigned` at revision 0,
-- one that is itself a re-issue, or one the closure rule holds. Returns the
-- new task's id.
create or replace function spawn_task_reissue(p_task bigint, p_attempts jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_lock_mission bigint;
    v_old mission_tasks%rowtype;
    v_id bigint;
    v_agent text;
    v_session text;
    v_label text;
begin
    perform spawn_lock_migrate_shared();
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
        raise exception 'task % is %, not waiting for its first delivery: it is not re-issued',
            p_task, v_old.state;
    end if;
    if v_old.reissue_of is not null then
        raise exception 'task % re-issues task % already: it is not re-issued again',
            p_task, v_old.reissue_of;
    end if;
    if jsonb_typeof(p_attempts) is distinct from 'array' or jsonb_array_length(p_attempts) = 0 then
        raise exception 'the re-issue of task % names no attempts of its delivery', p_task;
    end if;
    if not spawn_task_may_reassign(p_task) then
        raise exception 'task % may not be assigned again (its mission or worker is closed)',
            p_task;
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
        'type', 'task.cancelled', 'id', p_task, 'by', 'spawn-dispatch', 'reissued_as', v_id,
        'attempts', p_attempts));
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', v_old.mission_id,
        'kind', v_old.kind, 'agent_id', v_agent, 'session_id', v_session,
        'brief', v_old.brief, 'model', v_old.model, 'created_by', v_old.created_by,
        'objective', v_old.objective, 'scenario', v_old.scenario, 'reissue_of', p_task,
        'difficulty', case when v_old.difficulty <> 2 then 'l' || v_old.difficulty end,
        'preset_id', v_old.preset_id,
        'first_preset_id', nullif(v_old.first_preset_id, v_old.preset_id),
        'quality_rejections', nullif(v_old.quality_rejections, 0))));
    return v_id;
end $$;

-- Restart and reassign (docs/fleet-architecture.md §9, "Restart and
-- reassign"): a delivered task's worker that stalled is given a fresh
-- execution, or its task a fresh worker, keeping what it did. Both take a
-- `delivered` task only; any other (or an unknown one) is refused with its
-- state named (SQLSTATE 55000), and nothing is recorded. `p_by` is who asks,
-- as a `task.cancelled` names it (spawn_task_cancel_by; `human` for the page,
-- spawn_human_restart). Each returns `{task, session_id, agent_id}`: the
-- task and the worker that now carry the work. The `_as` functions are
-- called by the checked ones below, never granted to a login.
--
-- A restart records `task.restarted` {task, session_id, agent_id,
-- execution_id (the running one, else null), by, reason, n (from 1, per
-- task)}; the dispatcher stops that execution (`restart-<task>-<n>-stop`, a
-- Stop: its final checkpoint kept) and, once its end is recorded, resumes
-- the same native session (`restart-<task>-<n>`). The recovery records that
-- end `restarted`, `final`.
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
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    select * into v_task from mission_tasks where id = p_task;
    if v_task.id is null then
        raise exception 'task % does not exist: there is nothing to restart', p_task
            using errcode = '55000';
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
        -- A dead-lettered agent job has no live remote execution: restart
        -- resets the task for a FRESH remote dispatch (the CLI calls
        -- agent_jobs::dispatch immediately after this record; the automatic
        -- remote-redispatch pass covers a failed CLI dispatch). This is the
        -- path the task_stalled alert's `spawn task restart --id N` advice
        -- promises (production task #8, 2026-12-05).
        if v_job_kind = 'agent' and v_job_state = 'dead_letter' then
            if exists (select 1 from spawn_remote_return_locks l where l.task_id = p_task) then
                raise exception 'task %: its dead remote job % has a reserved return publication; retry shortly',
                    p_task, v_remote_job using errcode = '55000';
            end if;
            select count(*) + 1 into v_n
              from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
               and e.kind -> 'detail' -> 'record' ->> 'task' = p_task::text;
            perform spawn_control_record(
                jsonb_build_object(
                    'type', 'task.restarted', 'task', p_task,
                    'session_id', v_task.session_id, 'agent_id', v_task.agent_id,
                    'execution_id', null, 'by', p_by,
                    'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'n', v_n,
                    'redispatch', true, 'remote', true,
                    'old_remote_job', v_remote_job,
                    'mission_id', v_task.mission_id,
                    'revisions', v_task.revisions)
                || case when p_key is not null then jsonb_build_object('key', p_key) else '{}'::jsonb end);
            return jsonb_build_object(
                'task', p_task, 'mission_id', v_task.mission_id,
                'session_id', v_task.session_id, 'agent_id', v_task.agent_id,
                'remote', true, 'redispatch', true,
                'old_remote_job', v_remote_job,
                'revisions', v_task.revisions,
                'reset_state', case when v_task.revisions > 0 then 'revise' else 'assigned' end);
        end if;
        raise exception 'task % is delivered to a remote node (job % is %, kind %): its remote job cannot be restarted locally; for a live or failed lease use `spawn remote-agent recover --job-id %`, and only a dead-lettered agent job takes `spawn task restart` redispatch',
            p_task, coalesce(v_remote_job, '?'), coalesce(v_job_state, 'unknown'),
            coalesce(v_job_kind, 'unknown'), coalesce(v_remote_job, '?')
            using errcode = '55000';
    end if;
    select s.execution_id into v_execution
      from agent_status s where s.session_id = v_task.session_id and s.live;
    select count(*) + 1 into v_n
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
       and e.kind -> 'detail' -> 'record' ->> 'task' = p_task::text;
    perform spawn_control_record(
        jsonb_build_object(
            'type', 'task.restarted', 'task', p_task, 'session_id', v_task.session_id,
            'agent_id', v_task.agent_id, 'execution_id', v_execution, 'by', p_by,
            'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'n', v_n)
        || case when p_key is not null then jsonb_build_object('key', p_key) else '{}'::jsonb end);
    return jsonb_build_object('task', p_task, 'session_id', v_task.session_id,
                              'agent_id', v_task.agent_id);
end $$;

-- A reassign, in one transaction as the re-issue does (spawn_task_reissue):
-- the old task's `task.cancelled` names `by`, `reason` and `reassigned_as`
-- (the new task); the new task's `task.assigned` names `reassign_of` (the
-- old) and copies its mission, brief, model, objective, scenario and
-- `created_by`, kind `ephemeral`, with a fresh worker named after the old
-- one's label (`agent_worker_<label>_<new id>`; a resident's name is its
-- label). The dispatcher stops the old worker (`reassign-<task>-stop`, its
-- final checkpoint kept), delivers the new task once it has ended, and its
-- branch starts from the old worker's last checkpoint (OBJECTIVE_FORK).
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
begin
    perform spawn_lock_migrate_shared();
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    select * into v_old from mission_tasks where id = p_task;
    if v_old.id is null then
        raise exception 'task % does not exist: there is nothing to reassign', p_task
            using errcode = '55000';
    end if;
    if v_old.state <> 'delivered' then
        raise exception 'task % is %, not delivered: only a delivered task is reassigned',
            p_task, v_old.state using errcode = '55000';
    end if;
    if not spawn_task_may_reassign(p_task) then
        raise exception 'task % may not be assigned again (its mission or worker is closed)',
            p_task using errcode = '55000';
    end if;
    if exists (select 1 from spawn_remote_return_locks where task_id = p_task) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            p_task using errcode = '55000';
    end if;
    v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    v_label := coalesce(substring(v_old.agent_id from '^agent_worker_(.+)_[0-9]+$'),
                        (select r.name from mission_residents r where r.agent_id = v_old.agent_id),
                        'task');
    v_label := trim(both '_' from left(regexp_replace(lower(v_label), '[^a-z0-9]+', '_', 'g'), 20));
    if v_label = '' then v_label := 'task'; end if;
    v_agent := format('agent_worker_%s_%s', v_label, v_id);
    v_session := format('session_worker_%s_%s', v_label, v_id);
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object(
        'type', 'task.cancelled', 'id', p_task, 'by', p_by,
        'reason', nullif(btrim(coalesce(p_reason, '')), ''), 'reassigned_as', v_id,
        'key', p_key)));
    perform spawn_control_record(jsonb_strip_nulls(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', v_old.mission_id,
        'kind', 'ephemeral', 'agent_id', v_agent, 'session_id', v_session,
        'brief', v_old.brief, 'model', v_old.model, 'created_by', v_old.created_by,
        'objective', v_old.objective, 'scenario', v_old.scenario, 'reassign_of', p_task,
        'difficulty', case when v_old.difficulty <> 2 then 'l' || v_old.difficulty end,
        'preset_id', v_old.preset_id,
        'first_preset_id', nullif(v_old.first_preset_id, v_old.preset_id),
        'quality_rejections', nullif(v_old.quality_rejections, 0))));
    return jsonb_build_object('task', v_id, 'session_id', v_session, 'agent_id', v_agent);
end $$;

-- The checked restart and reassign of the owner (the CLI) and the
-- supervisor's login: `by` as spawn_task_cancel_by names the caller.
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

-- A person's restart or reassign from the agent page (`spawn serve`, `POST
-- /api/session/<id>/restart` and `/reassign`): the delivered task of
-- session `p_session` (its latest), restarted or reassigned with `by`
-- `human`. A session that holds no delivered task is refused (SQLSTATE
-- 55000, which the page answers 409) and nothing is recorded. Only the
-- `spawn_human` login may call it, beside `spawn_human_input` and
-- `spawn_human_key`; it may call no other mission function. `p_action` is
-- `restart` or `reassign`; the reason is at most 2000 bytes.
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
        raise exception 'a person restarts or reassigns, not %', coalesce(p_action, 'null')
            using errcode = '22023';
    end if;
    if octet_length(coalesce(p_reason, '')) > 2000 then
        raise exception 'a reason is at most 2000 bytes, not %', octet_length(p_reason)
            using errcode = '22023';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a restart or reassign needs an idempotency key of 1 to 256 bytes, no control character'
            using errcode = '22023';
    end if;
    v_norm_reason := nullif(btrim(coalesce(p_reason, '')), '');
    perform spawn_lock_migrate_shared();
    -- Global L2(0) strictly precedes per-mission L2 in restart_as / reassign_as.
    perform pg_advisory_xact_lock(1399957402, 0);
    select e.id, e.kind -> 'detail' -> 'record' as r into v_first
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'by' = 'human'
       and e.kind -> 'detail' -> 'record' ->> 'key' = p_key
       and (
           e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
           or (
               e.kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
               and e.kind -> 'detail' -> 'record' ? 'reassigned_as'
           )
       )
     order by e.id limit 1;
    if v_first.id is not null then
        if v_first.r ->> 'type' = 'task.restarted' then
            if p_action <> 'restart'
               or v_first.r ->> 'session_id' is distinct from p_session
               or (v_first.r ->> 'reason') is distinct from v_norm_reason then
                raise exception 'idempotency key % was already used for another restart or reassign: send this one with a new key',
                    quote_literal(p_key) using errcode = '23505';
            end if;
            return jsonb_build_object(
                'task', (v_first.r ->> 'task')::bigint,
                'session_id', v_first.r ->> 'session_id',
                'agent_id', v_first.r ->> 'agent_id');
        else
            select t.session_id into v_old_session
              from mission_tasks t where t.id = (v_first.r ->> 'id')::bigint;
            select t.id, t.session_id, t.agent_id into v_new
              from mission_tasks t where t.id = (v_first.r ->> 'reassigned_as')::bigint;
            if p_action <> 'reassign'
               or v_old_session is distinct from p_session
               or (v_first.r ->> 'reason') is distinct from v_norm_reason then
                raise exception 'idempotency key % was already used for another restart or reassign: send this one with a new key',
                    quote_literal(p_key) using errcode = '23505';
            end if;
            return jsonb_build_object(
                'task', v_new.id,
                'session_id', v_new.session_id,
                'agent_id', v_new.agent_id);
        end if;
    end if;
    select k.id into v_task from mission_tasks k
     where k.session_id = p_session and k.state = 'delivered'
     order by k.id desc limit 1;
    if v_task is null then
        raise exception '% holds no delivered task: there is nothing to %', p_session, p_action
            using errcode = '55000';
    end if;
    if p_action = 'restart' then
        return spawn_task_restart_as(v_task, p_reason, 'human', p_key);
    end if;
    return spawn_task_reassign_as(v_task, p_reason, 'human', p_key);
end $$;

do $$
begin
    execute format('alter function spawn_human_task(text, text, text, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_human_task(text, text, text, text) from public';
    execute format('grant execute on function spawn_human_task(text, text, text, text) to %I',
                   spawn_login_role('spawn_human'));
end
$$;

-- A resident starts only after a human approves it.
-- Whether `p_session`'s resident has a cancel notice not yet told: its
-- latest delivered task is cancelled, and no `cancel-notice-<task>-<n>`
-- command of the dispatcher is recorded (deliver::Work::blocked, as
-- CANCELLED_DELIVERIES reads it). The command's outcome does not block it.
create or replace function spawn_cancel_notice_untold(p_session text)
returns boolean language sql stable as $$
    select exists (
        select 1
          from mission_tasks k
          join mission_residents r on r.agent_id = k.agent_id and r.state <> 'retired'
         where k.session_id = p_session and k.state = 'cancelled' and k.kind = 'resident'
           and k.delivered_at_ms is not null
           and not exists (select 1 from mission_tasks later
                            where later.session_id = k.session_id and later.id <> k.id
                              and later.delivered_at_ms is not null
                              and (later.delivered_at_ms, later.id) > (k.delivered_at_ms, k.id))
           and not exists (select 1 from spawn_commands c
                            where c.session_id = k.session_id and c.principal = 'spawn-dispatch'
                              and c.idempotency_key like 'cancel-notice-' || k.id || '-%'))
$$;

-- Work stealing (objective 239, docs/fleet-architecture.md §3.2 "Work
-- stealing"): move `p_task`, queued and unstarted, to the idle resident
-- `p_to` of its worker's pool, `p_by` (`spawn-dispatch`, or `human` for
-- the owner's `spawn task steal`) naming who and `p_reason` why. Owner only
-- (the dispatcher's login and the owner's are the owner). Under the append
-- lock it checks, in this order, and refuses with the first rule that
-- fails, recording nothing: the task is queued (resident, assigned, never
-- revised, no `deliver-<task>-` command); not pinned; its mission open, not
-- paused, not halted; the taker an approved resident, not its worker; both
-- in one pool; the taker idle (no open task of its own, no cancel notice
-- not yet told); the task in its worker's queue, never the one delivery
-- gives its worker now. Then one `task.stolen`, folded onto the task's
-- session and agent; a contracted task moves only to a taker that mounts
-- the repository its contract and leases are on (spawn_coord_task_repo,
-- read after the fold, with the taker as its worker), or the move is
-- refused with 22023 and undone. Returns {task, from_session, to_session,
-- agent_id}.
create or replace function spawn_task_steal(p_task bigint, p_to text, p_by text,
                                            p_reason text default null)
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
                where idempotency_key like 'deliver-' || p_task || '-%') then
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
        raise exception 'task % cannot go to % (pool % is not %)', p_task, p_to,
            v_worker.pool, v_taker.pool;
    end if;
    select k.id, k.state into v_open
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.session_id = v_taker.session_id
       and (k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
            or (k.state = 'accepted' and m.gate is not null))
     order by k.id limit 1;
    if found then
        raise exception 'task % cannot go to % (not idle: task % %)', p_task, p_to,
            v_open.id, v_open.state;
    end if;
    if spawn_cancel_notice_untold(v_taker.session_id) then
        raise exception 'task % cannot go to % (not idle: a cancel notice is not told)',
            p_task, p_to;
    end if;
    -- In its worker's queue: the worker holds an open task delivery waits
    -- on, a cancel notice not yet told, or an older task of its own. A
    -- worker's own assigned tasks do not make it busy: an idle worker's
    -- oldest task is the one delivery gives it now.
    if not exists (select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
                    where k.session_id = v_task.session_id and k.id <> p_task
                      and (k.state in ('delivered', 'reported', 'revise', 'landing')
                           or (k.state = 'accepted' and m.gate is not null)
                           or (k.state = 'assigned' and k.id < p_task)))
       and not spawn_cancel_notice_untold(v_task.session_id) then
        raise exception 'task % is its worker''s next (its worker is idle)', p_task;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.stolen', 'id', p_task,
        'from_session', v_task.session_id, 'from_agent', v_task.agent_id,
        'to_session', v_taker.session_id, 'to_agent', v_taker.agent_id,
        'pool', v_taker.pool, 'by', p_by, 'reason', nullif(trim(coalesce(p_reason, '')), ''),
        'queued_since_ms', v_task.created_at_ms));
    -- A contracted task's leases are booked on its contract's source, the
    -- repository its worker mounts: the taker must mount that one too.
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
-- `p_pool` (objective 239): the resident's pool, whose members may take
-- each other's queued tasks once approved; null, none.
create or replace function spawn_resident_propose(p_name text, p_charter text,
                                                  p_pool text default null)
returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
begin
    perform spawn_lock_migrate_shared();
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
    perform spawn_control_record(jsonb_build_object(
        'type', 'resident.proposed', 'name', p_name, 'charter', p_charter,
        'proposed_by', case when v_caller = 'owner' then 'human' else v_caller end)
        || case when p_pool is not null then jsonb_build_object('pool', p_pool)
                else '{}'::jsonb end);
end $$;

create or replace function spawn_resident_approve(p_name text)
returns void language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human approves a resident' using errcode = '42501';
    end if;
    if not exists (select 1 from mission_residents where name = p_name and state = 'proposed') then
        raise exception 'resident % is not a proposal', p_name;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'resident.approved', 'name', p_name));
end $$;

create or replace function spawn_resident_retire(p_name text)
returns void language plpgsql security definer as $$
declare
    v_open bigint[];
    v_lock_key integer;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    for v_lock_key in
        select distinct spawn_mission_lock_key(k.mission_id) as lock_key
          from mission_tasks k
          join mission_residents r on r.agent_id = k.agent_id
         where r.name = p_name and k.state <> 'cancelled'
         order by lock_key
    loop
        perform pg_advisory_xact_lock(1399957402, v_lock_key);
    end loop;
    if spawn_mission_caller() is null then
        raise exception '% may not retire residents', session_user using errcode = '42501';
    end if;
    if not exists (select 1 from mission_residents where name = p_name and state <> 'retired') then
        raise exception 'resident % is already retired', p_name;
    end if;
    -- A task the retirement cancels whose node's return is being published
    -- (AR-5C, spawn_remote_return_locks) holds it off (55000), as a close's.
    if exists (select 1 from mission_tasks k
                 join mission_missions m on m.id = k.mission_id
                 join mission_residents r on r.agent_id = k.agent_id
                 join spawn_remote_return_locks l on l.task_id = k.id
                where r.name = p_name
                  and not spawn_task_may_continue(k.state, m.state, m.gate is not null, 'retired')) then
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
-- The first version took no objectives.
drop function if exists spawn_mission_configure(bigint, text, text, jsonb);
create or replace function spawn_mission_configure(p_mission bigint, p_gate text, p_accept text,
                                                   p_budget jsonb, p_objectives jsonb)
returns void language plpgsql security definer as $$
declare
    v_landing bigint;
    v_gate text;
    v_lock_key integer;
    v_collision text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human sets a mission''s gate' using errcode = '42501';
    end if;
    if p_gate is not null and left(p_gate, 1) <> '/' then
        raise exception 'a gate is an absolute path, not %', p_gate;
    end if;
    if coalesce(p_accept, 'review') not in ('review', 'gate') then
        raise exception 'a mission accepts by review or gate, not %', p_accept;
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and state in ('open', 'active')) then
        raise exception 'mission % is not open', p_mission;
    end if;
    -- A backlog is an absolute directory on this host, or (Phase 3, `spawn
    -- project up`) a directory of the mission's source read at its main
    -- from the source's mirror: relative, no `.` or `..` segment, no `-`
    -- first, and only on a mission that has a source.
    if p_objectives is not null and (
           coalesce(p_objectives ->> 'resident', '') = ''
           or not (left(coalesce(p_objectives ->> 'backlog', ''), 1) = '/'
                   or (coalesce(p_objectives ->> 'backlog', '')
                           ~ '^[A-Za-z0-9_.][A-Za-z0-9_.-]*(/[A-Za-z0-9_.-]+)*/?$'
                       and coalesce(p_objectives ->> 'backlog', '') !~ '(^|/)\.\.?(/|$)'
                       and exists (select 1 from mission_missions
                                    where id = p_mission and sources ->> 0 is not null)))) then
        raise exception 'objectives need an absolute backlog and a resident (or a backlog directory of the mission''s source)';
    end if;
    -- Where the mission's resident runs (Phase 3): `local`, a terminal on
    -- this host the supervisor keeps; `remote`, work dispatched to nodes,
    -- for which no terminal on this host is ever started or expected.
    if p_objectives ? 'placement'
       and (jsonb_typeof(p_objectives -> 'placement') is distinct from 'string'
            or p_objectives ->> 'placement' not in ('local', 'remote')) then
        raise exception 'an objective mission''s placement is local or remote, not %',
            p_objectives -> 'placement';
    end if;
    -- The feature map's mapping is an identity file the page reads
    -- (crates/spawn-cli/src/serve/feature_map.rs): an absolute path, never
    -- a status.
    if p_objectives ? 'features'
       and (jsonb_typeof(p_objectives -> 'features') is distinct from 'string'
            or left(p_objectives ->> 'features', 1) <> '/') then
        raise exception 'a mission''s features is the absolute path of its feature map, not %',
            p_objectives -> 'features';
    end if;
    if p_objectives is not null and p_gate is null then
        raise exception 'objectives need a gate to land on';
    end if;
    -- A daily budget in money (objective 041): US dollars, above zero.
    if p_budget ? 'daily_usd'
       and (jsonb_typeof(p_budget -> 'daily_usd') is distinct from 'number'
            or (p_budget ->> 'daily_usd')::numeric <= 0) then
        raise exception 'a mission''s daily_usd is an amount of US dollars above zero, not %',
            p_budget -> 'daily_usd';
    end if;
    -- The worker limit: how many objective tasks may be in flight at once.
    if p_objectives ? 'workers'
       and (jsonb_typeof(p_objectives -> 'workers') is distinct from 'number'
            or (p_objectives ->> 'workers')::numeric < 1
            or (p_objectives ->> 'workers')::numeric > 128
            or (p_objectives ->> 'workers')::numeric <> trunc((p_objectives ->> 'workers')::numeric)) then
        raise exception 'an objective mission''s workers is a whole number from 1 to 128, not %',
            p_objectives -> 'workers';
    end if;
    if p_objectives ? 'model'
       and (jsonb_typeof(p_objectives -> 'model') is distinct from 'string'
            or p_objectives ->> 'model' not in ('default', 'cheap')) then
        raise exception 'an objective mission''s model is default or cheap, not %',
            p_objectives -> 'model';
    end if;
    -- Agents' branches reach only a directory on this host (the pusher's
    -- one producer since the cross-host cut): a gate on a URL would wait
    -- for a push nobody makes. A source the integrator cannot find is
    -- halted by it.
    if p_gate is not null and exists (
        select 1 from mission_missions
         where id = p_mission and sources ->> 0 is not null and left(sources ->> 0, 1) <> '/') then
        raise exception 'mission % has a remote source: a gate lands only on a directory on this host',
                        p_mission;
    end if;
    -- GitHub issue #9: a task in `landing` (accepted, not yet landed) is
    -- landed by the integrator only while its mission has a gate it accepts
    -- by; clearing the gate, or moving accept away from gate, would leave the
    -- task where nothing lands it and `spawn task cancel` refuses it. So
    -- neither goes through while a task of the mission is landing.
    select k.id into v_landing
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.mission_id = p_mission and k.state = 'landing'
       and ((m.gate is not null and p_gate is null)
            or (m.accept = 'gate' and coalesce(p_accept, 'review') <> 'gate'))
     order by k.id limit 1;
    if v_landing is not null then
        raise exception 'mission %: task % is landing; clearing the gate or moving accept away from gate waits until nothing lands',
            p_mission, v_landing;
    end if;
    -- A gate restored on an ungated mission opens its accepted tasks again,
    -- and they take their latest contract's leases back (the
    -- `mission.configured` fold, spawn_coord_reopened_leases). Checked
    -- first, under the lock of each of their sources in key order: a lease
    -- that collides with one another task holds, or with another reopened
    -- task's, refuses the gate with 23P01 and the mission stays ungated.
    select m.gate into v_gate from mission_missions m where m.id = p_mission;
    if v_gate is null and p_gate is not null then
        for v_lock_key in
            select distinct spawn_coord_source_lock_key(r.source) as lock_key
              from spawn_coord_reopened_leases(p_mission) r
             order by lock_key
        loop
            perform pg_advisory_xact_lock(1399957402, v_lock_key);
        end loop;
        select format('task %s collides with task %s on %s', r.task, h.task, r.source)
          into v_collision
          from spawn_coord_reopened_leases(p_mission) r
          join coord_leases h
            on h.source = r.source and h.task <> r.task
           and spawn_coord_leases_conflict(r.kind, r.path, r.mode, h.kind, h.path, h.mode)
         order by r.task, h.task
         limit 1;
        if v_collision is null then
            select format('task %s collides with task %s on %s', a.task, b.task, a.source)
              into v_collision
              from spawn_coord_reopened_leases(p_mission) a
              join spawn_coord_reopened_leases(p_mission) b
                on b.source = a.source and a.task < b.task
               and spawn_coord_leases_conflict(a.kind, a.path, a.mode, b.kind, b.path, b.mode)
             order by a.task, b.task
             limit 1;
        end if;
        if v_collision is not null then
            raise exception 'mission %: restoring the gate reopens its accepted tasks, and %',
                p_mission, v_collision using errcode = '23P01';
        end if;
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'mission.configured', 'id', p_mission, 'gate', p_gate,
        'accept', coalesce(p_accept, 'review'), 'budget', p_budget, 'objectives', p_objectives));
end $$;

-- Change some of a mission's settings and keep the rest (owner only;
-- `spawn mission configure`, objective 027). `p_change` names only what
-- changes: `gate` and `accept` replace theirs when present (a JSON null
-- gate clears it); `budget` and `objectives` merge key by key into the
-- current ones (a key set to null is removed, so `workers` falls back to
-- its default 1; the whole setting set to null is cleared; one left empty
-- is cleared). The result is computed from the mission's row read under
-- the append lock that records it, so a concurrent change is never lost and
-- no caller stores a configuration it did not read; `spawn_mission_configure`
-- checks it and records it whole: `mission.configured` always carries every
-- setting. A change that leaves the settings as they were records nothing.
-- Returns `{mission, before, after}`, each `{gate, accept, budget,
-- objectives}`.
create or replace function spawn_mission_reconfigure(p_mission bigint, p_change jsonb)
returns jsonb language plpgsql security definer as $$
declare
    v_gate text;
    v_accept text;
    v_budget jsonb;
    v_objectives jsonb;
    v_before jsonb;
    v_after jsonb;
    v_key text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human sets a mission''s gate' using errcode = '42501';
    end if;
    if jsonb_typeof(p_change) is distinct from 'object' then
        raise exception 'a mission''s change is a JSON object, not %', p_change;
    end if;
    for v_key in select jsonb_object_keys(p_change) loop
        if v_key not in ('gate', 'accept', 'budget', 'objectives') then
            raise exception 'a mission has no setting %', v_key;
        end if;
    end loop;
    select gate, accept, budget, objectives into v_gate, v_accept, v_budget, v_objectives
      from mission_missions where id = p_mission and state in ('open', 'active');
    if not found then
        raise exception 'mission % is not open', p_mission;
    end if;
    -- The fold stores a setting recorded as null as JSON null: no setting.
    v_budget := nullif(v_budget, 'null'::jsonb);
    v_objectives := nullif(v_objectives, 'null'::jsonb);
    v_before := jsonb_build_object('gate', v_gate, 'accept', v_accept, 'budget', v_budget,
                                   'objectives', v_objectives);
    if p_change ? 'gate' then
        v_gate := p_change ->> 'gate';
    end if;
    if p_change ? 'accept' then
        v_accept := p_change ->> 'accept';
    end if;
    v_budget := spawn_settings_merge(v_budget, p_change, 'budget');
    v_objectives := spawn_settings_merge(v_objectives, p_change, 'objectives');
    v_after := jsonb_build_object('gate', v_gate, 'accept', coalesce(v_accept, 'review'),
                                  'budget', v_budget, 'objectives', v_objectives);
    if v_after is distinct from v_before then
        perform spawn_mission_configure(p_mission, v_gate, v_accept, v_budget, v_objectives);
    end if;
    return jsonb_build_object('mission', p_mission, 'before', v_before, 'after', v_after);
end $$;

-- One setting of `spawn_mission_reconfigure`: `p_current` with
-- `p_change -> p_name` merged into it key by key. Absent from `p_change`:
-- unchanged. A JSON null: cleared. A key set to null: removed. Empty after
-- the merge: cleared (null).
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

-- The integrator assigns one of an objective mission's open objectives
-- (owner only). At most `objectives ->> 'workers'` (default 1) of the
-- mission's tasks are in flight at once (assigned until landed or
-- cancelled), and never two for one objective: both checked here, under the
-- append lock, so a second integrator or a stale read cannot oversubscribe.
-- The mission's resident, which must be approved, takes the task when it has
-- none open in the mission; otherwise a new per-task worker does (kind
-- ephemeral, agent `agent_worker_objective_<task>`), as `spawn_task_assign`
-- makes one: no approval, a fresh workspace from the source's main, stopped
-- by the dispatcher once its task lands or is cancelled.
drop function if exists spawn_objective_assign(bigint, integer, text, text);

drop function if exists spawn_objective_assign(bigint, integer, text, text, bigint);

-- An objective's task, assigned by the integrator (owner only). `p_continues`
-- names the overrun task whose work this one keeps (`task.over_budget`): the
-- record says so, and the task's workspace starts from that work
-- (`OBJECTIVE_FORK`). Returns the task's id.
-- Agent grading (docs/agent-grading.md), as `spawn_task_assign` takes it:
-- `p_model` (`default` or `cheap`), `p_difficulty` (1 to 3, `l2` by
-- default), `p_preset`, the graded preset the integrator routed the task to
-- (`spawn_core::grading::route_with_reprobe`), or null, and
-- `p_classification`, the difficulty classifier's decision on the
-- objective's own text. Checked as `spawn_task_assign` checks them. The
-- record names `model` when it is not `default`, `difficulty` and
-- `preset_id` when a preset is named or the difficulty is not the default,
-- the preset's `execution_profile` when it has one and `classification`
-- when there is one: called with the defaults (the five arguments the
-- scenarios give), the record is exactly what it was.
-- A continuation (`p_continues`) of a task routed through the catalog
-- keeps its grading, as a re-issue or reassign does: its difficulty, its
-- first preset (the one calibration counts it for) and its quality
-- rejections, on `p_preset` when the integrator names one, else on the
-- continued task's preset, with that preset's model and execution profile;
-- never the caller's difficulty, model or classification, which are a
-- fresh route's. The preset must still be routable and graded for the
-- continued task's rework difficulty (`TaskDifficulty::for_rework`, as
-- `spawn_task_reroute` steps it up): a named one that is not is refused;
-- when none is named and the continued task's own no longer is (disabled
-- or demoted since), the continuation is assigned as the caller's
-- arguments say, the old grading not carried. A continuation of a task
-- assigned without the catalog is as before.
create or replace function spawn_objective_assign(p_mission bigint, p_objective integer,
                                                  p_scenario text, p_brief text,
                                                  p_continues bigint default null,
                                                  p_model text default 'default',
                                                  p_difficulty integer default 2,
                                                  p_preset text default null,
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
    if p_classification is not null
       and (jsonb_typeof(p_classification) <> 'object'
            or spawn_grade_wire(p_classification -> 'difficulty') is null
            or jsonb_typeof(p_classification -> 'signals') is distinct from 'array') then
        raise exception 'a classification is an object naming its difficulty and signals, not %',
            p_classification;
    end if;
    if p_continues is not null then
        select * into v_old from mission_tasks where id = p_continues;
        -- The rule spawn_coord_handover_predecessor reads: a continuation
        -- continues a closed task of the same mission and the same (real)
        -- objective, not retired, that went over its budget.
        if not coalesce(p_objective is not null and v_old.id is not null
                        and v_old.mission_id = p_mission and v_old.objective is not null
                        and v_old.objective = p_objective and v_old.over_budget
                        and not spawn_coord_task_open(v_old.id)
                        and not exists (select 1 from mission_retired_objectives r
                                         where r.mission_id = p_mission
                                           and r.objective = p_objective), false) then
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
            raise exception 'preset % is %: only an active or demoted preset is routed',
                p_preset, v_preset.state;
        end if;
        if coalesce(v_preset.locked_grade, v_preset.calibrated_grade, 0) < p_difficulty then
            raise exception 'preset % is graded %, below the l% task it is assigned', p_preset,
                coalesce('l' || coalesce(v_preset.locked_grade, v_preset.calibrated_grade),
                         'nothing'),
                p_difficulty;
        end if;
        if v_preset.model_profile <> p_model then
            raise exception 'preset % runs on the % model profile, not %', p_preset,
                v_preset.model_profile, p_model;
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
                where mission_id = p_mission and objective = p_objective
                  and state not in ('landed', 'cancelled')) then
        raise exception 'objective % of mission % already has a task in flight',
            p_objective, p_mission;
    end if;
    select count(*) into v_open from mission_tasks
     where mission_id = p_mission and state not in ('landed', 'cancelled');
    if v_open >= v_workers then
        raise exception 'mission % already has % tasks in flight (its workers: %)',
            p_mission, v_open, v_workers;
    end if;
    v_id := nextval(pg_get_serial_sequence('mission_tasks', 'id'));
    -- A continuation of an overrun always starts on a per-task worker: its
    -- workspace is made from the overrun's work (OBJECTIVE_FORK), which a
    -- resident's own branch no longer holds (its cancel set the work aside).
    if p_continues is not null
       or exists (select 1 from mission_tasks
                   where mission_id = p_mission and agent_id = v_agent
                     and state not in ('landed', 'cancelled')) then
        v_kind := 'ephemeral';
        v_agent := format('agent_worker_objective_%s', v_id);
        v_session := format('session_worker_objective_%s', v_id);
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'task.assigned', 'id', v_id, 'mission_id', p_mission, 'kind', v_kind,
        'agent_id', v_agent, 'session_id', v_session, 'brief', p_brief,
        'created_by', 'spawn-integrate', 'objective', p_objective, 'scenario', p_scenario)
        || jsonb_strip_nulls(jsonb_build_object('continues', p_continues))
        || case when v_model <> 'default'
                then jsonb_build_object('model', v_model) else '{}'::jsonb end
        || case when v_preset_id is not null or v_difficulty <> 2
                then jsonb_strip_nulls(jsonb_build_object(
                         'difficulty', 'l' || v_difficulty,
                         'preset_id', v_preset_id,
                         'tier_role', case coalesce(
                             case when v_preset.preset_id is not null
                                       and v_preset.state in ('active', 'demoted')
                                  then coalesce(v_preset.locked_grade, v_preset.calibrated_grade) end,
                             v_difficulty)
                             when 1 then 'mechanical-offload'
                             when 2 then 'mainline'
                             when 3 then 'top-decision' end))
                else '{}'::jsonb end
        || case when v_carried
                then jsonb_strip_nulls(jsonb_build_object(
                         'first_preset_id', nullif(v_first, v_preset_id),
                         'quality_rejections', nullif(v_rejections, 0)))
                else '{}'::jsonb end
        || case when v_preset.execution_profile is not null
                then jsonb_build_object('execution_profile', v_preset.execution_profile)
                else '{}'::jsonb end
        || case when v_classification is not null
                then jsonb_build_object('classification', v_classification)
                else '{}'::jsonb end);
    return v_id;
end $$;

-- The one-time import of the retired RSI controller's attempts has run.
drop function if exists spawn_objective_import(bigint, integer, text, text, bigint);

-- The owner's resume (`spawn mission resume`, owner only). A paused
-- mission is unpaused, and only that: `mission.unpaused` {id, pause_event}
-- (a halt stays, for a second resume). A halted mission that is not paused
-- is resumed as before (`mission.resumed`). Anything else is refused and
-- records nothing.
create or replace function spawn_mission_resume(p_mission bigint)
returns void language plpgsql security definer as $$
declare
    v_pause bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only a human resumes a halted or paused mission' using errcode = '42501';
    end if;
    select pause_event into v_pause from mission_missions where id = p_mission;
    if v_pause is not null then
        perform spawn_control_record(jsonb_build_object(
            'type', 'mission.unpaused', 'id', p_mission, 'pause_event', v_pause));
        return;
    end if;
    if not exists (select 1 from mission_missions where id = p_mission and halted is not null) then
        raise exception 'mission % is neither halted nor paused', p_mission;
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'mission.resumed', 'id', p_mission));
end $$;

-- Repair signals for the integrator's bounded automatic recovery of an
-- abort-streak halt (PR self-heal 2026-12-05, production task #4): the
-- mission may auto-resume only when a repair landed AFTER the halt at
-- p_halt_at_ms — either a controller/main move (`source.moved` on the
-- mission's first source, e.g. new controller commit/deploy) or a node
-- recovery/new healthy schedulable node (`node.auto_undegraded` from the
-- self-heal poll, `node.enrolled` of a new/key-replaced node, or a manual
-- `node.undrained`). A plain unchanged healthy state is not a signal: the
-- backoff and the 10-minute cooldown/budget in the integrator are the
-- oscillation guards. Owner-only (the integrator's read).
create or replace function spawn_mission_auto_resume_signals(
    p_mission bigint, p_halt_at_ms bigint
) returns jsonb language plpgsql security definer as $$
declare
    v_source text;
    v_source_moved boolean := false;
    v_node_recovered boolean := false;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads mission auto-resume signals; % may not',
            session_user using errcode = '42501';
    end if;
    select sources ->> 0 into v_source from mission_missions where id = p_mission;
    if v_source is not null and p_halt_at_ms is not null then
        select exists (
            select 1 from spawn_events e
             where e.session_id = 'session_control'
               and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
               and e.kind -> 'detail' -> 'record' ->> 'source' = v_source
               and e.recorded_at_ms > p_halt_at_ms
        ) into v_source_moved;
    end if;
    select exists (
        select 1 from spawn_events e
         where e.session_id = 'session_control'
           and e.event_name = 'node.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type'
               in ('node.auto_undegraded', 'node.enrolled', 'node.undrained')
           and e.recorded_at_ms > p_halt_at_ms
    ) into v_node_recovered;
    return jsonb_build_object('source', v_source,
                              'source_moved', v_source_moved,
                              'node_recovered', v_node_recovered);
end $$;

-- The owner holds a mission (`spawn mission pause`, objective 099; a human
-- only: an agent's login is refused). Records `mission.paused` {id, reason}
-- and returns its event id. While it is paused no objective is assigned to
-- it (`spawn_objective_assign`), nothing is delivered to its workers and
-- its resident is stopped by the dispatcher; `spawn_mission_resume`
-- unpauses it. A mission that does not exist, is closed or is already
-- paused is refused and nothing is recorded. A halted mission may be
-- paused: its halt stays as it is.
create or replace function spawn_mission_pause(p_mission bigint, p_reason text)
returns bigint language plpgsql security definer as $$
declare
    v_state text;
    v_pause bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner (a human) pauses a mission; % may not', session_user
            using errcode = '42501';
    end if;
    if p_reason is not null and char_length(p_reason) > 500 then
        raise exception 'a pause''s reason is at most 500 characters' using errcode = '22023';
    end if;
    select state, pause_event into v_state, v_pause from mission_missions where id = p_mission;
    if not found then
        raise exception 'mission % does not exist', p_mission using errcode = 'P0002';
    end if;
    if v_state not in ('open', 'active') then
        raise exception 'mission % is closed (%): there is nothing to pause', p_mission, v_state
            using errcode = '55000';
    end if;
    if v_pause is not null then
        raise exception 'mission % is already paused (record %)', p_mission, v_pause
            using errcode = '55000';
    end if;
    return spawn_control_record(jsonb_build_object('type', 'mission.paused', 'id', p_mission,
                                                   'reason', nullif(p_reason, '')));
end $$;

-- A person's resume of a halted mission from the web page (`spawn serve`,
-- `POST /api/mission/<id>/resume`, objective 051): the `mission.resumed`
-- the owner's `spawn mission resume` records, folded alike, naming who
-- (`by`, the caller's principal: `human`), the halt it resumes (`halt`, the
-- `mission.halted` event the page showed) and its idempotency key (`key`).
-- Only the halt the mission is in now is resumed: a mission that is not
-- halted, or is halted on another halt (a page not refreshed since), is
-- refused with the reason (SQLSTATE 55000, which the page answers 409) and
-- nothing is recorded. A repeated key returns its first record, for the
-- same mission and halt only (another is refused, SQLSTATE 23505). No such
-- mission is SQLSTATE P0002 (404). Returns the record's event id. Only the
-- `spawn_human` login may call it, beside `spawn_human_input`,
-- `spawn_human_key`, `spawn_human_task` and `spawn_human_master_message`:
-- it resumes and does nothing else.
create or replace function spawn_human_resume(p_mission bigint, p_halt bigint, p_key text)
returns bigint language plpgsql security definer as $$
declare
    v_first record;
    v_halted text;
    v_halt bigint;
begin
    if spawn_principal() is distinct from 'human' then
        raise exception '% may not resume as a person (only the spawn_human login does)',
            session_user using errcode = '42501';
    end if;
    if coalesce(p_key, '') = '' or octet_length(p_key) > 256 or p_key ~ '[[:cntrl:]]' then
        raise exception 'a resume needs an idempotency key of 1 to 256 bytes, no control character'
            using errcode = '22023';
    end if;
    if p_mission is null or p_halt is null then
        raise exception 'a resume names its mission and the halt it resumes' using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- Serialize resumes for this mission under L2(p_mission).
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(p_mission));
    select e.id, e.kind -> 'detail' -> 'record' as r into v_first
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed'
       and e.kind -> 'detail' -> 'record' ->> 'by' = 'human'
       and e.kind -> 'detail' -> 'record' ->> 'key' = p_key
     order by e.id limit 1;
    if v_first.id is not null then
        if v_first.r ->> 'id' is distinct from p_mission::text
           or v_first.r ->> 'halt' is distinct from p_halt::text then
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
        raise exception 'mission % is not halted: there is nothing to resume', p_mission
            using errcode = '55000';
    end if;
    if v_halt is distinct from p_halt then
        raise exception 'mission % is halted on %, not on %: reload the page to see its halt',
            p_mission, coalesce(v_halt::text, 'an earlier halt'), p_halt using errcode = '55000';
    end if;
    return spawn_control_record(jsonb_build_object(
        'type', 'mission.resumed', 'id', p_mission, 'by', spawn_principal(), 'halt', p_halt,
        'key', p_key));
end $$;

do $$
begin
    execute format('alter function spawn_human_resume(bigint, bigint, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_human_resume(bigint, bigint, text) from public';
    execute format('grant execute on function spawn_human_resume(bigint, bigint, text) to %I',
                   spawn_login_role('spawn_human'));
end
$$;

-- The owner moved a source's main forward outside the gate (a deploy): the
-- missions whose baseline is `p_from` take `p_to` instead of halting. The
-- caller checks that `p_to` descends from `p_from`; returns how many missions
-- moved. A mission without a baseline yet, or halted, is left alone. The
-- move is recorded for every deploy, also when it moves no mission
-- (`missions` empty: the fold moves nothing then): a deploy is when a host
-- fault may have gone, and the dispatcher tries every spent delivery once
-- more after each `source.moved` record.
create or replace function spawn_source_moved(p_source text, p_from text, p_to text)
returns integer language plpgsql security definer as $$
declare
    v_count integer;
    v_missions jsonb;
    v_cleared jsonb;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner moves a source outside the gate' using errcode = '42501';
    end if;
    -- A halted mission keeps its baseline: the human who resumes it sees
    -- the source as it is, and the resume re-anchors it. One halt is not
    -- that: the integrator's `mission.halted` whose evidence is this very
    -- move (`cause` main_moved, this source, this from and to). The owner's
    -- record is the explanation the halt was waiting for, so the mission
    -- moves and the halt is cleared, as if the push had been recorded
    -- before the pass that saw it.
    select coalesce(jsonb_agg(m.id order by m.id) filter (where m.halted is null), '[]'::jsonb),
           coalesce(jsonb_agg(m.id order by m.id) filter (where m.halted is not null), '[]'::jsonb)
      into v_missions, v_cleared
      from mission_missions m
      left join lateral (
        select e.kind -> 'detail' -> 'record' as r
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.halted'
           and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text
         order by e.id desc limit 1) halt on true
     where m.sources ->> 0 = p_source
       -- Through the commit map (objective 173): a baseline or a halt
       -- recorded before a history rewrite names the commit it is now.
       and spawn_commit_now(m.baseline) = spawn_commit_now(p_from)
       and (m.halted is null
            or (halt.r ->> 'cause' = 'main_moved' and halt.r ->> 'source' = p_source
                and spawn_commit_now(halt.r ->> 'from') = spawn_commit_now(p_from)
                and spawn_commit_now(halt.r ->> 'to') = spawn_commit_now(p_to)));
    v_count := jsonb_array_length(v_missions) + jsonb_array_length(v_cleared);
    perform spawn_control_record(jsonb_build_object(
        'type', 'source.moved', 'source', p_source, 'from', p_from, 'to', p_to,
        'missions', (select coalesce(jsonb_agg(id order by id), '[]'::jsonb)
                       from jsonb_array_elements_text(v_missions || v_cleared) m(id)),
        'clear', v_cleared));
    return v_count;
end $$;

-- The owner asks for `p_commit` on a mission source's main (`spawn mission
-- push`, owner only): the commit already waits in the source at `p_ref`
-- (`refs/spawn-owner/<commit>`), and the integrator applies the request
-- between its own steps, under the landing hold, and records its outcome
-- (`source.moved` naming it, or `source.push_refused`). Nothing else moves:
-- no branch, no baseline, no gate. Returns the request's event id. The
-- source is one a gate lands on: a directory on this host with a mission.
-- `p_gated`: the integrator judges the landing with the source's gate
-- first, as a judging of its own between the source's gates; `p_urgent`: it
-- goes first and stops the judging in flight on the source
-- (design-owner-push-between-gates.md); `p_reason`: the owner's words, on
-- the record. Each is on the record only when given.
drop function if exists spawn_source_push_request(text, text, text);
create or replace function spawn_source_push_request(p_source text, p_commit text, p_ref text,
                                                     p_gated boolean default false,
                                                     p_urgent boolean default false,
                                                     p_reason text default null)
returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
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
    return spawn_control_record(jsonb_build_object(
        'type', 'source.push_requested', 'source', p_source, 'commit', p_commit,
        'ref', p_ref, 'by', 'human')
        || case when coalesce(p_gated, false) then jsonb_build_object('gated', true)
                else '{}'::jsonb end
        || case when coalesce(p_urgent, false) then jsonb_build_object('urgent', true)
                else '{}'::jsonb end
        || case when coalesce(p_reason, '') <> '' then jsonb_build_object('reason', p_reason)
                else '{}'::jsonb end);
end $$;

-- The integrator's hold on an owner's landing (owner only): the landing
-- hold's lock (spawn_landing_hold), so no task landing's push and its
-- record are ever split by an owner landing, and dropping a mission waits
-- for it. Released by spawn_landing_release.
create or replace function spawn_source_push_hold()
returns void language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not land work', session_user using errcode = '42501';
    end if;
    perform pg_advisory_lock(1399957337);
end $$;

-- The integrator's records (`spawn integrate`, owner only): gate verdicts,
-- landings, aborts over budget, halts, the landings an owner's hold keeps
-- waiting (`task.held`), the holds past their bound (`source.hold_expired`),
-- and the outcomes of the owner's landing requests (`source.moved` naming its
-- `request`, `source.push_refused`). Returns the record's event id; null for
-- a `task.held` already recorded for the task and hold (it records nothing).
create or replace function spawn_integrator_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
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
    -- The mission lock of the record's mission: a task's records name the
    -- task by `id`, a halt and an `objective.solved` the mission. The id is
    -- read as the writer's lookups and the fold read it (spawn_record_id).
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
                         'task.held', 'task.cancelled', 'task.shadow_gated', 'task.released') then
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
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record landings', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' is null
       or p_record ->> 'type' not in ('task.gated', 'task.landed', 'task.aborted', 'mission.halted',
                                      'task.held', 'source.hold_expired', 'task.cancelled',
                                      'source.moved', 'source.push_refused',
                                      'source.push_no_verdict',
                                      'task.over_budget', 'objective.solved',
                                      'source.main_red', 'source.main_probe',
                                      'source.main_green', 'task.shadow_gated',
                                      'integrator.draining', 'integrator.drained',
                                      'integrator.drain_expired', 'task.released',
                                      'integrator.started', 'mission.resumed') then
        raise exception 'the integrator does not record %', p_record ->> 'type';
    end if;
    -- The integrator may record `mission.resumed` ONLY as the bounded
    -- automatic recovery of an abort-streak halt (`by = 'auto-recovery'`,
    -- PR self-heal): a human/owner resume goes through spawn_mission_resume
    -- or spawn_human_resume, and the mission must still be halted (a human
    -- resume racing the pass wins; the auto record is then refused).
    if p_record ->> 'type' = 'mission.resumed' then
        if coalesce(p_record ->> 'by', '') <> 'auto-recovery'
           or jsonb_typeof(p_record -> 'id') is distinct from 'number'
           or not exists (select 1 from mission_missions
                           where id = (p_record ->> 'id')::bigint and halted is not null) then
            raise exception 'the integrator records mission.resumed only as by=auto-recovery for a halted mission: %',
                p_record using errcode = '22023';
        end if;
    end if;
    -- A release of a task the load-sensitive bound parked: by a person or
    -- the integrator (owner only, as every record here), naming who and
    -- why, of a task that is parked: a task that is not is refused, never
    -- a silent no-op.
    if p_record ->> 'type' = 'task.released'
       and (jsonb_typeof(p_record -> 'id') is distinct from 'number'
            or coalesce(p_record ->> 'by', '') = ''
            or coalesce(p_record ->> 'reason', '') = ''
            or not exists (select 1 from mission_tasks
                            where id = (p_record ->> 'id')::bigint
                              and gate_parked_pushed is not null)) then
        raise exception 'task.released names a parked task, its by and its reason: %',
            p_record using errcode = '22023';
    end if;
    -- A shadow verdict (the shadow track, retired in ADR-008 Purge-2A): a
    -- gate runner judged a copy of what the primary judged, on the inputs it
    -- names. It is
    -- beside the verdict, never part of it: whatever the task's state now
    -- (it has usually landed), it moves nothing. It names its task, its
    -- runner, its inputs and the fields unlike the primary's, and compares
    -- the two verdicts (`agrees`) only on equal inputs.
    if p_record ->> 'type' = 'task.shadow_gated' then
        if jsonb_typeof(p_record -> 'id') is distinct from 'number'
           or not exists (select 1 from mission_tasks where id = (p_record ->> 'id')::bigint)
           or coalesce(p_record ->> 'runner', '') = ''
           or jsonb_typeof(p_record -> 'inputs') is distinct from 'object'
           or jsonb_typeof(p_record -> 'unequal') is distinct from 'array'
           or coalesce(jsonb_typeof(p_record -> 'agrees'), 'absent') not in ('boolean', 'null')
           or (jsonb_typeof(p_record -> 'agrees') = 'boolean'
               and jsonb_array_length(p_record -> 'unequal') > 0) then
            raise exception 'a task.shadow_gated names its task, runner, inputs and unequal, and agrees only on equal inputs: %',
                            p_record;
        end if;
        return spawn_control_record(p_record);
    end if;
    -- Who an integrator start that took the lock is (objective 234): its
    -- process, parent, ancestors, working directory, cgroup, gate, root and
    -- once, so a stray is named from the store. Each field's shape is
    -- checked alone, never its value; what /proc could not say is null.
    if p_record ->> 'type' = 'integrator.started' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'pid', 'ppid', 'parent_comm', 'ancestors', 'cwd',
                                    'cgroup', 'gate', 'gate_from_env', 'root', 'once')) then
            raise exception 'an integrator.started has type, pid, ppid, parent_comm, ancestors, cwd, cgroup, gate, gate_from_env, root and once, and nothing else: %',
                p_record using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'pid') is distinct from 'number'
           or (p_record ->> 'pid')::numeric < 1 then
            raise exception 'an integrator.started''s pid is a number from 1: %', p_record -> 'pid'
                using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'ppid') is distinct from 'number'
           or (p_record ->> 'ppid')::numeric < 0 then
            raise exception 'an integrator.started''s ppid is a number from 0: %', p_record -> 'ppid'
                using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['gate', 'root']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'string'
                       or p_record ->> f = '') then
            raise exception 'an integrator.started''s gate and root are non-empty strings: %',
                p_record using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['gate_from_env', 'once']) f
                    where jsonb_typeof(p_record -> f) is distinct from 'boolean') then
            raise exception 'an integrator.started''s gate_from_env and once are booleans: %',
                p_record using errcode = '22023';
        end if;
        if exists (select 1 from unnest(array['parent_comm', 'cwd', 'cgroup']) f
                    where coalesce(jsonb_typeof(p_record -> f), 'absent') not in ('string', 'null')) then
            raise exception 'an integrator.started''s parent_comm, cwd and cgroup are strings or null: %',
                p_record using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'ancestors') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'ancestors') a
                       where jsonb_typeof(a) is distinct from 'object'
                          or jsonb_typeof(a -> 'pid') is distinct from 'number'
                          or jsonb_typeof(a -> 'comm') is distinct from 'string') then
            raise exception 'an integrator.started''s ancestors are [{pid, comm}]: %',
                p_record -> 'ancestors' using errcode = '22023';
        end if;
        return spawn_control_record(p_record);
    end if;
    -- The integrator's own drain (`spawn integrate --drain`, SIGUSR1): its
    -- start names the tasks whose gates run and its bound; its end, drained
    -- (every gate recorded and landed) or expired at the bound (naming the
    -- tasks whose gates it stopped, which record nothing). Folded into no
    -- table: the dispatcher tells the supervisor of an expired drain.
    if p_record ->> 'type' like 'integrator.%' then
        if jsonb_typeof(p_record -> 'bound_s') is distinct from 'number'
           or (p_record ->> 'bound_s')::numeric not between 1 and 86400
           or (p_record ->> 'type' <> 'integrator.drained'
               and (jsonb_typeof(p_record -> 'gates') is distinct from 'array'
                    or exists (select 1 from jsonb_array_elements(p_record -> 'gates') g
                                where jsonb_typeof(g) is distinct from 'number'))) then
            raise exception 'an % names its bound_s (1 to 86400) and, but drained, its gates (task numbers): %',
                            p_record ->> 'type', p_record;
        end if;
        return spawn_control_record(p_record);
    end if;
    -- A judging's outcome names its judging (gate v2, design-gate-survives-
    -- restart.md D4): the id of the directory its gate writes into. A gate
    -- may outlive the integrator that started it, and a later one reaps it;
    -- a reap after a crash between record and cleanup may decide anew, and
    -- differently (the host-fault cap counts the judging's own host fault,
    -- main may have moved, a deploy may read the gate's exit otherwise). So
    -- the first outcome stands, and is returned to any later one before any
    -- other check, nothing more recorded:
    -- - one verdict (`task.gated`) per judging, whatever the verdict; the one
    --   second is the `stale` of a landing that found main moved after the
    --   judging's `accepted` (the `task.aborted` the done-mission rule below
    --   makes of a `stale` is that `stale`);
    -- - one `task.landed`;
    -- - one owner's outcome, `source.moved` or `source.push_refused`;
    -- - one owner's `source.push_no_verdict` (no outcome: the request stays
    --   pending), and none after that judging's outcome.
    -- A judging is about one task or one owner's request: an outcome naming
    -- another under a judging already recorded is refused, never swallowed.
    if p_record ? 'judging' then
        if p_record ->> 'type' not in ('task.gated', 'task.landed', 'source.moved',
                                       'source.push_refused', 'source.push_no_verdict')
           or jsonb_typeof(p_record -> 'judging') is distinct from 'string'
           or p_record ->> 'judging' !~ '^[0-9a-f]{16,64}$' then
            raise exception 'a judging names a gate''s outcome by 16 to 64 hex digits: %', p_record;
        end if;
        v_subject := case when p_record ->> 'type' like 'source.%'
                          then 'request ' || coalesce(p_record ->> 'request', '?')
                          else 'task ' || coalesce(p_record ->> 'id', '?') end;
        select r.subject into v_other
          from spawn_events e
         cross join lateral (
             select case when e.kind #>> '{detail,record,type}' like 'source.%'
                         then 'request ' || coalesce(e.kind #>> '{detail,record,request}', '?')
                         else 'task ' || coalesce(e.kind #>> '{detail,record,id}', '?') end
                    as subject) r
         where e.session_id = 'session_control'
           and e.kind #>> '{detail,record,judging}' = p_record ->> 'judging'
           and r.subject <> v_subject
         order by e.id
         limit 1;
        if v_other is not null then
            raise exception 'judging % is about % already, not %: %', p_record ->> 'judging',
                            v_other, v_subject, p_record;
        end if;
        select e.id into v_recorded
          from spawn_events e
         where e.session_id = 'session_control'
           and e.kind #>> '{detail,record,judging}' = p_record ->> 'judging'
           and case p_record ->> 'type'
               when 'task.gated' then
                   e.kind #>> '{detail,record,type}' in ('task.gated', 'task.aborted')
                   and (p_record ->> 'verdict' is distinct from 'stale'
                        or e.kind #>> '{detail,record,verdict}' is distinct from 'accepted')
               when 'task.landed' then e.kind #>> '{detail,record,type}' = 'task.landed'
               when 'source.push_no_verdict' then
                   e.kind #>> '{detail,record,type}'
                       in ('source.moved', 'source.push_refused', 'source.push_no_verdict')
               else e.kind #>> '{detail,record,type}' in ('source.moved', 'source.push_refused')
               end
         order by coalesce(e.kind #>> '{detail,record,verdict}', '')
                      = coalesce(p_record ->> 'verdict', '') desc,
                  e.id
         limit 1;
        if v_recorded is not null then
            return v_recorded;
        end if;
    end if;
    -- Main of a source red on a check (docs/fleet-architecture.md §10.3,
    -- "Main is red"): a red names its source, main, check and the shared
    -- failures, and says whether it is the first episode for that
    -- `(source, scenario)` identity (`alert`, the store's: the owner is
    -- told once per red episode); a probe is due only an interval after the
    -- last red or probe on that main (`probe_ms`), so two missions on one
    -- source never probe at once; a green names the check that was red, and
    -- carries the red's `since_ms`.
    if p_record ->> 'type' = 'source.main_red' then
        if coalesce(p_record ->> 'source', '') = '' or coalesce(p_record ->> 'main', '') = ''
           or coalesce(p_record ->> 'scenario', '') !~ '^check-[^/[:space:]]+\.sh$'
           or jsonb_typeof(p_record -> 'failures') is distinct from 'array'
           or jsonb_array_length(p_record -> 'failures') = 0
           or jsonb_typeof(p_record -> 'task') is distinct from 'number' then
            raise exception 'a source.main_red names its source, main, check, failures and task: %',
                            p_record;
        end if;
        p_record := p_record || jsonb_build_object('alert', not exists (
            select 1 from mission_source_reds r
             where r.source = p_record ->> 'source'
               and r.scenario = p_record ->> 'scenario'));
    end if;
    if p_record ->> 'type' = 'source.main_probe' then
        if jsonb_typeof(p_record -> 'probe_ms') is distinct from 'number'
           or (p_record ->> 'probe_ms')::numeric < 1
           or jsonb_typeof(p_record -> 'task') is distinct from 'number' then
            raise exception 'a source.main_probe names its task and probe_ms: %', p_record;
        end if;
        -- Source-level due guard over the source's red episodes on the probed
        -- main (commit-mapped, objective 177): the interval runs from the
        -- latest red record across those scenarios or the latest source
        -- probe, and the candidate ledger is the source probe row. A fresh
        -- candidate SHA is due immediately (issue #373). The probe row may
        -- not exist yet (the first probe), hence the LEFT JOIN.
        if not exists (
            with reds as (
                select max(r.red_ms) as last_red_ms
                  from mission_source_reds r
                 where r.source = p_record ->> 'source'
                   -- Both through the commit map (objective 177): a red main
                   -- recorded before a history rewrite is its new commit.
                   and coalesce(spawn_commit_now(r.main), r.main)
                       = coalesce(spawn_commit_now(p_record ->> 'main'), p_record ->> 'main')
            ), probe_ledger as (
                select probed_ms, probed_candidates
                  from mission_source_red_probes
                 where source = p_record ->> 'source'
            )
            select 1
              from reds
              left join probe_ledger on true
             where reds.last_red_ms is not null
               and (spawn_now_ms()
                        - greatest(reds.last_red_ms,
                                   coalesce(probe_ledger.probed_ms, reds.last_red_ms))
                       >= (p_record ->> 'probe_ms')::numeric
                    -- Issue #373: a candidate SHA this source's probe ledger
                    -- has never recorded is due immediately, whatever the
                    -- interval; the fold appends it, so the same SHA's next
                    -- probe is back on the interval.
                    or (coalesce(p_record ->> 'candidate', '') <> ''
                        -- Parenthesize the `?` operand: the generic `?`
                        -- operator and `->>` share left-associative
                        -- precedence, so without parens this parses as
                        -- (ledger ? p_record) ->> 'candidate'.
                        and not coalesce(probe_ledger.probed_candidates, '[]'::jsonb)
                                ? (p_record ->> 'candidate')))) then
            raise exception 'no probe of % is due', p_record ->> 'source';
        end if;
    end if;
    if p_record ->> 'type' = 'source.main_green' then
        if not exists (select 1 from mission_source_reds r
                        where r.source = p_record ->> 'source'
                          and r.scenario = p_record ->> 'scenario') then
            raise exception '% is not red on %', p_record ->> 'source', p_record ->> 'scenario';
        end if;
        p_record := p_record || (select jsonb_build_object('since_ms', r.since_ms, 'red_main', r.main)
                                   from mission_source_reds r
                                  where r.source = p_record ->> 'source'
                                    and r.scenario = p_record ->> 'scenario');
    end if;
    -- The integrator cancels one kind of task: an objective's task in flight
    -- whose objective ran out of attempts, which yields its slot
    -- (spawn-cli objectives.rs). The cancel's fold sets its work aside and
    -- counts toward no halt.
    if p_record ->> 'type' = 'task.cancelled' then
        -- In flight: for a yield, a task being worked again (not one whose
        -- gate runs now); for an objective solved on the base, the task
        -- whose gate just said so, `reported` too.
        if not exists (
            select 1 from mission_tasks
             where id = (p_record ->> 'id')::bigint and objective is not null
               and (state in ('assigned', 'delivered', 'revise')
                    or (state = 'reported' and p_record ->> 'yielded' is distinct from 'true'
                        and jsonb_typeof(p_record -> 'solved') = 'number'))) then
            raise exception 'the integrator cancels only an objective''s task in flight, not task %',
                            p_record ->> 'id';
        end if;
        -- Two kinds: the yield of a slot (out of attempts), and an
        -- objective already solved on the base (its scenario passes at the
        -- base commit), which ends the task and counts nothing against it.
        if p_record ->> 'yielded' is distinct from 'true' then
            if jsonb_typeof(p_record -> 'solved') is distinct from 'number' or not exists (
                select 1 from spawn_events e
                 where e.id = (p_record ->> 'solved')::bigint
                   and e.session_id = 'session_control'
                   and e.event_name = 'control.recorded'
                   and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
                   and e.kind -> 'detail' -> 'record' ->> 'task' = p_record ->> 'id') then
                raise exception 'the integrator cancels task % only as a yield or as an objective solved on the base',
                                p_record ->> 'id';
            end if;
        end if;
        p_record := p_record || jsonb_build_object('by', 'spawn-integrate');
    end if;
    -- A halt that says what moved it names the source and both commits, so
    -- `spawn mission moved` can tell this halt from any other and clear it
    -- when the owner records that very move (spawn_source_moved).
    if p_record ->> 'type' = 'mission.halted' and p_record ? 'cause' then
        if p_record ->> 'cause' is distinct from 'main_moved'
           or coalesce(p_record ->> 'source', '') = ''
           or coalesce(p_record ->> 'from', '') = ''
           or coalesce(p_record ->> 'to', '') = '' then
            raise exception 'a halt on a moved main names cause main_moved, the source and both commits: %',
                            p_record;
        end if;
    end if;
    -- An objective solved on the base: its scenario passes at the base
    -- commit, so the work could not change anything and the objective needs
    -- no task. Names the mission, the objective, the task it ends, the
    -- scenario, the base commit and the gate's log.
    if p_record ->> 'type' = 'objective.solved' then
        if coalesce(p_record ->> 'objective', '') !~ '^[0-9]{1,6}$'
           or coalesce(p_record ->> 'scenario', '') = ''
           or coalesce(p_record ->> 'base', '') = '' then
            raise exception 'an objective.solved names its objective, scenario and base: %',
                            p_record;
        end if;
    end if;
    -- An overrun names what it measured: its reason, its tool calls and the
    -- budget it ran past (the mission's, as it was). Its branch, commit and
    -- diff stat say what work the objective's next task continues.
    if p_record ->> 'type' = 'task.over_budget'
       and (coalesce(p_record ->> 'reason', '') = ''
            or jsonb_typeof(p_record -> 'tool_calls') is distinct from 'number'
            or jsonb_typeof(p_record -> 'budget') is distinct from 'object') then
        raise exception 'a task.over_budget names its reason, tool_calls and budget: %', p_record;
    end if;
    -- The outcome of an owner's landing names its request: a
    -- `source.push_requested` that has no outcome yet, so every request has
    -- at most one. A move names the request's source, where main went from
    -- and to, and is the owner's (`by`); the missions it moves are those on
    -- the source whose baseline was its `from` and that are not halted, as
    -- spawn_source_moved names them (`missions`), and those with no
    -- baseline yet, not halted (`without_baseline`).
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
               and o.kind -> 'detail' -> 'record' ->> 'type'
                   in ('source.push_requested', 'source.push_refused', 'source.moved')
               and o.kind -> 'detail' -> 'record' ->> 'request' = p_record ->> 'request') then
            raise exception 'the owner landing request % has its outcome already',
                            p_record ->> 'request';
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
                   and spawn_commit_now(m.baseline) = spawn_commit_now(p_record ->> 'from')
                   and m.halted is null),
                -- No baseline yet: a gate of theirs judging against the old
                -- main would make it their first one, and halt them at the
                -- next pass. They take the new main instead.
                'without_baseline', (
                select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
                  from mission_missions m
                 where m.sources ->> 0 = p_record ->> 'source'
                   and m.baseline is null and m.halted is null));
        else
            if coalesce(p_record ->> 'reason', '') = '' then
                raise exception 'a source.push_refused names its reason: %', p_record;
            end if;
            p_record := p_record || jsonb_build_object('source', v_request ->> 'source',
                                                       'commit', v_request ->> 'commit');
        end if;
        return spawn_control_record(p_record);
    end if;
    -- A hold past its bound ends by this record alone, and only the active
    -- hold of its source, once the database's clock has reached its
    -- `expires_ms`: a release or a renewal recorded first wins. The store
    -- names the bound and the tasks waiting behind it, oldest first.
    if p_record ->> 'type' = 'source.hold_expired' then
        select * into v_hold from mission_source_holds where source = p_record ->> 'source';
        if v_hold.hold is null or v_hold.hold::text is distinct from p_record ->> 'hold' then
            raise exception 'hold % is not the active hold of %', p_record ->> 'hold',
                            p_record ->> 'source';
        end if;
        if spawn_now_ms() < v_hold.expires_ms then
            raise exception 'hold % on % expires at %, not before', v_hold.hold, v_hold.source,
                            v_hold.expires_ms;
        end if;
        return spawn_control_record(p_record || jsonb_build_object(
            'expires_ms', v_hold.expires_ms,
            'waiting', (select coalesce(jsonb_agg(k.id order by k.id), '[]'::jsonb)
                          from mission_tasks k
                         where k.state = 'landing' and k.held_by = v_hold.hold)));
    end if;
    if p_record ->> 'type' = 'task.gated'
       and p_record ->> 'verdict' not in ('accepted', 'rejected', 'conflict', 'incompatible',
                                          'aborted', 'stale', 'no_room', 'host_fault') then
        raise exception 'unknown gate verdict %', p_record ->> 'verdict';
    end if;
    -- A verdict says what it is about (objective 035): `code` for one on the
    -- work, `infrastructure` for one the host could not judge, `superseded`
    -- for `stale`. A record from before this change names none; one that
    -- names a class names its verdict's, never another.
    if p_record ->> 'type' = 'task.gated' and p_record ? 'class'
       and p_record ->> 'class' is distinct from (
           case when p_record ->> 'verdict' in ('accepted', 'rejected', 'conflict', 'incompatible')
                     then 'code'
                when p_record ->> 'verdict' in ('aborted', 'host_fault', 'no_room')
                     then 'infrastructure'
                when p_record ->> 'verdict' = 'stale' then 'superseded' end) then
        raise exception 'a % verdict is not of class %', p_record ->> 'verdict',
                        p_record ->> 'class';
    end if;
    -- A host fault names its evidence (§14): the failures the gate printed,
    -- each the host's, and, when the test database's log decided it, the
    -- crash lines stamped inside the gate's window (`failures`,
    -- `server_log`); the base's own disagreement (objective 033's
    -- `base_disagrees`, with its scenario, both exits and its run); or the
    -- gate's own fact (`gate`: a scenario's harness error on the base, or a
    -- check failing on the candidate and the base, naming the scenario and
    -- where); a sandbox that never started its command
    -- (`sandbox_never_started`: on `sandbox`, runs `never started`, what was
    -- to run, which may hold spaces, and the tree: `candidate`, `base` or
    -- `gate`); the gate's own test server that did not start
    -- (`test_server_never_started`: on `test server`, runs `never started`,
    -- scenario `test server`, and which start as its tree: `gate` or
    -- `candidate`); a validator's defect (`validator_defect`: on `candidate
    -- and base`, a scenario, and `validator_defects` naming at least one
    -- script, `<name>.sh`: a regression failing on the candidate and on the
    -- base, run again now, gate.sh's "Three classes of a failing
    -- regression"); a gate whose runner ended without its status
    -- (`abandoned`: on `runner`, runs `no status`; gate v2 step 2, D6); and
    -- its backoff.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'host_fault'
       and (coalesce(p_record ->> 'evidence', '') not in ('failures', 'server_log',
                                                          'base_disagrees', 'gate',
                                                          'cannot_judge',
                                                          'sandbox_never_started', 'main_red',
                                                          'test_server_never_started',
                                                          'validator_defect', 'abandoned',
                                                          'load_sensitive',
                                                          'load_sensitive_parked')
            or jsonb_typeof(p_record -> 'backoff_ms') is distinct from 'number'
            or (p_record ->> 'evidence' in ('failures', 'server_log')
                and (case when jsonb_typeof(p_record -> 'failures') = 'array'
                          then jsonb_array_length(p_record -> 'failures') else 0 end = 0
                     or (p_record ->> 'evidence' = 'server_log'
                         and case when jsonb_typeof(p_record -> 'crash') = 'array'
                                  then jsonb_array_length(p_record -> 'crash') else 0 end = 0)))
            or (p_record ->> 'evidence' = 'base_disagrees'
                and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or jsonb_typeof(p_record -> 'exits') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'exits') <> 2
                     or p_record -> 'exits' ->> 0 is distinct from '1'
                     or p_record -> 'exits' ->> 1 is distinct from '0'
                     or jsonb_typeof(p_record -> 'base_disagrees') is distinct from 'number'
                     or jsonb_typeof(p_record -> 'alert') is distinct from 'boolean'
                     or p_record ->> 'escalate' is distinct from 'false'
                     or (p_record ? 'setup_s'
                         and jsonb_typeof(p_record -> 'setup_s') is distinct from 'number')))
            or (p_record ->> 'evidence' = 'gate'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or coalesce(p_record -> 'fact' ->> 'on', '') not in ('base', 'candidate and base')))
            or (p_record ->> 'evidence' = 'validator_defect'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or p_record -> 'fact' ->> 'on' is distinct from 'candidate and base'
                     or jsonb_typeof(p_record -> 'validator_defects') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'validator_defects') = 0
                     or exists (select 1
                                  from jsonb_array_elements(p_record -> 'validator_defects') d
                                 where jsonb_typeof(d) <> 'string'
                                    or d #>> '{}' !~ '^[^/[:space:]]+\.sh$')))
            or (p_record ->> 'evidence' = 'cannot_judge'
                and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or jsonb_typeof(p_record -> 'escalate') is distinct from 'boolean'))
            -- A regression gate.sh found load-sensitive (like for like), and
            -- the bound's second one for the same pushed commit (parked):
            -- the commit, and the scenarios named (`sensitive`, not the gate's
            -- `scenarios` count), each a `<name>.sh`.
            or (p_record ->> 'evidence' in ('load_sensitive', 'load_sensitive_parked')
                and (coalesce(p_record ->> 'scenario', '') !~ '^[^[:space:]|]+$'
                     or coalesce(p_record ->> 'pushed', '') !~ '^[0-9a-f]{7,64}$'
                     or jsonb_typeof(p_record -> 'escalate') is distinct from 'boolean'
                     or jsonb_typeof(p_record -> 'sensitive') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'sensitive') = 0
                     or exists (select 1
                                  from jsonb_array_elements(p_record -> 'sensitive') d
                                 where jsonb_typeof(d) <> 'string'
                                    or d #>> '{}' !~ '^[^/[:space:]]+\.sh$')
                     or (p_record ->> 'evidence' = 'load_sensitive_parked'
                         and (p_record ->> 'parked' is distinct from 'true'
                              or p_record ->> 'escalate' is distinct from 'true'))))
            or (p_record ->> 'evidence' = 'sandbox_never_started'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') = ''
                     or p_record -> 'fact' ->> 'on' is distinct from 'sandbox'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'never started'
                     or coalesce(p_record -> 'fact' ->> 'tree', '') not in
                        ('candidate', 'base', 'gate')))
            or (p_record ->> 'evidence' = 'test_server_never_started'
                and (p_record -> 'fact' ->> 'scenario' is distinct from 'test server'
                     or p_record -> 'fact' ->> 'on' is distinct from 'test server'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'never started'
                     or coalesce(p_record -> 'fact' ->> 'tree', '') not in ('gate', 'candidate')))
            or (p_record ->> 'evidence' = 'abandoned'
                and (p_record -> 'fact' ->> 'on' is distinct from 'runner'
                     or p_record -> 'fact' ->> 'runs' is distinct from 'no status'))
            or (p_record ->> 'evidence' = 'main_red'
                and (coalesce(p_record -> 'fact' ->> 'scenario', '') !~ '^check-[^/[:space:]]+\.sh$'
                     or p_record -> 'fact' ->> 'on' is distinct from 'main'
                     or jsonb_typeof(p_record -> 'fact' -> 'failures') is distinct from 'array'
                     or jsonb_array_length(p_record -> 'fact' -> 'failures') = 0))) then
        raise exception 'a host_fault verdict names its evidence, its facts and backoff_ms: %',
                        p_record;
    end if;
    -- No room to judge names what it measured: the check that fell short
    -- (`disk`, `memory` or `database`), its `measured` and its `threshold`
    -- (the integrator's checks before a gate, docs/fleet-architecture.md
    -- §10.3); a disk one, or one that names no check (the gate's own fact,
    -- and records from before the checks), the free space and the directory.
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'no_room'
       and ((p_record ? 'check'
             and (coalesce(p_record ->> 'check', '') not in ('disk', 'memory', 'database')
                  or coalesce(p_record ->> 'measured', '') = ''
                  or coalesce(p_record ->> 'threshold', '') = ''))
            or (coalesce(p_record ->> 'check', 'disk') = 'disk'
                and (jsonb_typeof(p_record -> 'free_kb') is distinct from 'number'
                     or p_record ->> 'tmpdir' is null))) then
        raise exception 'a no_room verdict names its check, measured and threshold, and a disk one free_kb and tmpdir: %',
                        p_record;
    end if;
    -- The gate runs for minutes: the task may have been closed meanwhile.
    -- A verdict only moves work that is still waiting for it.
    if p_record ->> 'type' like 'task.%' and not exists (
        select 1 from mission_tasks
         where id = (p_record ->> 'id')::bigint
           and state = any (case p_record ->> 'type'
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
    -- A delivered task whose node's return is being published (AR-5C,
    -- spawn_remote_return_locks) is not closed under it (55000): its head
    -- would land on the branch of a task cancelled or aborted meanwhile.
    if v_rec_type in ('task.cancelled', 'task.aborted', 'task.over_budget')
       and exists (select 1 from spawn_remote_return_locks where task_id = v_rec_id) then
        raise exception 'task % is publishing a completed remote return; retry once publication settles',
            v_rec_id using errcode = '55000';
    end if;
    -- A landing that waits behind the active hold of its mission's source
    -- (the integrator read it under the landing lock and pushed nothing),
    -- recorded once per task and hold: a second records nothing.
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
    -- A verdict names the revision of the report it judged (the task's
    -- `revisions` when the gate began). The gate runs for minutes: one on a
    -- revision the task has left would land, or send back, work it never
    -- judged.
    if p_record ->> 'type' = 'task.gated' and not exists (
        select 1 from mission_tasks
         where id = (p_record ->> 'id')::bigint
           and revisions::text = p_record ->> 'revision') then
        raise exception 'task % is not at the revision the verdict judged (%)',
                        p_record ->> 'id', coalesce(p_record ->> 'revision', 'none named');
    end if;
    -- A gate accepts only a task of a mission with a gate: `landing` waits
    -- for the gate's landing, which never comes once the gate is gone. A
    -- judging begun before the owner removed it ends here, the task still
    -- `reported` for a person to review (or cancel).
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'accepted'
       and not exists (
        select 1 from mission_tasks k join mission_missions m on m.id = k.mission_id
         where k.id = (p_record ->> 'id')::bigint and m.gate is not null) then
        raise exception 'task % is of a mission with no gate: no gate''s acceptance lands it',
                        p_record ->> 'id';
    end if;
    if p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'accepted'
       and exists (
        select 1 from coord_contracts cc where cc.task = (p_record ->> 'id')::bigint) then
        if coalesce(trim(p_record ->> 'verifier'), '') = ''
           or coalesce(trim(p_record ->> 'verifier_digest'), '') = ''
           or coalesce(trim(p_record ->> 'handoff_digest'), '') = ''
           or coalesce(trim(p_record ->> 'handoff_commit'), '') = ''
           or coalesce(trim(p_record ->> 'attestation_signature'), '') = '' then
            raise exception 'contracted task % cannot accept gate verdict without verifier, verifier_digest, handoff_digest, handoff_commit, and attestation_signature',
                            p_record ->> 'id';
        end if;
    end if;
    -- A landing moves the baseline of the other missions on its source
    -- whose baseline was its `from` (they saw the same main), never a halted
    -- one's: the record names them, as `source.moved` does.
    if p_record ->> 'type' = 'task.landed' then
        p_record := p_record || jsonb_build_object('missions', (
            select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb)
              from mission_missions m
              join mission_missions own on m.sources ->> 0 = own.sources ->> 0 and m.id <> own.id
              join mission_tasks k on k.mission_id = own.id
             where k.id = (p_record ->> 'id')::bigint
               and spawn_commit_now(m.baseline) = spawn_commit_now(p_record ->> 'from')
               and m.halted is null));
    end if;
    -- A done mission's work still lands, but nothing new comes for it: a
    -- landing that keeps going stale (its worker never pushes again, main
    -- moved past its base) would be judged again on every pass, forever.
    -- The third stale verdict since the mission closed aborts it instead.
    select k.mission_id into v_mission
      from mission_tasks k join mission_missions m on m.id = k.mission_id
     where k.id = (p_record ->> 'id')::bigint and m.state = 'done'
       and p_record ->> 'type' = 'task.gated' and p_record ->> 'verdict' = 'stale';
    if v_mission is not null then
        select count(*) into v_stale
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and x.r ->> 'id' = p_record ->> 'id' and x.r ->> 'type' = 'task.gated'
           and x.r ->> 'verdict' = 'stale'
           and e.session_seq > (
               select max(c.session_seq) from spawn_events c
                where c.session_id = 'session_control' and c.event_name = 'control.recorded'
                  and c.kind -> 'detail' -> 'record' ->> 'id' = v_mission::text
                  and c.kind -> 'detail' -> 'record' ->> 'type' = 'mission.closed');
        if v_stale >= 2 then
            return spawn_control_record(jsonb_build_object(
                'type', 'task.aborted', 'id', (p_record ->> 'id')::bigint,
                'reason', format('the landing went stale %s times after mission %s was done',
                                 v_stale + 1, v_mission))
                || jsonb_strip_nulls(jsonb_build_object('judging', p_record -> 'judging')));
        end if;
    end if;
    v_recorded := spawn_control_record(p_record);
    -- A verdict that sends work back to a task the closure rule does not
    -- let take new work (a closed mission's, a retired resident's) ends it.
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

-- The integrator's hold on one landing (owner only): taken right before its
-- compare-and-swap push and released after it records what the push did
-- (spawn_landing_release). Dropping a mission waits for the hold, so a push
-- never lands work of a mission dropped meanwhile. True when the task is
-- still landing and the closure rule lets it (its mission is not dropped).
-- A landing task the rule dropped (a fold from before drops cancelled
-- landings) is recorded cancelled instead.
create or replace function spawn_landing_hold(p_task bigint)
returns boolean language plpgsql security definer as $$
declare
    v_lock_mission bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not land work', session_user using errcode = '42501';
    end if;
    perform pg_advisory_lock(1399957337);
    perform spawn_lock_migrate_shared();
    if exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'landing')
       and spawn_task_may_move(p_task, 'landing') then
        return true;
    end if;
    select mission_id into v_lock_mission from mission_tasks where id = p_task;
    perform pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission));
    if exists (select 1 from mission_tasks k where k.id = p_task and k.state = 'landing')
       and not spawn_task_may_move(p_task, 'landing') then
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', p_task,
                                                        'by', 'spawn-integrate'));
    end if;
    perform pg_advisory_unlock(1399957337);
    return false;
end $$;

create or replace function spawn_landing_release()
returns void language plpgsql security definer as $$
begin
    perform pg_advisory_unlock(1399957337);
end $$;

-- The owner's hold on a mission source (docs/fleet-architecture.md §10.3,
-- "Landing: the owner's hold"): while a source is held no task lands on it
-- (its gates still run, its accepted tasks wait), and everything else goes
-- on. The hold and its end are records: `source.held`, then
-- `source.released` (the owner) or `source.hold_expired` (the integrator,
-- once the database's clock reached its `expires_ms`).
--
-- A source the owner may hold: one a mission names as its first source,
-- whatever the mission's state, of a checked shape, and a directory on this
-- host (nothing lands on a remote one). Raises otherwise, so a mistyped path
-- never looks like a hold.
create or replace function spawn_source_holdable(p_source text)
returns void language plpgsql as $$
begin
    if not spawn_source_allowed(p_source) then
        raise exception 'a source is an absolute path or an https:// or ssh:// URL, not %',
            coalesce(p_source, 'null') using errcode = '22023';
    end if;
    if not exists (select 1 from mission_missions where sources ->> 0 = p_source) then
        raise exception 'no mission names % as its source: nothing lands there to hold',
            p_source using errcode = '22023';
    end if;
    if p_source not like '/%' then
        raise exception '% is remote: nothing lands there to hold', p_source
            using errcode = '22023';
    end if;
end $$;

-- Take the integrator's landing lock (spawn_landing_hold's) for an owner's
-- hold on `p_source` (owner only): a landing whose compare-and-swap push has
-- begun records its outcome first, so the main the caller reads next is the
-- one that landing left, and none starts until the hold is recorded. Released
-- by spawn_landing_release (or with the connection).
create or replace function spawn_source_hold_lock(p_source text)
returns void language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner holds a source' using errcode = '42501';
    end if;
    perform spawn_source_holdable(p_source);
    perform pg_advisory_lock(1399957337);
end $$;

-- Record the owner's hold on `p_source` (owner only, under the landing lock
-- taken by spawn_source_hold_lock): `source.held` naming the source's main
-- `p_main` as the caller read it under that lock, `by` human, `bound_s` and
-- the `reason` when given (at most 500 characters); the store writes its
-- `expires_ms` (its own time + `bound_s` x 1000). A hold on a source already
-- held renews it: `renews` names the active hold, which ends with this
-- record. Returns `{hold, source, main, expires_ms, renews}`.
create or replace function spawn_source_hold(p_source text, p_main text, p_bound_s integer,
                                             p_reason text)
returns jsonb language plpgsql security definer as $$
declare
    v_renews bigint;
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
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
        raise exception 'a hold''s reason is at most 500 characters, not %', length(p_reason)
            using errcode = '22023';
    end if;
    select hold into v_renews from mission_source_holds where source = p_source;
    v_id := spawn_control_record(jsonb_build_object(
        'type', 'source.held', 'source', p_source, 'main', p_main, 'by', 'human',
        'bound_s', p_bound_s, 'renews', v_renews)
        || case when p_reason is null then '{}'::jsonb
                else jsonb_build_object('reason', p_reason) end);
    return (select jsonb_build_object('hold', h.hold, 'source', h.source, 'main', h.main,
                                      'expires_ms', h.expires_ms, 'renews', v_renews)
              from mission_source_holds h where h.source = p_source and h.hold = v_id);
end $$;

-- The owner releases the active hold on `p_source` (owner only): records
-- `source.released` naming it and returns `{source, released, waiting}`, the
-- tasks waiting behind it, oldest first; they land at the integrator's next
-- pass by the existing rules. With no active hold (never held, released or
-- expired) it records nothing and returns `released` null, so a deploy that
-- releases on every exit path never fails on it.
create or replace function spawn_source_release(p_source text)
returns jsonb language plpgsql security definer as $$
declare
    v_hold bigint;
    v_waiting jsonb;
begin
    perform spawn_lock_migrate_shared();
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

-- The records that end a hold, by source, found without reading the rest of
-- the stream: a landing's stall is measured from the latest one on its
-- source (dispatch/stall.rs).
create index if not exists spawn_events_hold_end
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'source'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('source.released', 'source.hold_expired');

-- A task's (or a mission's) records in the control stream, found without
-- reading the rest: its stages, and the dispatcher's stall facts (`STALL_FACTS`).
create index if not exists spawn_events_control_record
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';

-- The owner's landing requests and the records that can be their outcome,
-- found without reading the rest of the stream: the integrator reads the
-- pending ones on every pass.
create index if not exists spawn_events_source_push
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type'
          in ('source.push_requested', 'source.push_refused', 'source.moved');

-- The objectives that closed solved on the base, found without reading the
-- rest of the stream: the supervisor's digest reads the ones it has not told
-- yet on every dispatch pass. Measured on the live stream today: 1,442
-- `control.recorded` records, 1 of them `objective.solved`, and the read
-- without this index (`spawn_events_control_record`, whose key is the record
-- id) examined all 1,442 to find it — 1,441 removed by the type filter, 3,261
-- buffers, 12 ms. This index holds that 1 entry.
create index if not exists spawn_events_objective_solved
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved';

-- The loop's own records, owner only, folded into no table: what this host
-- saw and what it did about it (docs/fleet-architecture.md §3.1, "the
-- recovery"). One function, so a restricted login can write none of them.
--
-- - `host.disk`: free space on a path the fleet writes to fell under the
--   warning threshold (`low`) or came back (`recovered`). One record per
--   crossing; the loop reads the latest per path back from the log after a
--   restart.
-- - `host.judge`: the model judge (`judge`, its name) failed two calls in
--   a row after its last answer (`down`, with the latest call's `error` and
--   `first_failed_ms`, when the first failed) or answered after that (`up`,
--   with `failed_calls`, the failures its watcher counted since the `down`,
--   or since the watcher's restart if it restarted while down). One record
--   per crossing; the judge's watcher reads the latest per judge back after
--   a restart, and the alert step fires `judge_down` on a `down` with no
--   `up` after it SPAWN_ALERT_JUDGE_DOWN_SECS after its first failure.
-- - `host.messages_marked`: the first `spawn loop` whose Bridge types each
--   message's marker started (`started_at_ms`). Written once: a later
--   start writes nothing and gets the first record's id back. A command
--   never typed is a tracked message from then on (spawn_command_message).
-- - `host.loop_started`: one `spawn loop` started, with its `boot_id` and
--   `started_at_ms`. A restarted loop tells an execution whose end it found
--   from one it watched fail by the records of the loops before it.
-- - `execution.interrupted`: one interruption of one execution, recorded
--   once, whatever an earlier loop recorded and whether or not it was
--   revived. Its `attempt` counts the interruptions of that execution, so
--   `recover-<execution_id>-<attempt>` names this one and no other; `path`
--   is the way back (`resume`, `handoff`, `wait`, `final`) and `due_ms`
--   when it is due (null on `final`). The required fields, and the cause
--   and path vocabulary, are checked here: a record the recovery could not
--   act on is refused, never written and re-read.
-- - `execution.cleared`: the wait an interruption opened is over, with what
--   showed it and `waited_ms` from the first interruption of the wait. Its
--   `execution_id` and `cause` are those of the interruption it answers.
create or replace function spawn_host_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
    v_cause text := p_record ->> 'cause';
    v_path text := p_record ->> 'path';
begin
    perform spawn_lock_migrate_shared();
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
    elsif v_type = 'host.storage' then
        -- What the transcript archive and Claude Code's own transcripts
        -- hold, sampled by the loop at its start and hourly
        -- (docs/storage.md, "What uses the disk").
        if jsonb_typeof(p_record -> 'archive_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'archive_files') is distinct from 'number'
           or jsonb_typeof(p_record -> 'projects_bytes') is distinct from 'number'
           or jsonb_typeof(p_record -> 'projects_files') is distinct from 'number' then
            raise exception 'a host.storage record has archive_bytes, archive_files, projects_bytes and projects_files: %', p_record;
        end if;
    elsif v_type = 'host.core_lines' then
        -- The Core lines figures' values, sampled by the loop at its start
        -- and hourly (objective 090): {<figure key>: <value>}.
        if jsonb_typeof(p_record -> 'values') is distinct from 'object' then
            raise exception 'a host.core_lines record has values, an object: %', p_record;
        end if;
    elsif v_type = 'host.storage_bytes' then
        -- The real bytes on disk of each storage source, read daily by the
        -- loop outside every owner hold (objective 180): {"sources": {<name>:
        -- {"bytes": <n>, ...} | {"not_measured": <why>}}}, at least one.
        if jsonb_typeof(p_record -> 'sources') is distinct from 'object'
           or not exists (select 1 from jsonb_each(p_record -> 'sources'))
           or exists (
               select 1 from jsonb_each(p_record -> 'sources') s(name, source)
                where s.name = ''
                   or jsonb_typeof(s.source) is distinct from 'object'
                   or not coalesce(
                          jsonb_typeof(s.source -> 'bytes') is not distinct from 'number'
                              and (s.source ->> 'bytes')::numeric >= 0
                              and s.source -> 'not_measured' is null
                          or jsonb_typeof(s.source -> 'not_measured') is not distinct from 'string'
                              and s.source -> 'bytes' is null, false)) then
            raise exception 'a host.storage_bytes record has sources, each with bytes (a number from 0) or not_measured (why): %', p_record;
        end if;
    elsif v_type = 'host.judge' then
        if p_record ->> 'judge' is null or p_record ->> 'state' is null
           or p_record ->> 'state' not in ('down', 'up') then
            raise exception 'a host.judge record names its judge and a state down or up: %', p_record;
        end if;
        if p_record ->> 'state' = 'down'
           and (jsonb_typeof(p_record -> 'error') is distinct from 'string'
                or jsonb_typeof(p_record -> 'first_failed_ms') is distinct from 'number') then
            raise exception 'a host.judge down record says the call''s error and first_failed_ms: %', p_record;
        end if;
        if p_record ->> 'state' = 'up'
           and jsonb_typeof(p_record -> 'failed_calls') is distinct from 'number' then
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
        -- The first such loop is what it says: a later start records
        -- nothing and answers the first record.
        if exists (select 1 from spawn_events
                    where session_id = 'session_control' and event_name = 'control.recorded'
                      and kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked') then
            return (select min(id) from spawn_events
                     where session_id = 'session_control' and event_name = 'control.recorded'
                       and kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked');
        end if;
    elsif v_type = 'host.loop_started' then
        if p_record ->> 'boot_id' is null
           or jsonb_typeof(p_record -> 'started_at_ms') is distinct from 'number' then
            raise exception 'a host.loop_started record has a boot_id and started_at_ms: %', p_record;
        end if;
    elsif v_type = 'execution.interrupted' then
        if p_record ->> 'agent_id' is null or p_record ->> 'session_id' is null
           or p_record ->> 'execution_id' is null then
            raise exception 'an execution.interrupted record names its agent, session and execution: %', p_record;
        end if;
        -- One vocabulary for every cause and path: a reader that knows
        -- them is the only one that may write them.
        if v_cause is null or v_cause not in (
               'exited', 'crashed', 'memory_limit', 'context_exhausted',
               'model_unavailable', 'model_auth', 'model_error', 'host_restart',
               'database_unavailable', 'disk_full', 'budget', 'stopped', 'restarted',
               'reassigned') then
            raise exception 'not an interruption cause: %', v_cause
                using errcode = '22023';
        end if;
        if v_path is null or v_path not in ('resume', 'handoff', 'wait', 'final') then
            raise exception 'not a recovery path: %', v_path using errcode = '22023';
        end if;
        if jsonb_typeof(p_record -> 'attempt') is distinct from 'number'
           or (p_record ->> 'attempt')::numeric < 1 then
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
        if p_record ->> 'execution_id' is null or p_record ->> 'session_id' is null
           or v_cause is null then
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

-- The recovery's records of one execution, found without reading the rest
-- of the stream: every pass of every loop reads the latest back.
create index if not exists spawn_events_recovery
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'execution_id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type'
          in ('execution.interrupted', 'execution.cleared');

-- The `host.disk` records, found without reading the rest of the stream.
create index if not exists spawn_events_host_disk
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.disk';

-- The `host.storage` samples, found without reading the rest of the stream.
create index if not exists spawn_events_host_storage
    on spawn_events (recorded_at_ms)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage';

-- The `host.core_lines` samples (objective 090), found without reading the
-- rest of the stream: `/api/core-lines` reads the last 7 days of them.
create index if not exists spawn_events_host_core_lines
    on spawn_events (recorded_at_ms)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.core_lines';

-- The daily `host.storage_bytes` readings (objective 180), found without
-- reading the rest of the stream: the loop reads the newest when one is due.
create index if not exists spawn_events_host_storage_bytes
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage_bytes';

-- The nodes (multi-host P1; docs/fleet-architecture.md §1.2): the machines
-- Spawn may use and whether they answer. Their records are `node.recorded`
-- events of the control session, outside the fold: no
-- spawn_control_refold, this schema's or an older one's, reads them, so a
-- schema rolled back still refolds a log that holds them.
--   node.joined {name, ssh, note, arch, os, kernel, cores, cpu_max,
--     mem_total, mem_max, disk_free, gpu, exit_country, transport, endpoint,
--     via, mode} (`spawn node add`, or a node's own `spawn node register`
--     taken by `spawn node serve --register-store`). `transport` is ssh
--     (absent: every join before it), tcp or udp; `endpoint` is null for
--     ssh (the destination is `ssh`) and `[tcp://|udp://]host:port` for
--     the others; `via`, absent or a list of at most 8 joined nodes, the
--     hops from the primary to this node in order, none the node itself,
--     none twice, no loop through the hops' own `via`; `mode`, absent or
--     direct, relay or hole_punch (absent reads as relay with hops and
--     direct without). Issue #87: `transport` coord, a node reached
--     through a coordinator (`spawn node connect`), its `endpoint` the
--     coordinator's `ws://`, `wss://` or `tcp://` URL, its mode relay or
--     hole_punch, its hops (if any) tcp, udp or coord nodes; and, on any
--     join, optional `node_id` (64 hex: SHA-256 of its Ed25519 key),
--     `pubkey` (that key, base64), `role` (worker or peer) and `zone`;
--   node.drained, node.undrained, node.removed {name};
--   node.heartbeat {name, join, load1, mem_available, disk_free},
--   and on node.joined and node.heartbeat an optional `power` (issue #91):
--     null or {on_ac, battery_pct, charging, remaining_mins}, on_ac and
--     charging booleans, battery_pct null or a whole number 0 to 100,
--     remaining_mins null or a whole number at least 0 (absent: a node
--     with no battery or AC sensor, and every record before it);
--   node.lost {name, join, last_seen_ms, silent_ms, error},
--   node.back {name, join, down_ms} (`spawn loop`'s heartbeat worker).
-- One index, spawn_events_node on (type, name, session_seq) of these
-- records, finds a node's latest record of a type in one seek, for the
-- writer's checks and the readers alike. It is not made here: this file
-- runs in one transaction under the append lock, and a first build reads
-- all of spawn_events. `PostgresStore::migrate` builds it after that
-- transaction commits, concurrently, so appends never wait for it
-- (spawn-postgres nodes.rs `NODE_INDEX`). Until it is there the node reads
-- are right, only slower.

-- The latest record of type `p_type` of node `p_name` after `p_after` (a
-- session_seq), through spawn_events_node.
create or replace function spawn_node_latest(p_type text, p_name text, p_after bigint)
returns table (id bigint, seq bigint, at_ms bigint, record jsonb)
language sql stable as $$
    select e.id, e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record'
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'node.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = p_type
       and e.kind -> 'detail' -> 'record' ->> 'name' = p_name
       and e.session_seq > p_after
     order by e.session_seq desc
     limit 1
$$;

-- Whether `p_value` is a JSON number at least 0.
create or replace function spawn_node_count(p_value jsonb)
returns boolean language sql immutable as $$
    select case when jsonb_typeof(p_value) = 'number' then p_value::text::numeric >= 0
                else false end
$$;

-- The reader login (`/api/nodes`) reads through spawn_node_latest, with its
-- own rights; nobody else is handed either helper.
revoke execute on function spawn_node_latest(text, text, bigint) from public;
revoke execute on function spawn_node_count(jsonb) from public;
do $$
begin
    execute format('grant execute on function spawn_node_latest(text, text, bigint) to %I',
                   spawn_login_role('spawn_reader'));
end
$$;

-- The writer of a node's facts (owner only). Under the append lock: a join
-- of a name not joined (a removed name joins again); any other record of
-- a joined name, the loop's heartbeat, lost and back of its current join
-- (`join`, the node.joined event id), so a probe started for an earlier
-- join records nothing; no drain, undrain, lost or back recorded twice.
-- Returns the record's event id.
create or replace function spawn_node_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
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
        raise exception 'only the owner records a node''s facts; % may not', session_user
            using errcode = '42501';
    end if;
    if v_type is null or v_type not in ('node.joined', 'node.drained', 'node.undrained',
                                        'node.removed', 'node.heartbeat', 'node.lost',
                                        'node.back') then
        raise exception 'not a node record: its type is none of node.joined, node.drained, node.undrained, node.removed, node.heartbeat, node.lost, node.back'
            using errcode = '22023';
    end if;
    if v_name is null or v_name !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$' then
        raise exception 'a node''s name is 1 to 63 letters, digits, dots, dashes or underscores, first a letter or digit'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and v_transport not in ('ssh', 'tcp', 'udp', 'coord') then
        raise exception 'a node''s transport is ssh, tcp or udp, or coord (through a coordinator)'
            using errcode = '22023';
    end if;
    -- A coord node (issue #87) is reached through a coordinator: its
    -- endpoint is the coordinator's URL, its mode relay or hole_punch.
    if v_type = 'node.joined' and v_transport = 'coord'
       and (jsonb_typeof(p_record -> 'endpoint') is distinct from 'string'
            or length(p_record ->> 'endpoint') > 255
            or p_record ->> 'endpoint' ~ '[@[:space:][:cntrl:]]'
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
        raise exception 'a coord node''s mode is relay or hole_punch'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined'
       and ((coalesce(jsonb_typeof(p_record -> 'node_id'), 'null') <> 'null'
             and (jsonb_typeof(p_record -> 'node_id') <> 'string'
                  or p_record ->> 'node_id' !~ '^[0-9a-f]{64}$'))
            or (coalesce(jsonb_typeof(p_record -> 'pubkey'), 'null') <> 'null'
                and (jsonb_typeof(p_record -> 'pubkey') <> 'string'
                     or p_record ->> 'pubkey' !~ '^[A-Za-z0-9+/_-]{43,44}={0,2}$'))) then
        raise exception 'a node''s node_id is 64 lowercase hex digits and its pubkey a base64 Ed25519 key'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined'
       and coalesce(jsonb_typeof(p_record -> 'role'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'role') <> 'string'
            or p_record ->> 'role' not in ('worker', 'peer')) then
        raise exception 'a node''s role is worker or peer'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined'
       and coalesce(jsonb_typeof(p_record -> 'zone'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'zone') <> 'string'
            or p_record ->> 'zone' !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$') then
        raise exception 'a node''s zone is 1 to 63 letters, digits, dots, dashes or underscores, first a letter or digit'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined'
       and (v_transport = 'ssh' or p_record ->> 'ssh' is not null)
       and (p_record ->> 'ssh' is null or length(p_record ->> 'ssh') > 255
            or p_record ->> 'ssh' !~ ('^(([A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*'
                                      '|ssh://([A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*(:[0-9]{1,5})?)$')
            or coalesce(substring(p_record ->> 'ssh' from ':([0-9]{1,5})$')::integer
                        between 1 and 65535, true) is not true) then
        raise exception 'a node''s ssh destination is [user@]host or ssh://[user@]host[:port], the port 1 to 65535'
            using errcode = '22023';
    end if;
    -- An ssh node's destination is `ssh`, no endpoint; a tcp or udp
    -- node's is `endpoint`, `host:port` with no user, password, option or
    -- space, the scheme (when there) its transport's.
    if v_type = 'node.joined' and v_transport = 'ssh'
       and coalesce(jsonb_typeof(p_record -> 'endpoint'), 'null') <> 'null' then
        raise exception 'an ssh node''s endpoint is null: its destination is ssh'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and v_transport in ('tcp', 'udp')
       and (jsonb_typeof(p_record -> 'endpoint') is distinct from 'string'
            or length(p_record ->> 'endpoint') > 255
            or p_record ->> 'endpoint' !~ ('^(' || v_transport || '://)?'
                                           '([A-Za-z0-9][A-Za-z0-9.-]*|\[[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*\])'
                                           ':[0-9]{1,5}$')
            or substring(p_record ->> 'endpoint' from ':([0-9]{1,5})$')::integer
               not between 1 and 65535) then
        raise exception 'a % node''s endpoint is [%://]host:port (a name, an IPv4 or a bracketed IPv6 address), the port 1 to 65535',
            v_transport, v_transport using errcode = '22023';
    end if;
    if v_type = 'node.joined'
       and coalesce(jsonb_typeof(p_record -> 'mode'), 'null') <> 'null'
       and (jsonb_typeof(p_record -> 'mode') <> 'string'
            or p_record ->> 'mode' not in ('direct', 'relay', 'hole_punch')) then
        raise exception 'a node''s mode is direct, relay or hole_punch'
            using errcode = '22023';
    end if;
    if v_type = 'node.joined' and jsonb_typeof(v_via) <> 'null' then
        if jsonb_typeof(v_via) <> 'array' or jsonb_array_length(v_via) > 8
           or exists (select 1 from jsonb_array_elements(v_via) h
                       where jsonb_typeof(h) <> 'string'
                          or h #>> '{}' !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$') then
            raise exception 'a node''s via is a list of at most 8 node names'
                using errcode = '22023';
        end if;
        if exists (select 1 from jsonb_array_elements_text(v_via) h where h = v_name) then
            raise exception 'node % cannot be a hop of its own via', v_name using errcode = '22023';
        end if;
        if (select count(distinct h) <> count(*) from jsonb_array_elements_text(v_via) h) then
            raise exception 'a node''s via names a hop twice' using errcode = '22023';
        end if;
        select h into v_bad from jsonb_array_elements_text(v_via) with ordinality v(h, o)
         where not exists (select 1 from spawn_node_latest('node.joined', v.h, 0) j
                            where not exists (select 1 from spawn_node_latest('node.removed', v.h, j.seq)))
         order by o limit 1;
        if v_bad is not null then
            raise exception 'hop % of the via is not joined', v_bad using errcode = 'P0002';
        end if;
        -- An ssh node's hops are its jump hosts, ssh nodes; a tcp, udp or
        -- coord node's are relays, tcp, udp or coord nodes.
        select h into v_bad from jsonb_array_elements_text(v_via) with ordinality v(h, o)
         cross join lateral spawn_node_latest('node.joined', v.h, 0) j
         where (coalesce(j.record ->> 'transport', 'ssh') = 'ssh') <> (v_transport = 'ssh')
         order by o limit 1;
        if v_bad is not null then
            raise exception 'hop % is reached over another transport: an ssh node''s hops are ssh nodes, a tcp, udp or coord node''s are tcp, udp or coord nodes',
                v_bad using errcode = '22023';
        end if;
        if p_record ->> 'mode' = 'direct' and jsonb_array_length(v_via) > 0 then
            raise exception 'a direct node has no via (its mode is relay or hole_punch)'
                using errcode = '22023';
        end if;
        -- No loop: walk the hops' own `via` (their current joins), each
        -- name once, and never reach this node.
        v_seen := array(select jsonb_array_elements_text(v_via));
        v_front := v_seen;
        while cardinality(v_front) > 0 loop
            v_front := array(
                select distinct n.hop
                  from unnest(v_front) f(name)
                 cross join lateral spawn_node_latest('node.joined', f.name, 0) j
                 cross join lateral jsonb_array_elements_text(
                     case when jsonb_typeof(j.record -> 'via') = 'array'
                          then j.record -> 'via' else '[]'::jsonb end) n(hop)
                 where not exists (select 1 from spawn_node_latest('node.removed', f.name, j.seq))
                   and n.hop <> all(v_seen));
            if v_name = any(v_front) then
                raise exception 'node % via % makes a loop: a hop is reached through %',
                    v_name, v_via, v_name using errcode = '22023';
            end if;
            v_seen := v_seen || v_front;
        end loop;
        v_bad := null;
    end if;
    -- Each field this record type holds, named when it is wrong; the
    -- record itself is never said back.
    select c.field, c.what into v_bad, v_on
      from (values (1, 'node.joined', 'arch', 0), (2, 'node.joined', 'os', 0),
                   (3, 'node.joined', 'kernel', 0), (4, 'node.joined', 'cores', 1),
                   (5, 'node.joined', 'mem_total', 1), (6, 'node.joined', 'disk_free', 1),
                   (7, 'node.joined', 'cpu_max', 3), (8, 'node.joined', 'mem_max', 3),
                   (9, 'node.joined', 'gpu', 3), (10, 'node.joined', 'exit_country', 3),
                   (11, 'node.joined', 'note', 4),
                   (12, 'node.heartbeat', 'load1', 1), (13, 'node.heartbeat', 'mem_available', 1),
                   (14, 'node.heartbeat', 'disk_free', 1), (15, 'node.lost', 'silent_ms', 1),
                   (16, 'node.lost', 'last_seen_ms', 2), (17, 'node.back', 'down_ms', 2))
           as c(o, type, field, what)
     where c.type = v_type
       and not coalesce(case c.what
               when 0 then jsonb_typeof(p_record -> c.field) = 'string'
               when 1 then spawn_node_count(p_record -> c.field)
               when 2 then coalesce(jsonb_typeof(p_record -> c.field), 'null') = 'null'
                           or spawn_node_count(p_record -> c.field)
               when 3 then p_record ? c.field
               else char_length(coalesce(p_record ->> c.field, '')) <= 500 end, false)
     order by c.o
     limit 1;
    if v_bad is not null then
        raise exception 'a % record''s % is %', v_type, v_bad,
            case v_on when 0 then 'text' when 1 then 'a number at least 0'
                      when 2 then 'null or a number at least 0' when 3 then 'there, null or not'
                      else 'at most 500 characters' end
            using errcode = '22023';
    end if;
    if v_type in ('node.joined', 'node.heartbeat')
       and coalesce(jsonb_typeof(p_record -> 'power'), 'null') <> 'null'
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
            raise exception 'node % is joined already (spawn node remove first)', v_name
                using errcode = '23505';
        end if;
        -- A spawn-node v1 node's name (spawn_node_state, below) is never a
        -- P1 node's too, revoked or not: spawn_node_enroll_token checks
        -- the other way round.
        if exists (select 1 from spawn_node_state s where s.name = v_name) then
            raise exception 'node % is a spawn-node v1 node (spawn node enroll-token): one name is one node',
                v_name using errcode = '23505';
        end if;
    elsif v_join is null then
        raise exception 'node % is not joined', v_name using errcode = 'P0002';
    elsif v_type in ('node.heartbeat', 'node.lost', 'node.back')
          and (p_record -> 'join') is distinct from to_jsonb(v_join) then
        raise exception 'node % is joined as event %, and this record names another: a stale probe',
            v_name, v_join using errcode = '55000';
    elsif v_type in ('node.drained', 'node.undrained') then
        select d.seq into v_on from spawn_node_latest('node.drained', v_name, v_seq) d;
        select u.seq into v_off from spawn_node_latest('node.undrained', v_name, v_seq) u;
        if (coalesce(v_on, 0) > coalesce(v_off, 0)) = (v_type = 'node.drained') then
            raise exception 'node % is % already', v_name,
                case when v_type = 'node.drained' then 'drained' else 'not drained' end
                using errcode = '55000';
        end if;
    end if;
    if v_type in ('node.lost', 'node.back') then
        select l.seq into v_on from spawn_node_latest('node.lost', v_name, v_seq) l;
        select b.seq into v_off from spawn_node_latest('node.back', v_name, v_seq) b;
        if (coalesce(v_on, 0) > coalesce(v_off, 0)) = (v_type = 'node.lost') then
            raise exception 'node % is % already', v_name,
                case when v_type = 'node.lost' then 'lost' else 'not lost' end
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
-- The nodes' state and the jobs they are leased (issue #96, design
-- "spawn-node v1 and host-adaptive storage" §5). A v1 node's beat is a row
-- update, never an event; only transitions are recorded, as `node.recorded`
-- records of the control session with `"proto":"node-v1"` (outside the fold,
-- like the P1 node records above). A v1 node's name is never a P1 node's:
-- spawn_node_enroll_token refuses a joined name, spawn_node_record a name
-- held here.
-- Lock order in every function below: rows of spawn_node_state (in name
-- order when several), then rows of spawn_remote_jobs, then, last and only
-- on a recorded transition, the append lock (spawn_node_events), after which
-- no row of either table is locked. A beat, the sweep, a result, a fault and
-- an owner's change therefore never wait on each other in a cycle.
-- Remote-job records and rows name a judging `judging_id`, never `judging`
-- (spawn_events_control_judging_outcome keys on `record.judging`).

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
    check (status <> 'active' or node_id is not null)
) with (fillfactor = 50);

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
    -- The metadata line (at most 256 KiB as sent) as jsonb's text writes
    -- it back (a space after each `:` and `,`), with `result_sha256` and
    -- the stamped epoch: 512 KiB holds every line a gateway takes.
    result            jsonb check (result is null or octet_length(result::text) <= 524288),
    result_sha256     text,
    log_sha256        text,
    log_bytes         bigint check (log_bytes is null or log_bytes between 0 and 33554432),
    check (state not in ('leased', 'result_pending')
           or (node_id is not null and lease_expires_ms is not null))
) with (fillfactor = 70);

create index if not exists spawn_remote_jobs_queue
    on spawn_remote_jobs (cell_id, priority desc, enqueued_at_ms) where state = 'queued';
create index if not exists spawn_remote_jobs_held
    on spawn_remote_jobs (node_id) where state in ('leased', 'result_pending');
create index if not exists spawn_remote_jobs_judging
    on spawn_remote_jobs (judging_id) where judging_id is not null;
-- R2-5 (PR#400): one recovery successor per old job. A repeated
-- `spawn_remote_job_recover` whose response was lost finds the canonical
-- successor by this key and returns its id instead of inserting a second
-- job from the same checkpoint. Non-recovery rows carry no key and are
-- excluded from the partial index.
create unique index if not exists spawn_remote_jobs_recovered_from_unique
    on spawn_remote_jobs ((spec ->> 'recovered_from_job_id'))
    where (spec ->> 'recovered_from_job_id') is not null;

-- Self-healing degraded nodes (PR 2026-12-05, production n252): when the
-- third strike flips `degraded` on, record the clock and the build/spec the
-- node reported then, so `spawn_node_auto_undegrade` can clear degraded on a
-- version/config change (condition A) or after a healthy cooldown (condition
-- B). `auto_undegrade_count`/`last_auto_undegrade_ms` audit the controlled
-- recoveries and feed the anti-flap record. Manual `spawn node undrain` and
-- re-enrollment clear the episode snapshot.
alter table spawn_node_state add column if not exists degraded_at_ms bigint;
alter table spawn_node_state add column if not exists degraded_build_sha text;
alter table spawn_node_state add column if not exists degraded_spec_sha256 text;
alter table spawn_node_state add column if not exists auto_undegrade_count integer not null default 0
    check (auto_undegrade_count >= 0);
alter table spawn_node_state add column if not exists last_auto_undegrade_ms bigint;

-- AR-5C: an `agent` job (a remote agent session). A database made before
-- it gets the kind here; a fresh one has it above, and this does nothing.
do $$ begin
    if not exists (select 1 from pg_constraint
                    where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_kind_check'
                      and pg_get_constraintdef(oid) like '%''agent''%') then
        alter table spawn_remote_jobs drop constraint if exists spawn_remote_jobs_kind_check;
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_kind_check
            check (kind in ('gate', 'gate_shadow', 'build', 'de_batch', 'agent'));
    end if;
end $$;
-- A database made before the 512 KiB bound gets it here (its 256 KiB one
-- refused a line of 256 KiB, as jsonb writes it back longer); a fresh one
-- has it above, and this does nothing.
do $$ begin
    if not exists (select 1 from pg_constraint
                    where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_result_check'
                      and pg_get_constraintdef(oid) like '%524288%') then
        alter table spawn_remote_jobs drop constraint if exists spawn_remote_jobs_result_check;
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_result_check
            check (result is null or octet_length(result::text) <= 524288);
    end if;
end $$;
-- Null: unattended (it needs the jail); a node's name: only that node,
-- whose operator watches it (owner decision 5A).
alter table spawn_remote_jobs add column if not exists attended_on text;
do $$ begin
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_remote_jobs'::regclass
                      and conname = 'spawn_remote_jobs_attended_on_check') then
        alter table spawn_remote_jobs add constraint spawn_remote_jobs_attended_on_check
            check (attended_on is null
                   or (kind = 'agent' and attended_on ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$'));
    end if;
end $$;
-- Every node a lease of the job was ever granted to, in grant order: a
-- terminal's usage reaches the job's execution from any of them, also
-- after a fence or a W3 requeue took the job from it (AR-5C).
alter table spawn_remote_jobs add column if not exists holders text[] not null default '{}';
-- Graceful cooperative drains (`wrapper_error = 'agent_drained'`, a node's
-- rolling upgrade/restart handing the agent session off) are maintenance,
-- not a fault of the job or the node. Each drain requeue refunds the attempt
-- the claim consumed; this counts the refunds per job and caps them at
-- DRAIN_REFUND_CAP (6) inside spawn_remote_job_fault, so a normal 1-3 drain
-- rollout never dead-letters while a pathological endless drain stays bounded.
alter table spawn_remote_jobs add column if not exists drain_refunds integer not null default 0
    check (drain_refunds >= 0);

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
    unique (job_id, idempotency_key)
);

create index if not exists spawn_remote_checkpoints_latest_idx
    on spawn_remote_checkpoints (job_id, recorded_at_ms desc, lease_epoch desc, turn_seq desc);

-- One `node.recorded` record of the control session. `p_key` makes a
-- transition recorded once.
create or replace function spawn_node_event(p_name text, p_type text, p_fields jsonb, p_key text)
returns bigint language plpgsql security definer as $$
declare
    v_id bigint;
begin
    select a.out_id into v_id
      from spawn_append_trusted(
               'agent_control', 'session_control', null, 'control', p_key,
               jsonb_build_object('name', 'node.recorded', 'detail', jsonb_build_object(
                   'record', jsonb_build_object('type', p_type, 'name', p_name, 'proto', 'node-v1')
                             || coalesce(p_fields, '{}'::jsonb)))) a;
    return v_id;
end $$;

-- The transitions a function collected, `[{name, type, fields, key}]`,
-- recorded in order: the last step of every function below, after its rows
-- (the append lock is taken here and no row of the two tables after it).
create or replace function spawn_node_events(p_facts jsonb) returns integer
language plpgsql security definer as $$
declare
    v_fact jsonb;
    v_count integer := 0;
begin
    for v_fact in select f from jsonb_array_elements(coalesce(p_facts, '[]'::jsonb)) f loop
        perform spawn_node_event(v_fact ->> 'name', v_fact ->> 'type', v_fact -> 'fields',
                                 v_fact ->> 'key');
        v_count := v_count + 1;
    end loop;
    return v_count;
end $$;

-- Fences every lease of `p_node_id` in `p_states` except the jobs in
-- `p_keep` (and, when `p_only` is given, only those): the epoch moves, so
-- nothing the old holder sends is believed. `p_refund` gives the attempt
-- back (a grant the node never received). Returns the `remote_job.lease_fenced`
-- facts for spawn_node_events; it records nothing itself.
create or replace function spawn_node_fence(
    p_node_id text, p_name text, p_states text[], p_keep text[], p_only text[], p_reason text,
    p_refund boolean
) returns jsonb language plpgsql security definer as $$
declare
    v_facts jsonb;
begin
    perform spawn_lock_migrate_shared();
    with fenced as (
        update spawn_remote_jobs j
           set lease_epoch = j.lease_epoch + 1,
               attempts = j.attempts - case when p_refund then 1 else 0 end,
               state = case
                         when p_refund or j.attempts < j.max_attempts then 'queued'
                         when j.kind = 'gate' then 'fallback_local'
                         when j.kind = 'gate_shadow' then 'cancelled'
                         else 'dead_letter' end,
               -- A job it ends (none queued again) finished now.
               finished_at_ms = case
                                  when p_refund or j.attempts < j.max_attempts
                                  then j.finished_at_ms
                                  else spawn_now_ms() end,
               node_id = null, boot_id = null, lease_expires_ms = null,
               grace_until_ms = null, grant_seq = null
         where j.node_id = p_node_id and j.state = any(p_states)
           and not (j.job_id = any(coalesce(p_keep, '{}')))
           and (p_only is null or j.job_id = any(p_only))
        returning j.job_id, j.lease_epoch, j.state, j.kind)
    select coalesce(jsonb_agg(jsonb_build_object(
               'name', p_name, 'type', 'remote_job.lease_fenced',
               'fields', jsonb_build_object('job_id', f.job_id, 'lease_epoch', f.lease_epoch,
                                            'reason', p_reason, 'next', f.state, 'kind', f.kind),
               'key', 'remote_job:' || f.job_id || ':' || f.lease_epoch || ':fenced')
               order by f.job_id), '[]'::jsonb)
      into v_facts from fenced f;
    return v_facts;
end $$;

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
       or p_boot_id is null or p_boot_id !~ '^[0-9a-f]{32}$'
       or p_spec_sha256 is null or p_spec_sha256 !~ '^[0-9a-f]{64}$'
       or jsonb_typeof(p_spec) is distinct from 'object' or octet_length(p_spec::text) > 65536 then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'server_time_ms', v_now);
    end if;
    perform spawn_lock_migrate_shared();
    select * into v_n from spawn_node_state where enroll_token_sha256 = p_token_sha256 for update;
    if not found or v_n.status = 'revoked' or coalesce(v_n.enroll_expires_ms, 0) < v_now then
        return jsonb_build_object('ok', false, 'error', 'bad_token', 'server_time_ms', v_now);
    end if;
    v_node_id := encode(sha256(p_pubkey), 'hex');
    if exists (select 1 from spawn_node_state o where o.node_id = v_node_id and o.name <> v_n.name) then
        return jsonb_build_object('ok', false, 'error', 'key_in_use', 'server_time_ms', v_now);
    end if;
    update spawn_node_state
       set node_id = v_node_id, pubkey = p_pubkey, status = 'active',
           enroll_token_sha256 = null, enroll_expires_ms = null, enrolled_at_ms = v_now,
           boot_id = p_boot_id, boot_seen_ms = v_now, beat_seq = 0, seq_hi = 0, seq_window = 0,
           last_beat_ms = v_now, beat = null, warm_bases = '{}', lost_recorded = false,
           degraded = false, host_fault_strikes = 0,
           degraded_at_ms = null, degraded_build_sha = null, degraded_spec_sha256 = null,
           spec_sha256 = p_spec_sha256, spec = p_spec, spec_at_ms = v_now
     where name = v_n.name;
    if v_n.node_id is not null then
        -- A new key for the name: whatever the old key held is fenced.
        v_facts := spawn_node_fence(v_n.node_id, v_n.name, array['leased', 'result_pending'], null,
                                    null, 're_enrolled', false);
    end if;
    perform spawn_node_events(v_facts || jsonb_build_array(jsonb_build_object(
        'name', v_n.name, 'type', 'node.enrolled',
        'fields', jsonb_build_object('node_id', v_node_id, 'cell_id', v_n.cell_id,
                                     'spec_sha256', p_spec_sha256, 'replaced', v_n.node_id),
        'key', 'node:' || v_node_id || ':enrolled:' || v_now)));
    return jsonb_build_object('ok', true, 'name', v_n.name, 'node_id', v_node_id,
                              'cell_id', v_n.cell_id, 'server_time_ms', v_now);
end $$;

-- 2 of 4. POST /node/v1/heartbeat. Returns the node's key with its answer:
-- the gateway verifies the request's signature against it and commits, or
-- rolls the whole call back. No append lock and no event unless a state
-- changes (a new boot, a node back, a lease granted or fenced).
-- Runtime-configurable node failover policy (owner-only updates, gateway &
-- sweep read row id = 1). Compressed defaults keep MTTR within ~60 s total
-- (30 s heartbeat silent -> node.lost / lease expiry + 30 s result_pending grace).
create table if not exists spawn_node_failover_policy (
    id integer primary key check (id = 1),
    lost_ms bigint not null default 30000 check (lost_ms between 10000 and 300000),
    lease_ttl_ms bigint not null default 30000 check (lease_ttl_ms between 15000 and 300000),
    grace_ms bigint not null default 30000 check (grace_ms between 5000 and 300000),
    updated_at_ms bigint not null default 0
);
insert into spawn_node_failover_policy (id, lost_ms, lease_ttl_ms, grace_ms, updated_at_ms)
values (1, 30000, 30000, 30000, 0)
on conflict (id) do nothing;

-- Owner side (never granted to the gateway): tune node failover policy bounds.
create or replace function spawn_node_set_failover_policy(
    p_lost_ms bigint, p_lease_ttl_ms bigint, p_grace_ms bigint
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sets node failover policy; % may not', session_user
            using errcode = '42501';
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
    on conflict (id) do update
       set lost_ms = excluded.lost_ms,
           lease_ttl_ms = excluded.lease_ttl_ms,
           grace_ms = excluded.grace_ms,
           updated_at_ms = excluded.updated_at_ms;
    return jsonb_build_object(
        'lost_ms', p_lost_ms,
        'lease_ttl_ms', p_lease_ttl_ms,
        'grace_ms', p_grace_ms,
        'updated_at_ms', v_now
    );
end $$;

-- Issue #350: the control-plane half of fleet node auto-upgrade. Exactly one
-- ledger row (id = 1) names the active release; no row means release off.
-- `seq` comes from a monotonic sequence that survives `off` (the row is
-- deleted on clear), so a stale `rolled_back` beat carrying an old seq can
-- never halt a later release that reuses a small ordinal. `assets` maps the
-- spawn-node release's GOOS/GOARCH platform keys (`linux/amd64`,
-- `linux/arm64` — see thinkseek/spawn-node scripts/build-release.sh) to the
-- content-addressed digest `sha256:<64 lowercase hex>` staged under
-- `SPAWN_NODE_ARTIFACTS/sha256/<shard>/<hex>`.
create sequence if not exists spawn_node_release_seq;

create table if not exists spawn_node_release (
    id integer primary key check (id = 1),
    seq bigint not null check (seq >= 1),
    tag text not null,
    -- R3 P2 parity with Rust `is_release_tag`/`valid_tag`
    -- (crates/spawn-node-proto/src/heartbeat.rs): one optional leading
    -- lowercase `v`, then 1..=64 chars of [A-Za-z0-9._-]. The bare literal
    -- "v" must be rejected: the regex alone accepts it by backtracking
    -- (the optional `v?` matches empty and the body class consumes the v).
    constraint spawn_node_release_tag_grammar_chk check (
        tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$'),
    build_sha text not null check (build_sha ~ '^[0-9a-f]{7,64}$'),
    assets jsonb not null default '{}'::jsonb
        check (jsonb_typeof(assets) = 'object'),
    updated_at_ms bigint not null default 0,
    -- Issue #350 R2: the atomic fleet offer slot. `spawn_node_gw_beat`
    -- takes this singleton row FOR UPDATE and records the one node that
    -- holds the active offer BEFORE returning `release`; concurrent and
    -- sequential beats then see the live reservation and the second gets
    -- no offer. All three columns are null together (no slot) or set
    -- together; the slot is cleared on target-SHA success, matching
    -- rollback, lost/revoke sweep paths, and every new set/clear.
    offer_node_id text,
    offer_seq bigint,
    offer_at_ms bigint,
    -- Issue #350 R3 P1#1: release-scoped per-node unacked-offer cooldown
    -- map: `node_id -> cooldown_expiry_ms`. When a reserved holder's offer
    -- ages past the 180 s TTL WITHOUT a matching fresh `upgrading` beat,
    -- that holder (a legacy node that claims but ignores `release`) is
    -- entered here for another TTL and the slot is freed; cooldown-active
    -- claimers are skipped unless their beat reports matching active
    -- upgrade progress (which also clears their entry). Pruned on every
    -- update; reset to `{}` by set_release/clear_release semantics.
    offer_cooldowns jsonb not null default '{}'::jsonb
        check (jsonb_typeof(offer_cooldowns) = 'object'),
    constraint spawn_node_release_offer_triplet_chk check (
        (offer_node_id is null and offer_seq is null and offer_at_ms is null)
        or (offer_node_id is not null and offer_seq is not null and offer_at_ms is not null
            and offer_seq >= 1 and offer_at_ms >= 0))
);
revoke all on spawn_node_release from public;

-- R2 idempotent migration for ledgers created by the R1 revision (the
-- `create table if not exists` above does not add columns to an existing
-- table). The named triplet constraint is created here only when the
-- fresh-CREATE constraint of the same name is absent.
alter table spawn_node_release add column if not exists offer_node_id text;
alter table spawn_node_release add column if not exists offer_seq bigint;
alter table spawn_node_release add column if not exists offer_at_ms bigint;
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_offer_triplet_chk'
                      and conrelid = 'spawn_node_release'::regclass) then
        alter table spawn_node_release
            add constraint spawn_node_release_offer_triplet_chk check (
                (offer_node_id is null and offer_seq is null and offer_at_ms is null)
                or (offer_node_id is not null and offer_seq is not null and offer_at_ms is not null
                    and offer_seq >= 1 and offer_at_ms >= 0));
    end if;
end $$;

-- R3 idempotent migration: the per-node offer cooldown map and the tightened
-- tag grammar. Pre-R3 tables carry the inline tag CHECK under Postgres'
-- auto-generated name `spawn_node_release_tag_check` (whose regex accepts
-- the bare literal "v" via backtracking); replace it with the named
-- parity constraint. Fresh CREATEs already carry
-- `spawn_node_release_tag_grammar_chk` and have no legacy constraint.
alter table spawn_node_release add column if not exists offer_cooldowns jsonb
    not null default '{}'::jsonb;
do $$
begin
    if not exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_tag_grammar_chk'
                      and conrelid = 'spawn_node_release'::regclass) then
        if exists (select 1 from pg_constraint
                    where conname = 'spawn_node_release_tag_check'
                      and conrelid = 'spawn_node_release'::regclass) then
            alter table spawn_node_release
                drop constraint spawn_node_release_tag_check;
        end if;
        alter table spawn_node_release
            add constraint spawn_node_release_tag_grammar_chk check (
                tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$');
    end if;
end $$;

-- Owner side (never granted to the gateway): arm the active fleet release.
-- The CLI stages every asset blob and writes this row LAST, so a failure
-- while staging leaves the previous release (or no release) active.
create or replace function spawn_node_set_release(
    p_tag text, p_build_sha text, p_assets jsonb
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
        raise exception 'only the owner sets the node release; % may not', session_user
            using errcode = '42501';
    end if;
    -- R3 P2: reject the bare literal "v" so the RPC matches the table
    -- CHECK and the Rust `is_release_tag` (strip one leading v, require a
    -- 1..=64 body). The regex alone accepts "v" by backtracking.
    if p_tag is null or p_tag = 'v' or p_tag !~ '^v?[A-Za-z0-9._-]{1,64}$' then
        raise exception 'tag must be one optional leading v plus 1..=64 [A-Za-z0-9._-] chars (bare "v" is invalid)'
            using errcode = '22023';
    end if;
    if p_build_sha is null or p_build_sha !~ '^[0-9a-f]{7,64}$' then
        raise exception 'build_sha must be 7..64 lowercase hex' using errcode = '22023';
    end if;
    if jsonb_typeof(p_assets) is distinct from 'object' then
        raise exception 'assets must be a JSON object of platform -> sha256:<hex>'
            using errcode = '22023';
    end if;
    -- R2 P2#6a: iterate the JSON values (not `jsonb_each_text`, which
    -- renders a JSON `null` as SQL NULL and lets the regex OR fall through
    -- the 3-valued-logic IF). Every value must be a JSON string whose text
    -- is exactly `sha256:<64 lowercase hex>`; null/number/object values and
    -- missing fields are rejected with 22023.
    for v_key, v_value in select key, value from jsonb_each(p_assets) loop
        v_count := v_count + 1;
        if jsonb_typeof(v_value) is distinct from 'string'
           or v_key !~ '^[A-Za-z0-9._-]{1,64}/[A-Za-z0-9._-]{1,64}$'
           or (v_value #>> '{}') !~ '^sha256:[0-9a-f]{64}$' then
            raise exception 'asset % must be platform/arch -> sha256:<64 lowercase hex>', v_key
                using errcode = '22023';
        end if;
    end loop;
    if v_count not between 1 and 16 then
        raise exception 'assets must contain 1..=16 platform entries (got %)', v_count
            using errcode = '22023';
    end if;
    v_seq := nextval('spawn_node_release_seq');
    insert into spawn_node_release (id, seq, tag, build_sha, assets, updated_at_ms)
    values (1, v_seq, p_tag, p_build_sha, p_assets, v_now)
    on conflict (id) do update
       set seq = excluded.seq,
           tag = excluded.tag,
           build_sha = excluded.build_sha,
           assets = excluded.assets,
           updated_at_ms = excluded.updated_at_ms,
           -- A new release invalidates every outstanding offer slot and
           -- every per-node cooldown: the old holder's reservation and
           -- cooldown entries belong to the previous seq.
           offer_node_id = null,
           offer_seq = null,
           offer_at_ms = null,
           offer_cooldowns = '{}'::jsonb;
    return jsonb_build_object(
        'seq', v_seq, 'tag', p_tag, 'build_sha', p_build_sha,
        'assets', p_assets, 'updated_at_ms', v_now);
end $$;

-- Owner side: disarm the active release. Idempotent: with no row it returns
-- cleared = true and seq = null. The monotonic sequence is not reset.
create or replace function spawn_node_clear_release() returns jsonb
language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_seq bigint;
begin
    perform spawn_lock_migrate_shared();
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner clears the node release; % may not', session_user
            using errcode = '42501';
    end if;
    select seq into v_seq from spawn_node_release where id = 1;
    delete from spawn_node_release where id = 1;
    return jsonb_build_object('cleared', true, 'seq', v_seq, 'server_time_ms', v_now);
end $$;

-- The canonical release platform for a node's spec labels. NodeSpec carries
-- no arch field; the labels are the same markers spawn-cli's
-- `known_os`/`known_arch` read (serve/hardware.rs), canonicalized to the
-- spawn-node release's GOOS/GOARCH keys. Null when no linux/amd64 or
-- linux/arm64 marker pair is present, so the offer never matches.
create or replace function spawn_node_platform(p_labels jsonb) returns text
language sql immutable as $$
    select case when jsonb_typeof(p_labels) = 'array' then
        case
            when exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('linux', 'os:linux'))
             and exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('amd64', 'x86_64', 'arch:amd64', 'arch:x86_64'))
                then 'linux/amd64'
            when exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('linux', 'os:linux'))
             and exists (select 1 from jsonb_array_elements_text(p_labels) l
                          where l in ('arm64', 'aarch64', 'arch:arm64', 'arch:aarch64'))
                then 'linux/arm64'
        end
    end
$$;

-- Whether a node-reported build SHA is the release target. Both must be
-- 7..=64 lowercase hex; equality or a prefix in either direction accepts a
-- short SHA against a full one (mirrors spawn-cli nodes/rollout.rs).
create or replace function spawn_build_sha_same(p_reported text, p_target text)
returns boolean language sql immutable as $$
    select p_reported is not null and p_target is not null
       and p_reported ~ '^[0-9a-f]{7,64}$' and p_target ~ '^[0-9a-f]{7,64}$'
       and (p_reported = p_target
            or p_target like p_reported || '%'
            or p_reported like p_target || '%')
$$;

-- AR-5C placement (docs/ar-5b-remote-agent-contract.md §4). Pure helpers
-- of spawn_node_gw_beat: closed to public, run as their caller's owner.

-- A beat's hardware telemetry, as strictly as spawn-node-proto's
-- `Beat::validate` (Go `proto/health.go`): every size an integer below
-- 2^53; the memory block whole or absent, its budget within available
-- within total; `unready_reasons` sorted, distinct, short names, only on a
-- draining beat; at most 8 disks of a closed role, clean absolute mount
-- points, each once, available within total; `scratch_budget_mb` free
-- within total; `root_disk_misuse` names closed paths and a data disk.
-- Absent fields are fine (an older daemon sends none).
create or replace function spawn_node_beat_valid(p_beat jsonb) returns boolean
language plpgsql immutable as $$
declare
    c_max constant numeric := 9007199254740991;
    c_memory constant text[] := array['mem_total_bytes', 'mem_avail_bytes',
                                      'ephemeral_ram_budget_bytes'];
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
    if p_beat ?| c_memory then
        if not (p_beat ?& c_memory) then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(p_beat -> 'mem_total_bytes',
                                                p_beat -> 'mem_avail_bytes',
                                                p_beat -> 'ephemeral_ram_budget_bytes');
    end if;
    if p_beat ? 'scratch_budget_mb' then
        if jsonb_typeof(p_beat -> 'scratch_budget_mb') is distinct from 'object' then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(p_beat #> '{scratch_budget_mb,free}',
                                                p_beat #> '{scratch_budget_mb,total}');
    end if;
    if (case when jsonb_typeof(v_disks) = 'array' then jsonb_array_length(v_disks) > 8
             else true end) then
        return false;
    end if;
    for v in select d from jsonb_array_elements(v_disks) d loop
        if jsonb_typeof(v) is distinct from 'object' then
            return false;
        end if;
        v_sizes := v_sizes || jsonb_build_array(v -> 'total_bytes', v -> 'avail_bytes',
                                                v -> 'used_pct');
    end loop;
    -- Every size first, so the casts below cannot fail.
    for v in select x from jsonb_array_elements(v_sizes) x loop
        if (case when jsonb_typeof(v) = 'number' and v::text ~ '^[0-9]{1,16}$'
                 then v::text::numeric > c_max else true end) then
            return false;
        end if;
    end loop;
    if p_beat ? 'mem_total_bytes'
       and not ((p_beat ->> 'ephemeral_ram_budget_bytes')::numeric
                    <= (p_beat ->> 'mem_avail_bytes')::numeric
                and (p_beat ->> 'mem_avail_bytes')::numeric
                    <= (p_beat ->> 'mem_total_bytes')::numeric) then
        return false;
    end if;
    -- Free within total, the total at most 2^43 - 1 MiB (Go
    -- proto.MaxTmpfsBudgetMB, Rust MAX_SCRATCH_BUDGET_MB).
    if p_beat ? 'scratch_budget_mb'
       and ((p_beat #>> '{scratch_budget_mb,free}')::numeric
                > (p_beat #>> '{scratch_budget_mb,total}')::numeric
            or (p_beat #>> '{scratch_budget_mb,total}')::numeric > 8796093022207) then
        return false;
    end if;
    for v in select d from jsonb_array_elements(v_disks) d loop
        v_mount := v ->> 'mount_point';
        if jsonb_typeof(v -> 'mount_point') is distinct from 'string'
           or v_mount !~ '^/' or octet_length(v_mount) > 256 or v_mount ~ '[\x01-\x1f\x7f]'
           or (v_mount <> '/' and (v_mount ~ '//' or v_mount ~ '/$' or v_mount ~ '/\.\.?(/|$)'))
           or v_mount = any(v_mounts)
           or jsonb_typeof(v -> 'fs_type') is distinct from 'string'
           or (v ->> 'fs_type') !~ '^[A-Za-z0-9._-]{1,32}$'
           or coalesce(v ->> 'role', '') not in ('root', 'data', 'memory', 'other')
           or ((v ->> 'role') = 'root') <> (v_mount = '/')
           or (v ? 'read_only' and jsonb_typeof(v -> 'read_only') is distinct from 'boolean')
           or ((v ->> 'role') = 'data' and coalesce(v -> 'read_only', 'false'::jsonb) = 'true'::jsonb)
           or (v ->> 'avail_bytes')::numeric > (v ->> 'total_bytes')::numeric
           or (v ->> 'used_pct')::numeric > 100 then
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
        if jsonb_typeof(v) is distinct from 'string'
           or (v #>> '{}') !~ '^[a-z][a-z0-9_]{0,31}$'
           or (v_prev is not null and (v #>> '{}') collate "C" <= v_prev collate "C") then
            return false;
        end if;
        v_prev := v #>> '{}';
    end loop;
    if jsonb_array_length(v_unready) > 0
       and coalesce(p_beat ->> 'state', '') <> 'draining' then
        return false;
    end if;
    if v_misuse is not null then
        if (case when jsonb_typeof(v_misuse) = 'object'
                      and jsonb_typeof(v_misuse -> 'paths') = 'array'
                 then jsonb_array_length(v_misuse -> 'paths') not between 1 and 4
                      or jsonb_typeof(v_misuse -> 'recommend') is distinct from 'string'
                 else true end) then
            return false;
        end if;
        v_mount := v_misuse ->> 'recommend';
        if v_mount = '/' or v_mount !~ '^/' or octet_length(v_mount) > 256
           or v_mount ~ '[\x01-\x1f\x7f]'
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
    -- Issue #350: the node's auto-upgrade progress (spawn-node-proto
    -- `Upgrade`). Absent on older daemons. Strictly closed: one of two
    -- states, a seq in 1..=2^53-1, a 7..64 lowercase-hex target SHA, and
    -- the four closed reason words; `rolled_back` must carry a reason.
    if p_beat ? 'upgrade' then
        -- R2 P2#6a: every scalar field gets an explicit jsonb_typeof check.
        -- `->> 'state'` on a JSON null yields SQL NULL, and `NULL not in (...)`
        -- is NULL (not false), which the IF would treat as pass; the typeof
        -- predicates make null/missing-typed values fail closed.
        if jsonb_typeof(p_beat -> 'upgrade') is distinct from 'object'
           or jsonb_typeof(p_beat -> 'upgrade' -> 'seq') is distinct from 'number'
           or (p_beat -> 'upgrade' ->> 'seq') !~ '^[0-9]{1,16}$'
           or (p_beat -> 'upgrade' ->> 'seq')::numeric not between 1 and c_max
           or jsonb_typeof(p_beat -> 'upgrade' -> 'state') is distinct from 'string'
           or (p_beat -> 'upgrade' ->> 'state') not in ('upgrading', 'rolled_back')
           or jsonb_typeof(p_beat -> 'upgrade' -> 'build_sha') is distinct from 'string'
           or (p_beat -> 'upgrade' ->> 'build_sha') !~ '^[0-9a-f]{7,64}$'
           or (p_beat -> 'upgrade' ? 'reason'
               and (jsonb_typeof(p_beat -> 'upgrade' -> 'reason') is distinct from 'string'
                    or (p_beat -> 'upgrade' ->> 'reason') not in
                        ('fetch_failed', 'verify_failed', 'crash_loop', 'no_beat')))
           or ((p_beat -> 'upgrade' ->> 'state') = 'rolled_back'
               and not (p_beat -> 'upgrade' ? 'reason')) then
            return false;
        end if;
    end if;
    return true;
end $$;

-- Whether `p_cost` fits within `p_avail`, pool by pool (a pool the node
-- does not report has nothing free).
create or replace function spawn_node_fits(p_avail jsonb, p_cost jsonb) returns boolean
language sql immutable as $$
    select coalesce(bool_and(coalesce((p_avail ->> c.key)::bigint, 0) >= c.value::bigint), true)
      from jsonb_each_text(p_cost) c $$;

-- What a beat says is free: every pool of `capacities`, `tmpfs_mb` (L0, the
-- RAM tier) and `scratch_mb` (L1, the data disks).
create or replace function spawn_node_avail(p_beat jsonb) returns jsonb
language sql immutable as $$
    select coalesce(jsonb_object_agg(c.key, coalesce((c.value ->> 'free')::bigint, 0)), '{}'::jsonb)
           || jsonb_build_object(
                'tmpfs_mb',   coalesce((p_beat #>> '{tmpfs_budget_mb,free}')::bigint, 0),
                'scratch_mb', coalesce((p_beat #>> '{scratch_budget_mb,free}')::bigint, 0))
      from jsonb_each(case when jsonb_typeof(p_beat -> 'capacities') = 'object'
                           then p_beat -> 'capacities' else '{}'::jsonb end) c $$;

-- Whether a beat takes grants: not draining, and no `unready_reasons` (a
-- reason this side does not know still means unready).
create or replace function spawn_node_ready(p_beat jsonb) returns boolean
language sql immutable as $$
    select coalesce(p_beat ->> 'state', 'idle') <> 'draining'
       and case when not (p_beat ? 'unready_reasons') then true
                when jsonb_typeof(p_beat -> 'unready_reasons') = 'array'
                then jsonb_array_length(p_beat -> 'unready_reasons') = 0
                else false end $$;

-- Effective holds for placement: the explicit `spec.holds` map wins for
-- every key. For the platform keys `os`/`arch`, the default spawn-node
-- worker publishes its platform only in `spec.labels` (e.g.
-- ["linux","x86_64"], ["linux","aarch64"], ["darwin","aarch64"]; preserved
-- by daemon.go WithHolds), never in `spec.holds`. Derive the normalized
-- platform from those labels when holds omits the key: darwin/macos ->
-- macos; amd64 -> x86_64; arm64 -> aarch64. A missing or conflicting label
-- family fails closed by omitting the key, so a job requiring that platform
-- cannot match (`NULL IS NOT DISTINCT FROM 'x'` is false). Mirrors
-- `spawn_core::node_proto::spec::NodeSpec::effective_holds` and the Rust
-- oracle `node_matches_packed_gate` in spawn-cli integrate::remote.
create or replace function spawn_node_effective_holds(p_spec jsonb) returns jsonb
language sql immutable as $$
    with spec as (
        select coalesce(p_spec -> 'holds', '{}'::jsonb) as holds,
               case when jsonb_typeof(p_spec -> 'labels') = 'array'
                    then p_spec -> 'labels' else '[]'::jsonb end as labels
    ),
    derived as (
        select
            (select case
                        when bool_or(label in ('linux'))
                             and bool_or(label in ('darwin', 'macos')) then null
                        when bool_or(label in ('linux')) then 'linux'
                        when bool_or(label in ('darwin', 'macos')) then 'macos'
                        else null
                    end
               from spec, jsonb_array_elements_text(spec.labels) as label) as os,
            (select case
                        when bool_or(label in ('x86_64', 'amd64'))
                             and bool_or(label in ('aarch64', 'arm64')) then null
                        when bool_or(label in ('x86_64', 'amd64')) then 'x86_64'
                        when bool_or(label in ('aarch64', 'arm64')) then 'aarch64'
                        else null
                    end
               from spec, jsonb_array_elements_text(spec.labels) as label) as arch
    )
    select spec.holds
           || case when not (spec.holds ? 'os') and derived.os is not null
                   then jsonb_build_object('os', derived.os) else '{}'::jsonb end
           || case when not (spec.holds ? 'arch') and derived.arch is not null
                   then jsonb_build_object('arch', derived.arch) else '{}'::jsonb end
      from spec cross join derived
$$;

-- Null when the node `p_name` (its `p_spec`, what its beat says is free
-- `p_avail`, its warm bases and 1-minute load) may not run `p_job`.
-- Otherwise the cost to grant (L0, or spilled to L1 when the RAM tier is
-- short: W1) and a rank where lower is better: L0 before L1, a warm base,
-- the most slot or CPU headroom, the most L0 left. An agent job runs only
-- on a node with spawn-hc, agent runtime 2 and its engine's pool, and an
-- unattended one only in the jail of a namespace-sandboxed node; an
-- attended one only on the node named (owner decision 5A), and one
-- carrying a context pack only on a node that unpacks one. Mirrors
-- `spawn_core::node_proto::agent::eligible_for_context`.
-- Owner decision 5A: whether node `p_name` (spec `p_spec`) may ever run
-- `p_job`, whatever it has free. Any job but an agent's, yes; an agent
-- job needs spawn-hc, agent runtime 2 and its engine's pool, and, when
-- unattended, the jail and its namespace sandbox, or else, attended, is
-- its operator's node's only.
-- Phase 2A: an agent job that carries a task's context pack (its
-- `inputs.context_digest` names the pack published for it) needs
-- `versions["context-pack"] = '1'` as well, so a node older than Phase 2A
-- at agent runtime 2 receives only the jobs that carry none: a contracted
-- task's records would never reach the workspace its agent reads there.
-- R3 P1 #3: the os/arch platform clauses apply to EVERY job kind, evaluated
-- through spawn_node_effective_holds (labels-derived for default workers),
-- and run here BEFORE the gw_beat `limit 32` candidate cut so an
-- incompatible worker never sees the job, never starves later jobs and
-- never receives a bogus need_sync for os/arch.
create or replace function spawn_node_admits(p_name text, p_spec jsonb, p_job spawn_remote_jobs)
returns boolean language sql immutable as $$
    select (p_job.kind <> 'agent' or coalesce(
               -- #400 engine identifier grammar: the capacity key suffix is
               -- built from this value, so it must be a bounded safe token
               -- (replaces the old fixed engine allowlist). PR #450 wraps the
               -- whole agent clause in outer parentheses so the os/arch
               -- effective_holds clauses below bind for EVERY job kind.
               (p_job.spec #>> '{inputs,engine}') ~ '^[a-z0-9][a-z0-9_-]{0,31}$'
           and coalesce(p_spec #>> '{versions,spawn-hc}', '') <> ''
           and coalesce(p_spec #>> '{versions,agent-runtime}', '') = '2'
           -- Phase 2A: a job carrying a task's context pack goes only to a
           -- node that unpacks one. A node at agent runtime 2 that does not
           -- still runs every job that carries none.
           and (p_job.spec #>> '{inputs,context_digest}' is null
                or coalesce(p_spec #>> '{versions,context-pack}', '') = '1')
           and coalesce((p_spec -> 'capacities_total'
                         ->> ('agent_' || (p_job.spec #>> '{inputs,engine}')))::bigint, 0) > 0
           and case when p_job.attended_on is null
                    then coalesce(p_spec #>> '{versions,agent-jail}', '') <> ''
                         and coalesce(p_spec -> 'labels', '[]'::jsonb) ? 'sandbox:namespace'
                    else p_job.attended_on = p_name end, false))
       and (not (p_job.requires ? 'os')
            or (spawn_node_effective_holds(p_spec) ->> 'os')
               is not distinct from (p_job.requires ->> 'os'))
       and (not (p_job.requires ? 'arch')
            or (spawn_node_effective_holds(p_spec) ->> 'arch')
               is not distinct from (p_job.requires ->> 'arch'))
$$;

create or replace function spawn_node_place(
    p_name text, p_spec jsonb, p_avail jsonb, p_warm text[], p_load1 bigint,
    p_job spawn_remote_jobs, out o_cost jsonb, out o_rank bigint[]
) language plpgsql immutable as $$
declare
    v_engine text := p_job.spec #>> '{inputs,engine}';
    v_pool   text := case when p_job.kind = 'agent' then 'agent_' || v_engine else 'gate_sandbox' end;
    v_total  bigint := greatest(coalesce((p_spec -> 'capacities_total' ->> v_pool)::bigint, 0), 1);
    v_cores  bigint := greatest(coalesce((p_spec #>> '{resources_total,cores}')::bigint, 1), 1);
begin
    if not coalesce(p_job.requires <@ spawn_node_effective_holds(p_spec), false) then
        return;
    end if;
    if not spawn_node_admits(p_name, p_spec, p_job) then
        return;
    end if;
    o_cost := p_job.cost;
    if not spawn_node_fits(p_avail, o_cost) then                        -- W1: spill L0 -> L1
        -- Only a positive L0 charge, never onto an L1 one (a zero L0 key
        -- must not replace it).
        if not coalesce(case when jsonb_typeof(o_cost -> 'tmpfs_mb') = 'number'
                                  and not (o_cost ? 'scratch_mb')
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
    o_rank := array[
        case when o_cost ? 'scratch_mb' then 1 else 0 end,               -- L0 before L1
        case when p_job.base_commit is null or p_job.base_commit = any(p_warm) then 0 else 1 end,
        -least(1000 * coalesce((p_avail ->> v_pool)::bigint, 0) / v_total,  -- slot headroom (per mille)
               greatest(0, 1000 - coalesce(p_load1, 0) / v_cores)),         -- CPU headroom (per mille)
        -coalesce((p_avail ->> 'tmpfs_mb')::bigint, 0)];                 -- most L0 left
end $$;

create or replace function spawn_node_gw_beat(
    p_node_id text, p_boot_id text, p_seq bigint, p_beat jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_ttl_ms bigint := 30000;
    v_grace_ms bigint := 30000;
    c_max_grants constant integer := 2;
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
    v_new_boot boolean := false;
    v_held jsonb;
    v_pending jsonb;
    v_keep text[];
    v_renewed jsonb;
    v_fenced jsonb;
    v_acked jsonb;
    v_need_spec boolean;
    v_avail jsonb;
    v_job spawn_remote_jobs;
    v_cost jsonb;
    v_rank bigint[];
    v_warm text[];
    v_load1 bigint;
    c_defer_ms constant bigint := 10000;
    c_fresh_ms constant bigint := 15000;
    -- R2: an offer reservation (and an `upgrading` beat) stays authoritative
    -- for this long. A slot older than the TTL is treated as stale and does
    -- not block another node; the sweep's lost window (30 s default) clears
    -- the slot explicitly once a node is recorded lost.
    c_offer_ttl_ms constant bigint := 180000;
    v_grants jsonb := '[]'::jsonb;
    v_granted integer := 0;
    v_need_sync jsonb := '{}'::jsonb;
    v_facts jsonb := '[]'::jsonb;
    v_release jsonb;
    v_rel spawn_node_release;
    -- R3 P1#1: progress-gated offer liveness and the release-scoped
    -- per-node cooldown map (node_id -> expiry_ms).
    v_progress boolean := false;
    v_holder_progress boolean := false;
    v_cooldowns jsonb := '{}'::jsonb;
begin
    perform spawn_lock_migrate_shared();
    select coalesce(p.lease_ttl_ms, 30000), coalesce(p.grace_ms, 30000)
      into v_ttl_ms, v_grace_ms
      from (values (1)) as d(id)
      left join spawn_node_failover_policy p on p.id = d.id;
    select * into v_n from spawn_node_state where node_id = p_node_id for update;
    if not found or v_n.status = 'pending' then
        return jsonb_build_object('ok', false, 'error', 'unknown_node', 'server_time_ms', v_now);
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return jsonb_build_object('ok', false, 'error', 'revoked', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_boot_id is null or p_boot_id !~ '^[0-9a-f]{32}$' or p_seq is null or p_seq < 1
       or jsonb_typeof(p_beat) is distinct from 'object' or not spawn_node_beat_valid(p_beat) then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    v_load1 := (p_beat ->> 'load1_milli')::bigint;
    v_warm := coalesce(array(select jsonb_array_elements_text(
                  case when jsonb_typeof(p_beat -> 'warm_bases') = 'array'
                       then p_beat -> 'warm_bases' else '[]'::jsonb end)), '{}');
    -- A boot id's first 16 hex digits are the node's persistent boot counter.
    if v_n.boot_id is null or left(p_boot_id, 16) > left(v_n.boot_id, 16) then
        v_new_boot := true;
    elsif p_boot_id <> v_n.boot_id then
        return jsonb_build_object('ok', false, 'error', 'stale_boot', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    elsif p_seq <= v_n.beat_seq then
        return jsonb_build_object('ok', false, 'error', 'replay', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;

    v_held := case when jsonb_typeof(p_beat -> 'leases') = 'array' then p_beat -> 'leases'
                   else '[]'::jsonb end;
    v_pending := case when jsonb_typeof(p_beat -> 'lease_results_pending') = 'array'
                      then p_beat -> 'lease_results_pending' else '[]'::jsonb end;

    -- A finished job whose result waits here: no longer fenced by its lease.
    -- Once `result_pending`, subsequent live heartbeats still listing it in
    -- `lease_results_pending` extend grace monotonically up to a hard cap of
    -- `max(v_grace_ms, 180000)` ms past `lease_expires_ms` so large (<= 32 MiB)
    -- uploads finish while a silent/wedged node still fences on schedule.
    update spawn_remote_jobs j
       set state = 'result_pending',
           grace_until_ms = case
               when j.state = 'leased' then v_now + v_grace_ms
               else greatest(
                   coalesce(j.grace_until_ms, v_now + v_grace_ms),
                   least(
                       v_now + v_grace_ms,
                       coalesce(j.lease_expires_ms, v_now) + greatest(v_grace_ms, 180000)
                   )
               )
           end
     where j.node_id = p_node_id and j.state in ('leased', 'result_pending')
       and exists (select 1 from jsonb_array_elements(v_pending) r
                    where r ->> 'job_id' = j.job_id
                      and r ->> 'lease_epoch' = j.lease_epoch::text);

    if v_new_boot then
        -- The process that held them is gone: fenced at once, no TTL wait.
        v_facts := v_facts || spawn_node_fence(p_node_id, v_n.name, array['leased'], null, null,
                                               'boot_id_changed', false);
    else
        -- A lease granted by an earlier answer that this (later) beat does
        -- not hold, at its epoch: the answer never arrived. Given back, the
        -- attempt too.
        select coalesce(array_agg(j.job_id), '{}') into v_keep
          from spawn_remote_jobs j
         where j.node_id = p_node_id and j.state = 'leased'
           and exists (select 1 from jsonb_array_elements(v_held) r
                        where r ->> 'job_id' = j.job_id
                          and r ->> 'lease_epoch' = j.lease_epoch::text);
        update spawn_remote_jobs j set grant_seq = null
         where j.node_id = p_node_id and j.state = 'leased' and j.job_id = any(v_keep)
           and j.grant_seq is not null;
        if exists (select 1 from spawn_remote_jobs j
                    where j.node_id = p_node_id and j.state = 'leased'
                      and not (j.job_id = any(v_keep))) then
            v_facts := v_facts || spawn_node_fence(p_node_id, v_n.name, array['leased'], v_keep,
                                                   null, 'grant_lost', true);
        end if;
    end if;

    with renewed as (
        update spawn_remote_jobs j
           set lease_expires_ms = v_now + v_ttl_ms
         where j.node_id = p_node_id and j.state = 'leased'
           and exists (select 1 from jsonb_array_elements(v_held) r
                        where r ->> 'job_id' = j.job_id
                          and r ->> 'lease_epoch' = j.lease_epoch::text)
        returning j.job_id, j.lease_epoch)
    select coalesce(jsonb_agg(jsonb_build_object('job_id', job_id, 'lease_epoch', lease_epoch)
                              order by job_id), '[]'::jsonb)
      into v_renewed from renewed;

    -- What the node holds and the ledger does not: it must stop and drop it.
    select coalesce(jsonb_agg(jsonb_build_object('job_id', r ->> 'job_id',
                                                 'lease_epoch', r -> 'lease_epoch',
                                                 'reason', 'not_held')), '[]'::jsonb)
      into v_fenced
      from jsonb_array_elements(v_held || v_pending) r
     where not exists (select 1 from spawn_remote_jobs j
                        where j.job_id = r ->> 'job_id' and j.node_id = p_node_id
                          and j.lease_epoch::text = r ->> 'lease_epoch'
                          and j.state in ('leased', 'result_pending', 'completed'));
    select coalesce(jsonb_agg(jsonb_build_object('job_id', r ->> 'job_id',
                                                 'lease_epoch', r -> 'lease_epoch')), '[]'::jsonb)
      into v_acked
      from jsonb_array_elements(v_pending) r
     where exists (select 1 from spawn_remote_jobs j
                    where j.job_id = r ->> 'job_id' and j.node_id = p_node_id
                      and j.lease_epoch::text = r ->> 'lease_epoch' and j.state = 'completed');

    v_need_spec := v_n.spec_sha256 is distinct from (p_beat ->> 'spec_sha256');

    -- Grants: at most two an answer, each within what the node says is free
    -- (L0, or spilled to L1), to a ready node (not draining, nothing
    -- unready). SKIP LOCKED: two nodes beating at once never wait on, nor
    -- share, a job. 32 candidates, of the jobs this node may run at all
    -- (5A, before the limit): agent jobs pinned to another node, or needing
    -- what this node has not, never starve the ones behind them.
    if not v_n.drained and not v_n.degraded and not v_need_spec and spawn_node_ready(p_beat) then
        v_avail := spawn_node_avail(p_beat);
        for v_job in
            select j.* from spawn_remote_jobs j
             where j.state = 'queued' and j.cell_id = v_n.cell_id
               and not (p_node_id = any(j.excluded_nodes))
               -- PR #400 recovery/pin dispatch: a job carrying target_node_id
               -- is only eligible for the pinned node (name-or-id resolved to
               -- the node id by the CLI/recovery wrapper before enqueue).
               and (j.spec ->> 'target_node_id' is null
                    or j.spec ->> 'target_node_id' = p_node_id)
               -- AR-5B/AR-5C generalized engine capability + sandbox gate
               -- (includes the #400 engine-identifier grammar predicate).
               and spawn_node_admits(v_n.name, v_n.spec, j)
             order by j.priority desc, j.enqueued_at_ms
             for update skip locked
             limit 32
        loop
            exit when v_granted >= c_max_grants;
            if not (v_job.requires <@ spawn_node_effective_holds(v_n.spec)) then
                -- need_registry_sync and its kin: never leased until held.
                -- Strip the static platform keys: os/arch are derived from
                -- spec.labels by spawn_node_effective_holds (and matched in
                -- spawn_node_admits before the limit), so the spawn-node
                -- syncer only receives syncable holds (registry, web_lock,
                -- toolchain, pg).
                if v_need_sync = '{}'::jsonb then
                    v_need_sync := v_job.requires - 'os' - 'arch';
                end if;
                continue;
            end if;
            select p.o_cost, p.o_rank into v_cost, v_rank
              from spawn_node_place(v_n.name, v_n.spec, v_avail, v_warm, v_load1, v_job) p;
            continue when v_cost is null;
            -- Leave the job, for a short while, to a node that ranks strictly
            -- better. The other nodes' rows are read without a lock (the lock
            -- order above: this node's row, then jobs).
            if v_now - v_job.enqueued_at_ms < c_defer_ms and exists (
                   select 1 from spawn_node_state o
                    cross join lateral spawn_node_place(o.name, o.spec, spawn_node_avail(o.beat),
                                                        o.warm_bases,
                                                        (o.beat ->> 'load1_milli')::bigint,
                                                        v_job) q
                    where o.cell_id = v_n.cell_id and o.status = 'active'
                      and o.node_id <> p_node_id
                      and not o.drained and not o.degraded and o.last_beat_ms >= v_now - c_fresh_ms
                      and o.spec_sha256 is not distinct from (o.beat ->> 'spec_sha256')
                      and spawn_node_ready(o.beat) and not (o.node_id = any(v_job.excluded_nodes))
                      and q.o_rank < v_rank) then
                continue;
            end if;
            select coalesce(jsonb_object_agg(a.key,
                       a.value::bigint - coalesce((v_cost ->> a.key)::bigint, 0)), '{}'::jsonb)
              into v_avail from jsonb_each_text(v_avail) a;
            update spawn_remote_jobs j
               set state = 'leased', node_id = p_node_id, boot_id = p_boot_id,
                   holders = case when p_node_id = any(j.holders) then j.holders
                                  else array_append(j.holders, p_node_id) end,
                   lease_epoch = j.lease_epoch + 1, lease_expires_ms = v_now + v_ttl_ms,
                   leased_at_ms = v_now, grant_seq = p_seq, attempts = j.attempts + 1,
                   grace_until_ms = null
             where j.job_id = v_job.job_id
            returning j.* into v_job;
            v_granted := v_granted + 1;
            -- The grant carries the chosen cost: the node routes by its key
            -- (`tmpfs_mb` L0, `scratch_mb` L1). A spill at placement is not
            -- stored, so a requeued job may land on L0 elsewhere.
            v_grants := v_grants || jsonb_build_object(
                'job_id', v_job.job_id, 'lease_epoch', v_job.lease_epoch, 'kind', v_job.kind,
                'cost', v_cost, 'spec', v_job.spec, 'attempt', v_job.attempts,
                'needs_baseline', v_job.base_commit is not null
                    and not (v_job.base_commit = any(v_warm)));
        end loop;
    end if;

    update spawn_node_state
       set boot_id = p_boot_id,
           boot_seen_ms = case when v_new_boot then v_now else boot_seen_ms end,
           beat_seq = p_seq, seq_hi = greatest(seq_hi, p_seq), last_beat_ms = v_now,
           beat = p_beat, lost_recorded = false,
           warm_bases = v_warm
     where name = v_n.name;

    -- Issue #350 R2/R3 offer rule with an ATOMIC fleet slot. This node's
    -- beat row was persisted just above, so its own fresh `upgrade` block is
    -- visible to every predicate below. The singleton ledger row is locked
    -- FOR UPDATE: concurrent beats first lock their own distinct node rows
    -- and then serialize on this row; under READ COMMITTED the loser's
    -- `select ... for update` re-reads the winner's committed reservation.
    -- Sequential beats persist the same columns, so the guarantee covers
    -- both races and ordinary ordering.
    -- Fast-path read without FOR UPDATE when this beat is already on the
    -- active release SHA, holds no slot, is not upgrading, and no slot TTL
    -- has expired; avoids global singleton serialization on steady beats.
    v_progress := coalesce(
        jsonb_typeof(p_beat -> 'upgrade') = 'object'
        and (p_beat -> 'upgrade' ->> 'state') = 'upgrading'
        and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$',
        false
    );
    select * into v_rel from spawn_node_release r where r.id = 1;
    if found
       and (v_rel.offer_node_id is distinct from p_node_id
            and not (case when v_progress then (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq else false end)
            and spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha)
            and (v_rel.offer_node_id is null
                 or v_rel.offer_seq is distinct from v_rel.seq
                 or v_rel.offer_at_ms is null
                 or v_now - v_rel.offer_at_ms < c_offer_ttl_ms)) is not true then
        select * into v_rel from spawn_node_release r where r.id = 1 for update;
        if found then
        -- Reconcile a slot held by THIS node against the progress its
        -- just-persisted beat reports: reaching the target SHA (success) or
        -- a valid rolled_back for the reserved seq releases the slot.
        if v_rel.offer_node_id = p_node_id
           and v_rel.offer_seq = v_rel.seq then
            if spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha)
               or (jsonb_typeof(p_beat -> 'upgrade') = 'object'
                   and (p_beat -> 'upgrade' ->> 'state') = 'rolled_back'
                   and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                   and (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq) then
                update spawn_node_release r
                   set offer_node_id = null, offer_seq = null, offer_at_ms = null
                 where r.id = 1;
                v_rel.offer_node_id := null;
                v_rel.offer_seq := null;
                v_rel.offer_at_ms := null;
            end if;
        end if;

        -- R3 P1#1: does THIS beat report active matching upgrade progress
        -- for the live seq? The exact wire state is
        -- `upgrade.state = 'upgrading'` (spawn-node-proto UpgradeState) and
        -- the seq uses the same 1..=16-digit guard as beat validation.
        -- ONLY this progress may advance offer_at_ms: an ordinary heartbeat
        -- from the reserved holder (a legacy node that claims the offer but
        -- ignores `release`) must not refresh the TTL, or the 180 s slot
        -- never expires and upgrade-capable nodes are starved forever.
        v_progress := jsonb_typeof(p_beat -> 'upgrade') = 'object'
            and (p_beat -> 'upgrade' ->> 'state') = 'upgrading'
            and (p_beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
            and (p_beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq;

        -- R3 P1#1: an aged current-seq slot whose holder has no FRESH
        -- matching upgrading progress expires into a release-scoped
        -- per-node cooldown. The old holder is recorded for one more TTL
        -- (so a legacy node beating first after expiry cannot immediately
        -- re-claim ahead of a capable node), the triplet is freed, and
        -- cooldown entries at or past v_now are pruned. A holder that IS
        -- actively upgrading this seq keeps the slot; the progress branch
        -- below extends its timestamp instead.
        if v_rel.offer_node_id is not null
           and v_rel.offer_seq = v_rel.seq
           and v_rel.offer_at_ms is not null
           and v_now - v_rel.offer_at_ms >= c_offer_ttl_ms then
            select exists (
                select 1 from spawn_node_state o
                 where o.node_id = v_rel.offer_node_id
                   and o.status = 'active'
                   and not o.lost_recorded
                   and o.beat -> 'upgrade' ->> 'state' = 'upgrading'
                   and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                   and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq
                   and o.last_beat_ms >= v_now - c_offer_ttl_ms
            ) into v_holder_progress;
            if not v_holder_progress then
                select coalesce(jsonb_object_agg(k, val), '{}'::jsonb)
                  into v_cooldowns
                  from jsonb_each(coalesce(v_rel.offer_cooldowns, '{}'::jsonb)) e(k, val)
                 where (val #>> '{}') ~ '^[0-9]+$'
                   and (val #>> '{}')::bigint > v_now;
                v_cooldowns := v_cooldowns
                    || jsonb_build_object(v_rel.offer_node_id, v_now + c_offer_ttl_ms);
                update spawn_node_release r
                   set offer_node_id = null,
                       offer_seq = null,
                       offer_at_ms = null,
                       offer_cooldowns = v_cooldowns
                 where r.id = 1;
                v_rel.offer_node_id := null;
                v_rel.offer_seq := null;
                v_rel.offer_at_ms := null;
                v_rel.offer_cooldowns := v_cooldowns;
            end if;
        end if;

        -- R3 P1#1: a matching `upgrading` beat is real upgrade progress. It
        -- alone refreshes the reservation timestamp (retaining the slot)
        -- and clears the beating node's cooldown entry (a progress beat
        -- proves the node is upgrade-capable). This runs after the expiry
        -- reconciliation, so a backdated slot held by the progressing node
        -- is extended rather than cooled.
        if v_progress then
            select coalesce(jsonb_object_agg(k, val), '{}'::jsonb)
              into v_cooldowns
              from jsonb_each(v_rel.offer_cooldowns) e(k, val)
             where k <> p_node_id;
            update spawn_node_release r
               set offer_at_ms = case
                       when r.offer_node_id = p_node_id and r.offer_seq = r.seq
                       then v_now else r.offer_at_ms end,
                   offer_cooldowns = v_cooldowns
             where r.id = 1;
            v_rel.offer_cooldowns := v_cooldowns;
            if v_rel.offer_node_id = p_node_id and v_rel.offer_seq = v_rel.seq then
                v_rel.offer_at_ms := v_now;
            end if;
        end if;

        -- Evaluate the offer. All gates must hold:
        --   (a) an asset exists for this node's canonical platform;
        --   (b) the reported build SHA is not the release target;
        --   (c) no LIVE, FRESH node beat reports `upgrading` for THIS seq
        --       (R2 P1#2: lost/revoked nodes, stale upgrading beats and a
        --       newer release seq no longer wedge the rollout);
        --   (d) no node reports `rolled_back` for THIS seq (the per-release
        --       circuit breaker; a new monotonic seq recovers);
        --   (e) no FRESH reservation is held by a DIFFERENT live node — the
        --       explicit one-slot claim that closes the concurrent race
        --       before either racer persists `upgrading`. A slot held by
        --       this same node does not block (it is re-offered; R3 stops
        --       refreshing its timestamp on ordinary beats);
        --   (f) R3 P1#1: this node has no ACTIVE cooldown for the release
        --       unless its beat reports matching upgrade progress (the
        --       progress branch above already cleared its entry).
        select jsonb_build_object('seq', v_rel.seq, 'tag', v_rel.tag,
                                  'build_sha', v_rel.build_sha, 'assets', v_rel.assets)
          into v_release
          from (select 1) as guard
         where v_rel.assets ? spawn_node_platform(v_n.spec -> 'labels')
           and not spawn_build_sha_same(p_beat ->> 'build_sha', v_rel.build_sha)
           and not exists (select 1 from spawn_node_state o
                            where o.beat -> 'upgrade' ->> 'state' = 'upgrading'
                              and o.status = 'active'
                              and not o.lost_recorded
                              and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                              and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq
                              and o.last_beat_ms >= v_now - c_offer_ttl_ms)
           and not exists (select 1 from spawn_node_state o
                            where o.beat -> 'upgrade' ->> 'state' = 'rolled_back'
                              and (o.beat -> 'upgrade' ->> 'seq') ~ '^[0-9]{1,16}$'
                              and (o.beat -> 'upgrade' ->> 'seq')::bigint = v_rel.seq)
           and not exists (select 1 from spawn_node_release h
                            where h.id = 1
                              and h.offer_node_id is not null
                              and h.offer_seq = h.seq
                              and h.offer_at_ms >= v_now - c_offer_ttl_ms
                              and h.offer_node_id <> p_node_id
                              and exists (select 1 from spawn_node_state o
                                            where o.node_id = h.offer_node_id
                                              and o.status = 'active'
                                              and not o.lost_recorded
                                              and o.last_beat_ms >= v_now - c_offer_ttl_ms))
           and (v_progress
                or not (coalesce(v_rel.offer_cooldowns ->> p_node_id, '') ~ '^[0-9]+$'
                        and (v_rel.offer_cooldowns ->> p_node_id)::bigint > v_now));

        -- Atomic claim / same-holder re-offer. The singleton row lock held
        -- since the SELECT FOR UPDATE makes this check-then-write serial
        -- with every other beat; exactly one node per seq can arm the slot.
        if v_release is not null then
            if v_rel.offer_node_id is distinct from p_node_id
               or v_rel.offer_seq is distinct from v_rel.seq then
                -- Fresh claim (an empty slot, an expired-and-cooled slot, a
                -- lost/revoked-cleared slot or a new seq): arm the triplet
                -- at v_now and drop the claimer's cooldown entry — a
                -- successful claim is itself a cooldown reset.
                update spawn_node_release
                   set offer_node_id = p_node_id,
                       offer_seq = v_rel.seq,
                       offer_at_ms = v_now,
                       offer_cooldowns = v_rel.offer_cooldowns - p_node_id
                 where id = 1;
                v_rel.offer_node_id := p_node_id;
                v_rel.offer_seq := v_rel.seq;
                v_rel.offer_at_ms := v_now;
                v_rel.offer_cooldowns := v_rel.offer_cooldowns - p_node_id;
            else
                -- Same holder + same seq on an ordinary beat: the answer
                -- still carries `release` (the guard passed), but the
                -- reservation timestamp is NOT advanced. Only the
                -- `v_progress` branch refreshes offer_at_ms; otherwise a
                -- release-ignoring legacy holder would re-arm the TTL on
                -- every heartbeat and stall the rollout indefinitely.
                null;
            end if;
        end if;
        end if;
    end if;

    -- Rows are done: the recorded transitions, under the append lock, last.
    if v_n.lost_recorded then
        v_facts := v_facts || jsonb_build_array(jsonb_build_object(
            'name', v_n.name, 'type', 'node.back',
            'fields', jsonb_build_object('node_id', p_node_id, 'down_ms', v_now - v_n.last_beat_ms)));
    end if;
    -- Readiness, recorded only when it changes.
    if coalesce(v_n.beat -> 'unready_reasons', '[]'::jsonb)
           is distinct from coalesce(p_beat -> 'unready_reasons', '[]'::jsonb)
       or (coalesce(v_n.beat ->> 'state', '') = 'draining')
           is distinct from (coalesce(p_beat ->> 'state', '') = 'draining') then
        v_facts := v_facts || jsonb_build_array(jsonb_build_object(
            'name', v_n.name,
            'type', case when spawn_node_ready(p_beat) then 'node.ready' else 'node.unready' end,
            'fields', jsonb_build_object(
                'node_id', p_node_id,
                'unready_reasons', coalesce(p_beat -> 'unready_reasons', '[]'::jsonb),
                'mem_avail_bytes', p_beat -> 'mem_avail_bytes',
                'ephemeral_ram_budget_bytes', p_beat -> 'ephemeral_ram_budget_bytes')));
    end if;
    select v_facts || coalesce(jsonb_agg(jsonb_build_object(
               'name', v_n.name, 'type', 'remote_job.leased',
               'fields', jsonb_build_object('job_id', g ->> 'job_id', 'lease_epoch', g -> 'lease_epoch',
                                            'kind', g ->> 'kind', 'node_id', p_node_id,
                                            'cost', g -> 'cost'),
               'key', 'remote_job:' || (g ->> 'job_id') || ':' || (g ->> 'lease_epoch') || ':leased')),
               '[]'::jsonb)
      into v_facts from jsonb_array_elements(v_grants) g;
    perform spawn_node_events(v_facts);

    return jsonb_build_object(
        'ok', true, 'pubkey', v_pub, 'name', v_n.name, 'server_time_ms', v_now,
        -- 5 s busy or idle: an idle node must lease newly queued work well
        -- inside the 30 s default queue wait, even with ±20% node jitter.
        'next_beat_ms', 5000,
        'lease_ttl_s', v_ttl_ms / 1000, 'need_spec', v_need_spec, 'need_sync', v_need_sync,
        'renewed', v_renewed, 'fenced', v_fenced, 'acked_results', v_acked,
        'grants', v_grants, 'drain', v_n.drained)
        -- Absent key (not a null) when no offer: the golden heartbeat answer
        -- and old-node parsers stay byte/shape stable.
        || case when v_release is not null
                then jsonb_build_object('release', v_release)
                else '{}'::jsonb end;
end $$;

-- 3 of 4. POST /node/v1/spec: the node's labels, totals and what it holds.
create or replace function spawn_node_gw_spec(
    p_node_id text, p_boot_id text, p_spec_sha256 text, p_spec jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
begin
    perform spawn_lock_migrate_shared();
    select * into v_n from spawn_node_state where node_id = p_node_id for update;
    if not found or v_n.status = 'pending' then
        return jsonb_build_object('ok', false, 'error', 'unknown_node', 'server_time_ms', v_now);
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return jsonb_build_object('ok', false, 'error', 'revoked', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_spec_sha256 is null or p_spec_sha256 !~ '^[0-9a-f]{64}$'
       or jsonb_typeof(p_spec) is distinct from 'object' or octet_length(p_spec::text) > 65536 then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if v_n.boot_id is distinct from p_boot_id then
        return jsonb_build_object('ok', false, 'error', 'beat_first', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if v_n.spec_sha256 is not distinct from p_spec_sha256 then
        return jsonb_build_object('ok', true, 'changed', false, 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    update spawn_node_state
       set spec_sha256 = p_spec_sha256, spec = p_spec, spec_at_ms = v_now
     where name = v_n.name;
    perform spawn_node_events(jsonb_build_array(jsonb_build_object(
        'name', v_n.name, 'type', 'node.spec_registered',
        'fields', jsonb_build_object('node_id', p_node_id, 'spec_sha256', p_spec_sha256,
                                     'holds', p_spec -> 'holds', 'labels', p_spec -> 'labels'),
        'key', 'node:' || p_node_id || ':spec:' || p_spec_sha256 || ':' || v_n.boot_id)));
    return jsonb_build_object('ok', true, 'changed', true, 'pubkey', v_pub, 'server_time_ms', v_now);
end $$;

-- 4 of 4. POST /node/v1/jobs/<job_id>/result: the fenced completion. True
-- when this call, or an identical earlier one, completed the job. The node
-- row is read FOR SHARE first (the lock order): a result never completes
-- beside a revoke of its node, and waits out a beat of it.
create or replace function spawn_node_gw_result(
    p_node_id text, p_job_id text, p_lease_epoch bigint, p_result jsonb
) returns boolean language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_done boolean;
    v_name text;
    v_kind text;
begin
    if jsonb_typeof(p_result) is distinct from 'object'
       or coalesce(p_result ->> 'result_sha256', '') !~ '^[0-9a-f]{64}$'
       or coalesce(p_result ->> 'log_sha256', '') !~ '^[0-9a-f]{64}$'
       or coalesce(p_result ->> 'log_bytes', '') !~ '^[0-9]{1,8}$'
       or coalesce(p_result ->> 'exit_code', '0') !~ '^-?[0-9]{1,9}$'
       -- The epoch the result names, when it names one, is the call's.
       or (p_result ? 'lease_epoch'
           and (jsonb_typeof(p_result -> 'lease_epoch') is distinct from 'number'
                or (p_result ->> 'lease_epoch') <> p_lease_epoch::text)) then
        return false;
    end if;
    perform spawn_lock_migrate_shared();
    select n.name into v_name from spawn_node_state n
     where n.node_id = p_node_id and n.status = 'active'
       for share;
    if v_name is null then
        return false;
    end if;
    update spawn_remote_jobs
       set state = 'completed', finished_at_ms = v_now,
           exit_code = (p_result ->> 'exit_code')::integer,
           -- Stamped with its epoch, named or not (an IPC result may omit
           -- it): collection, GC and a retry read it there.
           result = p_result || jsonb_build_object('lease_epoch', p_lease_epoch),
           result_sha256 = p_result ->> 'result_sha256',
           log_sha256 = p_result ->> 'log_sha256', log_bytes = (p_result ->> 'log_bytes')::bigint,
           lease_expires_ms = null, grace_until_ms = null
     where job_id = p_job_id and lease_epoch = p_lease_epoch
       and state in ('leased', 'result_pending')
       and node_id = p_node_id
       -- An agent's return (its bundle and report) comes from an agent job only.
       and (kind = 'agent' or not (p_result ? 'agent_return'))
    returning true, kind into v_done, v_kind;
    if v_done then
        perform spawn_node_events(jsonb_build_array(jsonb_build_object(
            'name', v_name, 'type', 'remote_job.completed',
            'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', p_lease_epoch,
                                         'kind', v_kind, 'node_id', p_node_id,
                                         'exit_code', p_result -> 'exit_code',
                                         'seconds', p_result -> 'seconds',
                                         'result_sha256', p_result ->> 'result_sha256'),
            'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':completed')));
        return true;
    end if;
    -- A retry of the result stored (its answer lost): acknowledged, also
    -- once judged valid or kept moved the epoch past it (the stored
    -- result names the epoch it was sent at).
    return spawn_node_gw_result_preflight(p_node_id, p_job_id, p_lease_epoch,
                                          p_result ->> 'result_sha256') = 'acked';
end $$;

-- What a result of node `p_node_id` for `p_job_id` at `p_lease_epoch`,
-- its metadata line hashing to `p_result_sha256`, comes to, read only: the
-- gateway asks before it takes spool room or writes a file.
--   'acked'    the node (active) completed the job at that epoch with this
--              very result, judged since or not: answered as it was;
--   'accept'   the node (active) holds that epoch's lease (leased or
--              result_pending): stored, then completed;
--   'conflict' the node (active) completed that epoch with another
--              result: refused, its body checked first (no file written);
--   'fenced'   anything else (the lease moved, a W3 spill requeued the job,
--              another node, no such job, a node not active): refused.
-- A completed row is found at the epoch its result is stamped with (never
-- the one a judging moved it to: that epoch was never a lease's, fenced); a
-- row completed before results were stamped, at its own.
create or replace function spawn_node_gw_result_preflight(
    p_node_id text, p_job_id text, p_lease_epoch bigint, p_result_sha256 text
) returns text language sql stable security definer as $$
    select case
             when not exists (select 1 from spawn_node_state n
                               where n.node_id = p_node_id and n.status = 'active')
               then 'fenced'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id
                             and coalesce(j.result ->> 'lease_epoch', j.lease_epoch::text)
                                 = p_lease_epoch::text
                             and j.node_id = p_node_id and j.state = 'completed'
                             and j.result_sha256 = p_result_sha256)
               then 'acked'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id and j.lease_epoch = p_lease_epoch
                             and j.node_id = p_node_id
                             and j.state in ('leased', 'result_pending'))
               then 'accept'
             when exists (select 1 from spawn_remote_jobs j
                           where j.job_id = p_job_id
                             and coalesce(j.result ->> 'lease_epoch', j.lease_epoch::text)
                                 = p_lease_epoch::text
                             and j.node_id = p_node_id and j.state = 'completed')
               then 'conflict'
             else 'fenced'
           end $$;

-- 5 of 5. POST /node/v1/agent-events: local-fusion incremental agent.observed
-- ingest pushed by an active enrolled spawn-node host. Authoritatively binds
-- the terminal address prefix `<node_name>/<p_terminal>` and strips any
-- forged `managed_session_id`, guaranteeing node isolation on `spawn_events`.
--
-- Redaction contract (N4): this gateway-only entrypoint relies on its Rust
-- callers (`spawn-node-gateway` and `serve/ipc/node.rs`) to invoke
-- `spawn_core::redact::redact_event` before passing `p_payload`.
-- Drained nodes (N5): `v_n.drained = true` is intentionally allowed here;
-- drain stops new job leases while letting active terminals flush tail events.
--
-- AR-5C: a terminal named after an `agent` job this node holds or held
-- (the control plane sends `inputs.terminal = job_id`) is that job's
-- execution: its events carry `execution_id = 'exec_' || job_id` (an
-- execution id as every reader of the log parses it), and the payload's
-- `usage` entries (`model.usage`, one per model call, keyed as the entry
-- that carried it) are recorded under it, so the cost fold finds the job's
-- task. They are source `usage`, the entries `observer`: an observation's
-- key never shadows a usage record's, nor the reverse. A usage record's
-- `message_id` is the job's (`remote:<job_id>:<message_id>`): a call of
-- one job never merges into another job's, or a local session's, in the
-- fold. Usage of a terminal that is no job's is dropped, counted.
create or replace function spawn_node_gw_agent_events(
    p_node_id text, p_boot_id text, p_terminal text, p_payload jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_pub text;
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
    select * into v_n from spawn_node_state where node_id = p_node_id for share;
    if not found or v_n.status = 'pending' then
        return jsonb_build_object('ok', false, 'error', 'unknown_node', 'server_time_ms', v_now);
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return jsonb_build_object('ok', false, 'error', 'revoked', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_boot_id is null or p_boot_id !~ '^[0-9a-f]{32}$' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if v_n.boot_id is null then
        return jsonb_build_object('ok', false, 'error', 'beat_first', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_boot_id <> v_n.boot_id then
        return jsonb_build_object('ok', false, 'error', 'stale_boot', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;

    if coalesce(p_terminal, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    v_address := v_n.name || '/' || p_terminal;
    if coalesce(v_n.name, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$'
       or octet_length(v_address) > 256 then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    -- The job this terminal runs (an agent's terminal is its job), when
    -- this node holds it or ever held it: `holders` keeps a node whose
    -- lease was fenced or requeued (W3), so its late usage still lands
    -- under the job's execution; `excluded_nodes` a holder from before
    -- `holders`.
    select 'exec_' || j.job_id into v_execution from spawn_remote_jobs j
     where j.job_id = p_terminal and j.kind = 'agent'
       and (j.node_id = p_node_id or p_node_id = any(j.holders)
            or p_node_id = any(j.excluded_nodes));
    if p_payload is null or jsonb_typeof(p_payload) is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    v_events := p_payload -> 'events';
    if v_events is null or jsonb_typeof(v_events) is distinct from 'array' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    v_received := jsonb_array_length(v_events);
    if v_received > 200 then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    -- The usage entries: at most 200 `model.usage` events, each with the
    -- members spawn_cost_record reads (a message id and a model of 1 to 256
    -- bytes without a control character, as a key is: the cost fold keys
    -- `remote:<terminal>:<message id>` in a B-tree; integer time and token
    -- counts), keyed as the events are.
    v_usage := coalesce(p_payload -> 'usage', '[]'::jsonb);
    if (case when jsonb_typeof(v_usage) = 'array' then jsonb_array_length(v_usage) > 200
             else true end) then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    for v_ev in select value from jsonb_array_elements(v_usage) loop
        v_key := v_ev ->> 'source_event_id';
        v_detail := v_ev #> '{kind,detail}';
        if jsonb_typeof(v_ev) is distinct from 'object'
           or jsonb_typeof(v_ev -> 'source_event_id') is distinct from 'string'
           or coalesce(v_key, '') = '' or octet_length(v_key) > 256
           or v_key ~ '[\x01-\x1f\x7f-\x9f]'
           or jsonb_typeof(v_ev -> 'kind') is distinct from 'object'
           or coalesce(v_ev #>> '{kind,name}', '') <> 'model.usage'
           or jsonb_typeof(v_detail) is distinct from 'object'
           or jsonb_typeof(v_detail -> 'message_id') is distinct from 'string'
           or coalesce(v_detail ->> 'message_id', '') = ''
           or octet_length(v_detail ->> 'message_id') > 256
           or (v_detail ->> 'message_id') ~ '[\x01-\x1f\x7f-\x9f]'
           or jsonb_typeof(v_detail -> 'model') is distinct from 'string'
           or coalesce(v_detail ->> 'model', '') = ''
           or octet_length(v_detail ->> 'model') > 256
           or (v_detail ->> 'model') ~ '[\x01-\x1f\x7f-\x9f]'
           or exists (select 1 from unnest(array['at_ms', 'input_tokens', 'output_tokens',
                                                 'cache_write_tokens', 'cache_read_tokens']) m
                       where jsonb_typeof(v_detail -> m) is distinct from 'number'
                          or (v_detail -> m)::text !~ '^[0-9]{1,16}$') then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
    end loop;

    for v_ev in select value from jsonb_array_elements(v_events) loop
        if jsonb_typeof(v_ev) is distinct from 'object' then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
        v_key := v_ev ->> 'source_event_id';
        v_kind := v_ev -> 'kind';
        if coalesce(v_key, '') = '' or octet_length(v_key) > 256
           or v_key ~ '[\x01-\x1f\x7f-\x9f]' then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
        if v_kind is null
           or jsonb_typeof(v_kind) is distinct from 'object'
           or coalesce(v_kind ->> 'name', '') <> 'agent.observed'
           or jsonb_typeof(v_kind -> 'detail') is distinct from 'object' then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
    end loop;

    v_slug := coalesce(
        nullif(lower(regexp_replace(left(v_address, 16), '[^A-Za-z0-9_-]', '_', 'g')), ''),
        'term'
    );
    v_hash16 := left(encode(sha256(convert_to(v_address, 'UTF8')), 'hex'), 16);
    v_agent := 'agent_term_' || v_slug || '_' || v_hash16;
    v_session := 'session_term_' || v_slug || '_' || v_hash16;

    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));

    for v_ev in select value from jsonb_array_elements(v_events) loop
        v_detail := ((v_ev -> 'kind' -> 'detail') - 'managed_session_id')
            || jsonb_build_object('terminal_address', v_address);
        v_ev_kind := jsonb_set(v_ev -> 'kind', '{detail}', v_detail, true);

        select a.out_id, a.out_inserted
          into v_ev_id, v_inserted
          from spawn_append_trusted(
              v_agent,
              v_session,
              v_execution,
              'observer',
              v_ev ->> 'source_event_id',
              v_ev_kind
          ) a;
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
              from spawn_append_trusted(
                       v_agent, v_session, v_execution, 'usage', v_ev ->> 'source_event_id',
                       jsonb_set(v_ev -> 'kind', '{detail,message_id}',
                                 to_jsonb('remote:' || p_terminal || ':'
                                          || (v_ev #>> '{kind,detail,message_id}')))) a;
            if v_inserted then
                v_usage_inserted := v_usage_inserted + 1;
            end if;
        end loop;
    end if;

    return jsonb_build_object(
        'ok', true,
        'pubkey', v_pub,
        'server_time_ms', v_now,
        'terminal_address', v_address,
        'agent_id', v_agent,
        'session_id', v_session,
        'received', v_received,
        'inserted', v_inserted_count,
        'deduplicated', v_dedup_count,
        'latest_event_id', v_latest_id,
        'execution_id', v_execution,
        'usage_inserted', v_usage_inserted,
        'usage_dropped', v_usage_dropped
    );
end $$;

-- 6 of 7. CAS sync authorization (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/...`):
-- verifies enrolled active boot_id and that `(p_node_id, p_lease_epoch)` currently owns `p_job_id`.
-- `p_write` distinguishes write vs read intent while both currently enforce active lease ownership.
create or replace function spawn_node_gw_cas_auth(
    p_node_id text, p_boot_id text, p_job_id text, p_lease_epoch bigint, p_write boolean
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_j spawn_remote_jobs;
    v_pub text;
    v_base_oid text;
    v_roots jsonb := '[]'::jsonb;
begin
    perform spawn_lock_migrate_shared();
    select * into v_n from spawn_node_state where node_id = p_node_id for share;
    if not found or v_n.status = 'pending' then
        return jsonb_build_object('ok', false, 'error', 'unknown_node', 'server_time_ms', v_now);
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return jsonb_build_object('ok', false, 'error', 'revoked', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if coalesce(p_boot_id, '') !~ '^[0-9a-f]{32}$'
       or coalesce(p_job_id, '') = ''
       or p_lease_epoch is null or p_lease_epoch <= 0
       or p_write is null then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if v_n.boot_id is null then
        return jsonb_build_object('ok', false, 'error', 'beat_first', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_boot_id <> v_n.boot_id then
        return jsonb_build_object('ok', false, 'error', 'stale_boot', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    select j.* into v_j from spawn_remote_jobs j where j.job_id = p_job_id;
    if not found
       or v_j.node_id is distinct from p_node_id
       or v_j.lease_epoch is distinct from p_lease_epoch
       or v_j.state not in ('leased', 'result_pending') then
        return jsonb_build_object('ok', false, 'error', 'lease_fenced', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;

    -- PR#399 R2 P1 #5: the job-scoped CAS grant roots. The gateway combines
    -- these ledger-declared roots with the digests this node has uploaded in
    -- this process and expands each root's Merkle closure before authorizing
    -- `have`/GET. Every candidate is regex-filtered to canonical sha256 ids;
    -- the set covers spec-embedded snapshots, the job's base-commit snapshot,
    -- all five checkpoint digest columns, and the same three categories for
    -- a parent job named by `recovered_from_job_id` (cross-host recovery).
    v_base_oid := coalesce(nullif(btrim(v_j.spec ->> 'base_commit'), ''), v_j.base_commit);
    select coalesce(jsonb_agg(distinct d), '[]'::jsonb) into v_roots
      from (
        select d from (
            select unnest(array[
                v_j.spec ->> 'base_snapshot',
                v_j.spec ->> 'snapshot',
                v_j.spec #>> '{workspace,snapshot}',
                v_j.spec #>> '{checkpoint,snapshot_digest}',
                v_j.spec #>> '{checkpoint,context_bundle_digest}',
                v_j.spec #>> '{checkpoint,transcript_tail_digest}',
                v_j.spec #>> '{inputs,base_snapshot}',
                v_j.spec #>> '{inputs,snapshot}',
                v_j.spec #>> '{inputs,workspace,snapshot}',
                v_j.spec #>> '{inputs,checkpoint,snapshot_digest}',
                v_j.spec #>> '{inputs,checkpoint,context_bundle_digest}',
                v_j.spec #>> '{inputs,checkpoint,transcript_tail_digest}'
            ]) as d
        ) spec_roots
         where d ~ '^sha256:[0-9a-f]{64}$'
        union
        select s.id
          from spawn_snapshots s
         where v_base_oid ~ '^[0-9a-f]{40}$'
           and s.git_oid = v_base_oid
        union
        select c.snapshot_digest from spawn_remote_checkpoints c where c.job_id = p_job_id
        union
        select c.tree_digest from spawn_remote_checkpoints c where c.job_id = p_job_id
        union
        select c.parent_snapshot_digest from spawn_remote_checkpoints c where c.job_id = p_job_id
        union
        select c.context_bundle_digest from spawn_remote_checkpoints c where c.job_id = p_job_id
        union
        select c.transcript_tail_digest from spawn_remote_checkpoints c where c.job_id = p_job_id
        union
        select d from (
            select unnest(array[
                pj.spec ->> 'base_snapshot',
                pj.spec ->> 'snapshot',
                pj.spec #>> '{workspace,snapshot}',
                pj.spec #>> '{checkpoint,snapshot_digest}',
                pj.spec #>> '{checkpoint,context_bundle_digest}',
                pj.spec #>> '{checkpoint,transcript_tail_digest}',
                pj.spec #>> '{inputs,base_snapshot}',
                pj.spec #>> '{inputs,snapshot}',
                pj.spec #>> '{inputs,workspace,snapshot}',
                pj.spec #>> '{inputs,checkpoint,snapshot_digest}',
                pj.spec #>> '{inputs,checkpoint,context_bundle_digest}',
                pj.spec #>> '{inputs,checkpoint,transcript_tail_digest}'
            ]) as d
            from spawn_remote_jobs pj
           where pj.job_id = v_j.spec ->> 'recovered_from_job_id'
        ) parent_spec_roots
         where d ~ '^sha256:[0-9a-f]{64}$'
        union
        select ps.id
          from spawn_remote_jobs pj
          join spawn_snapshots ps
            on ps.git_oid = coalesce(nullif(btrim(pj.spec ->> 'base_commit'), ''), pj.base_commit)
         where pj.job_id = v_j.spec ->> 'recovered_from_job_id'
           and coalesce(nullif(btrim(pj.spec ->> 'base_commit'), ''), pj.base_commit)
               ~ '^[0-9a-f]{40}$'
        union
        select pc.snapshot_digest from spawn_remote_checkpoints pc
         where pc.job_id = v_j.spec ->> 'recovered_from_job_id'
        union
        select pc.tree_digest from spawn_remote_checkpoints pc
         where pc.job_id = v_j.spec ->> 'recovered_from_job_id'
        union
        select pc.parent_snapshot_digest from spawn_remote_checkpoints pc
         where pc.job_id = v_j.spec ->> 'recovered_from_job_id'
        union
        select pc.context_bundle_digest from spawn_remote_checkpoints pc
         where pc.job_id = v_j.spec ->> 'recovered_from_job_id'
        union
        select pc.transcript_tail_digest from spawn_remote_checkpoints pc
         where pc.job_id = v_j.spec ->> 'recovered_from_job_id'
    ) authorized(d);

    -- PR#399 R5 P1-3: canonical projected git OIDs for the authorized roots
    -- that already have a ledger row. The gateway resolves checkpoint OIDs
    -- 1:1 with CasMerkleStore's projection, but an authoritative
    -- spawn_snapshots.git_oid row (e.g. a host-landed main or a prior
    -- checkpoint) wins over recursive projection so the journal entry and
    -- the ledger never disagree. Only canonical 40-hex OIDs are exported.
    return jsonb_build_object(
        'ok', true, 'pubkey', v_pub, 'server_time_ms', v_now,
        'authorized_roots', v_roots,
        'known_snapshot_oids', coalesce((
            select jsonb_object_agg(s.id, s.git_oid)
              from spawn_snapshots s
             where s.git_oid ~ '^[0-9a-f]{40}$'
               and s.id in (select jsonb_array_elements_text(v_roots))
        ), '{}'::jsonb)
    );
end $$;

-- 7 of 7. POST /node/v1/jobs/<job_id>/checkpoint: verify-then-commit durable workspace checkpoint
-- fenced by `(p_node_id, p_lease_epoch)`, idempotent on `idempotency_key` and monotone in `turn_seq`.
create or replace function spawn_node_gw_checkpoint(
    p_node_id text, p_boot_id text, p_job_id text, p_lease_epoch bigint, p_checkpoint jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_j spawn_remote_jobs;
    v_existing spawn_remote_checkpoints;
    v_pub text;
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
    -- PR#399 R6 P1-3: optional exact parent-digest list of the projected
    -- Git commit and the canonical snapshot id the ref ledger must name.
    v_snapshot_parents jsonb;
    v_parents text[];
    v_ref_snapshot text;
    v_inserted_snapshot text;
    -- Scalar projections of an existing spawn_snapshots row. Do NOT declare
    -- `spawn_snapshots%rowtype` here: this function is created before the
    -- spawn_snapshots table DDL later in schema.sql, and %rowtype resolves
    -- the relation at CREATE FUNCTION time (body DML is late-bound).
    v_existing_id text;
    v_existing_git_oid text;
    v_existing_tree text;
    v_existing_parents text[];
    -- PR#399 R7 P1-1: the canonical row's lifecycle state. A checkpoint that
    -- canonicalizes onto a `collected` snapshot must fail with 55000 (the
    -- same `snapshot % is %, not live` contract as spawn_ref_cas) so the
    -- checkpoint insert and its ref ledger writes roll back together.
    v_existing_state text;
begin
    perform spawn_lock_migrate_shared();
    select * into v_n from spawn_node_state where node_id = p_node_id for share;
    if not found or v_n.status = 'pending' then
        return jsonb_build_object('ok', false, 'error', 'unknown_node', 'server_time_ms', v_now);
    end if;
    v_pub := encode(v_n.pubkey, 'base64');
    if v_n.status = 'revoked' then
        return jsonb_build_object('ok', false, 'error', 'revoked', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if coalesce(p_boot_id, '') !~ '^[0-9a-f]{32}$'
       or coalesce(p_job_id, '') = ''
       or p_lease_epoch is null or p_lease_epoch <= 0 then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if v_n.boot_id is null then
        return jsonb_build_object('ok', false, 'error', 'beat_first', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_boot_id <> v_n.boot_id then
        return jsonb_build_object('ok', false, 'error', 'stale_boot', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    if p_checkpoint is null or jsonb_typeof(p_checkpoint) is distinct from 'object'
       or coalesce(p_checkpoint ->> 'turn_seq', '') !~ '^[0-9]{1,16}$' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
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
    -- PR#399 R5 P1-3 / R6 P1-4: the gateway projects the canonical Git OID
    -- 1:1 with CasMerkleStore and carries it on every checkpoint. R6 makes
    -- it mandatory and strictly 40-hex: the old `substr(snapshot, 8, 40)`
    -- fallback projected a sha256 prefix that is not a Git OID and could
    -- collide with a real one in `spawn_snapshots.git_oid` canonicalization.
    v_git_oid := nullif(btrim(p_checkpoint ->> 'git_oid'), '');
    -- R6 P1-3: optional JSON array of the checkpoint commit's exact parent
    -- snapshot digests (the gateway ClosureGraph parents). Absent/null falls
    -- back to the single `parent_snapshot_digest` column below.
    v_snapshot_parents := p_checkpoint -> 'snapshot_parents';
    if v_turn_seq < 1
       or coalesce(v_snapshot, '') !~ '^sha256:[0-9a-f]{64}$'
       or coalesce(v_tree, '') !~ '^sha256:[0-9a-f]{64}$'
       or (v_parent is not null and v_parent !~ '^sha256:[0-9a-f]{64}$')
       or (v_bundle is not null and v_bundle !~ '^sha256:[0-9a-f]{64}$')
       or (v_tail is not null and v_tail !~ '^sha256:[0-9a-f]{64}$')
       or coalesce(v_git_oid, '') !~ '^[0-9a-f]{40}$'
       or coalesce(v_src_ev, '') = '' or octet_length(v_src_ev) > 256
       or coalesce(v_idem, '') = '' or octet_length(v_idem) > 256
       or v_reason not in ('periodic', 'pre_drain', 'preempt', 'turn_end', 'final', 'manual') then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;
    -- Validate the optional parents array shape element-by-element before
    -- any ledger write: a non-array, a non-string element or a malformed
    -- digest is a client bad_request.
    -- R6b polish: an explicit JSON `"snapshot_parents": null` arrives as the
    -- jsonb null value (a real jsonb value, NOT SQL NULL), so the old
    -- `is not null` guard entered the array branch and rejected it as
    -- bad_request. Compare against `'null'::jsonb` exactly like the
    -- `delta_bytes` guard below; JSON null then falls through to the same
    -- scalar-parent / empty-array fallback as an absent key (per the
    -- contract comment on `v_snapshot_parents` above).
    if v_snapshot_parents is not null and v_snapshot_parents <> 'null'::jsonb then
        if jsonb_typeof(v_snapshot_parents) <> 'array'
           or exists (
               select 1
                 from jsonb_array_elements(v_snapshot_parents) as e
                where jsonb_typeof(e) <> 'string'
                   or (e #>> '{}') !~ '^sha256:[0-9a-f]{64}$'
           ) then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
        select coalesce(array_agg(value #>> '{}' order by ordinality), '{}'::text[])
          into v_parents
          from jsonb_array_elements(v_snapshot_parents) with ordinality as e(value, ordinality);
    else
        v_parents := case when v_parent is null then '{}'::text[] else array[v_parent] end;
    end if;
    if p_checkpoint ? 'delta_bytes' and (p_checkpoint -> 'delta_bytes') <> 'null'::jsonb then
        if coalesce(p_checkpoint ->> 'delta_bytes', '') !~ '^[0-9]{1,16}$' then
            return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                      'server_time_ms', v_now);
        end if;
        v_delta := (p_checkpoint ->> 'delta_bytes')::bigint;
    end if;

    select j.* into v_j from spawn_remote_jobs j where j.job_id = p_job_id for update;
    if not found
       or v_j.node_id is distinct from p_node_id
       or v_j.lease_epoch is distinct from p_lease_epoch
       or v_j.state not in ('leased', 'result_pending') then
        return jsonb_build_object('ok', false, 'error', 'lease_fenced', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;

    select c.* into v_existing
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id and c.idempotency_key = v_idem;
    if found then
        -- PR#399 R2 P1 #6: an idempotency key identifies one exact checkpoint
        -- submission. Compare EVERY persisted metadata field with NULL-safe
        -- `is not distinct from` (missing optional JSON fields arrive as SQL
        -- NULL exactly like the nullable columns); any drift is a conflict the
        -- gateway maps to a signed 409 `idempotency_conflict` (PR#399 R3 F6).
        -- The answer carries `pubkey` so the gateway's verify-then-commit
        -- callback can sign it.
        if v_existing.lease_epoch is not distinct from p_lease_epoch
           and v_existing.turn_seq is not distinct from v_turn_seq
           and v_existing.snapshot_digest is not distinct from v_snapshot
           and v_existing.tree_digest is not distinct from v_tree
           and v_existing.parent_snapshot_digest is not distinct from v_parent
           and v_existing.context_bundle_digest is not distinct from v_bundle
           and v_existing.transcript_tail_digest is not distinct from v_tail
           and v_existing.native_session_id is not distinct from v_native
           and v_existing.source_event_id is not distinct from v_src_ev
           and v_existing.reason is not distinct from v_reason
           and v_existing.summary is not distinct from v_summary
           and v_existing.delta_bytes is not distinct from v_delta then
            return jsonb_build_object(
                'ok', true, 'dedup', true,
                'recorded_at_ms', v_existing.recorded_at_ms,
                'pubkey', v_pub, 'server_time_ms', v_now
            );
        end if;
        return jsonb_build_object(
            'ok', false, 'error', 'idempotency_conflict',
            'pubkey', v_pub, 'server_time_ms', v_now
        );
    end if;

    select coalesce(max(c.turn_seq), 0) into v_max_seq
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id and c.lease_epoch = p_lease_epoch;
    if v_turn_seq <= v_max_seq then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'pubkey', v_pub,
                                  'server_time_ms', v_now);
    end if;

    insert into spawn_remote_checkpoints (
        job_id, lease_epoch, turn_seq, node_id, snapshot_digest, tree_digest,
        parent_snapshot_digest, context_bundle_digest, transcript_tail_digest,
        native_session_id, source_event_id, idempotency_key, reason, summary,
        delta_bytes, recorded_at_ms
    ) values (
        p_job_id, p_lease_epoch, v_turn_seq, p_node_id, v_snapshot, v_tree,
        v_parent, v_bundle, v_tail,
        v_native, v_src_ev, v_idem, v_reason, v_summary,
        v_delta, v_now
    );

    -- PR#399 R2 P1 #2: pin this checkpoint's recovery graph in the D6 ref
    -- ledger so persistent GC cannot collect the snapshot/tree/file blobs or
    -- the bundle/tail recovery blobs. The checkpoint row's five digest
    -- columns are additionally advertised as extra GC blob roots by
    -- `PostgresStore::list_remote_checkpoint_gc_roots`. These direct
    -- security-definer writes bypass the owner-only `spawn_snapshot_record` /
    -- `spawn_ref_cas` wrappers (the gateway role may not call them); the
    -- snapshot guard trigger only governs UPDATE/DELETE, so the INSERT is
    -- accepted. Everything runs in this transaction: a later failure rolls
    -- the checkpoint and its GC roots back together.
    v_project := coalesce(
        nullif(btrim(v_j.spec #>> '{inputs,workspace,repo}'), ''),
        nullif(btrim(v_j.spec -> 'workspace' ->> 'repo'), ''),
        '_remote_checkpoints'
    );
    -- PR#399 R6 P1-3: canonicalize the checkpoint snapshot row with the
    -- same three-step rule as `spawn_snapshot_record`. The wire
    -- `v_snapshot` is the gateway's V1 commit-projection digest; the same
    -- Git commit content may already be recorded under a different digest
    -- (a host-landed V2 commit object has different SHA-256 framing but the
    -- same git_oid/tree/parents). The ref row and journal must name the
    -- canonical id (`v_ref_snapshot`); the checkpoint row keeps the
    -- gateway's own `v_snapshot`. A content collision raises 23505, which
    -- the gateway maps to a store backend error.
    -- PR#399 R7 P1-1: take the same snapshot-canonicalization advisory xact
    -- lock as spawn_ref_cas / spawn_ref_land_main / spawn_snapshot_mark_collected
    -- immediately before touching spawn_snapshots. The lock is held to commit,
    -- so the conflict selects below and the remote-ckpt ref writes are
    -- serialized against a concurrent live -> collected transition: a row that
    -- mark_collected commits first is observed `collected` and rejected with
    -- 55000 instead of anchoring a dead snapshot.
    perform pg_advisory_xact_lock(1399957360);
    insert into spawn_snapshots (id, git_oid, tree, parents, project, state, created_at_ms)
    values (
        v_snapshot,
        v_git_oid,
        v_tree,
        v_parents,
        v_project,
        'live',
        v_now
    )
    on conflict do nothing
    returning id into v_inserted_snapshot;

    if v_inserted_snapshot is not null then
        v_ref_snapshot := v_inserted_snapshot;
    else
        select id, git_oid, tree, parents, state
          into v_existing_id, v_existing_git_oid, v_existing_tree, v_existing_parents,
               v_existing_state
          from spawn_snapshots
         where id = v_snapshot;
        if found then
            if v_existing_git_oid = v_git_oid
               and v_existing_tree = v_tree
               and v_existing_parents is not distinct from v_parents then
                if v_existing_state <> 'live' then
                    raise exception 'snapshot % is %, not live',
                        v_existing_id, v_existing_state using errcode = '55000';
                end if;
                v_ref_snapshot := v_existing_id;
            else
                raise exception 'checkpoint snapshot % is recorded already with different content',
                    v_snapshot using errcode = '23505';
            end if;
        else
            select id, tree, parents, state
              into v_existing_id, v_existing_tree, v_existing_parents, v_existing_state
              from spawn_snapshots
             where git_oid = v_git_oid;
            if found then
                if v_existing_tree = v_tree
                   and v_existing_parents is not distinct from v_parents then
                    if v_existing_state <> 'live' then
                        raise exception 'snapshot % is %, not live',
                            v_existing_id, v_existing_state using errcode = '55000';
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
     where s.project = v_project
       and s.name = 'remote-ckpt/' || p_job_id;

    insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
    values (v_project, 'remote-ckpt/' || p_job_id, 'wip', v_ref_snapshot, v_now)
    on conflict (project, name) do update
       set snapshot = excluded.snapshot,
           kind = excluded.kind,
           updated_at_ms = excluded.updated_at_ms;

    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
    values (
        v_project, 'remote-ckpt/' || p_job_id, 'wip',
        v_old_snapshot, v_ref_snapshot, 'remote_checkpoint', v_now
    )
    returning seq into v_ref_seq;

    perform spawn_node_events(jsonb_build_array(jsonb_build_object(
        'name', v_n.name,
        'type', 'remote_job.checkpointed',
        'fields', jsonb_build_object(
            'job_id', p_job_id, 'lease_epoch', p_lease_epoch, 'turn_seq', v_turn_seq,
            'snapshot_digest', v_snapshot, 'tree_digest', v_tree, 'reason', v_reason
        ),
        'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':ckpt:' || v_turn_seq
    )));

    return jsonb_build_object(
        'ok', true, 'dedup', false,
        'recorded_at_ms', v_now,
        'pubkey', v_pub, 'server_time_ms', v_now,
        -- PR#399 R3 F2b: the gateway holds the unified refs-journal lock
        -- across this commit and appends the matching `refs.journal` entry
        -- using these exact fields, keeping PG `spawn_ref_log.seq` and the
        -- CAS journal sequence aligned for GC fence verification.
        'ref_seq', v_ref_seq,
        'ref_project', v_project,
        'ref_name', 'remote-ckpt/' || p_job_id,
        'old_snapshot', v_old_snapshot,
        -- R6 P1-3: the canonical spawn_snapshots id the ref row and log
        -- actually name (may differ from the wire snapshot_digest when the
        -- same Git content was first recorded under another digest).
        'ref_snapshot', v_ref_snapshot,
        'git_oid', v_git_oid
    );
end $$;

-- Owner side (never granted to the gateway). The level-triggered sweep, run
-- from the integrator's pass: a lease past its time waits `result_pending`
-- for the configured grace window (default 30 s), then is fenced; a node
-- silent for the configured lost window (default 30 s) is recorded lost,
-- once. The nodes it acts on are locked first, in name order, as a beat
-- locks its own node before its jobs; their jobs after; the events last.
create or replace function spawn_node_sweep() returns jsonb
language plpgsql security definer as $$
declare
    v_lost_ms bigint := 30000;
    v_grace_ms bigint := 30000;
    v_now bigint := spawn_now_ms();
    v_nodes text[];
    v_n record;
    v_waiting integer;
    v_fenced integer := 0;
    v_lost jsonb;
    v_facts jsonb := '[]'::jsonb;
    v_some jsonb;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner sweeps the nodes; % may not', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    select coalesce(p.lost_ms, 30000), coalesce(p.grace_ms, 30000)
      into v_lost_ms, v_grace_ms
      from (values (1)) as d(id)
      left join spawn_node_failover_policy p on p.id = d.id;
    select coalesce(array_agg(x.node_id order by x.name), '{}') into v_nodes
      from (select n.name, n.node_id from spawn_node_state n
             where n.node_id is not null
               and (exists (select 1 from spawn_remote_jobs j
                             where j.node_id = n.node_id
                               and ((j.state = 'leased' and j.lease_expires_ms < v_now)
                                    or (j.state = 'result_pending' and j.grace_until_ms < v_now)))
                    or (n.status = 'active' and not n.lost_recorded
                        and n.last_beat_ms < v_now - v_lost_ms))
             order by n.name
               for update of n) x;
    update spawn_remote_jobs
       set state = 'result_pending', grace_until_ms = v_now + v_grace_ms
     where state = 'leased' and lease_expires_ms < v_now and node_id = any(v_nodes);
    get diagnostics v_waiting = row_count;
    for v_n in
        select n.name, n.node_id,
               array(select j.job_id from spawn_remote_jobs j
                      where j.node_id = n.node_id and j.state = 'result_pending'
                        and j.grace_until_ms < v_now) as late
          from spawn_node_state n
         where n.node_id = any(v_nodes)
         order by n.name
    loop
        continue when cardinality(v_n.late) = 0;
        v_some := spawn_node_fence(v_n.node_id, v_n.name, array['result_pending'], null, v_n.late,
                                   'lease_expired', false);
        v_fenced := v_fenced + jsonb_array_length(v_some);
        v_facts := v_facts || v_some;
    end loop;
    with lost as (
        update spawn_node_state n set lost_recorded = true
         where n.node_id = any(v_nodes) and n.status = 'active' and not n.lost_recorded
           and n.last_beat_ms < v_now - v_lost_ms
        returning n.name, n.node_id, n.last_beat_ms)
    select coalesce(jsonb_agg(jsonb_build_object(
               'name', l.name, 'type', 'node.lost',
               'fields', jsonb_build_object('node_id', l.node_id, 'last_seen_ms', l.last_beat_ms,
                                            'silent_ms', v_now - l.last_beat_ms))
               order by l.name), '[]'::jsonb)
      into v_lost from lost l;
    -- R2 P1#1/P1#2: a node recorded lost (or already revoked) can no longer
    -- hold the atomic offer slot; release it so the next live node claims
    -- the same seq instead of waiting on the TTL.
    update spawn_node_release r
       set offer_node_id = null, offer_seq = null, offer_at_ms = null
     where r.id = 1
       and r.offer_node_id is not null
       and exists (select 1 from spawn_node_state n
                     where n.node_id = r.offer_node_id
                       and (n.status = 'revoked' or n.lost_recorded));
    perform spawn_node_events(v_facts || v_lost);
    return jsonb_build_object('waiting', v_waiting, 'fenced', v_fenced,
                              'lost', jsonb_array_length(v_lost));
end $$;

-- `spawn node enroll-token <name>`: a one-time token's digest, good at most
-- 10 minutes. Returns when it expires.
create or replace function spawn_node_enroll_token(
    p_name text, p_cell text, p_token_sha256 bytea, p_ttl_ms bigint
) returns bigint language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner enrolls a node; % may not', session_user
            using errcode = '42501';
    end if;
    if octet_length(p_token_sha256) is distinct from 32
       or p_ttl_ms is null or p_ttl_ms not between 1000 and 600000 then
        raise exception 'an enrollment token is 32 bytes of SHA-256, good for at most 10 minutes'
            using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- The name, held (as spawn_node_admin and spawn_remote_job_enqueue hold it).
    perform pg_advisory_xact_lock(1399957403, hashtext(current_schema() || '/' || p_name));
    -- A name the P1 records hold joined is another node's (spawn_node_record).
    if exists (select 1 from spawn_node_latest('node.joined', p_name, 0) j
                where not exists (select 1 from spawn_node_latest('node.removed', p_name, j.seq))) then
        raise exception 'node % is joined by `spawn node add` (spawn node remove first)', p_name
            using errcode = '23505';
    end if;
    insert into spawn_node_state (name, cell_id, enroll_token_sha256, enroll_expires_ms)
    values (p_name, coalesce(p_cell, 'c0'), p_token_sha256, v_now + p_ttl_ms)
    on conflict (name) do update
       set enroll_token_sha256 = excluded.enroll_token_sha256,
           enroll_expires_ms = excluded.enroll_expires_ms,
           cell_id = excluded.cell_id
     where spawn_node_state.status <> 'revoked';
    if not found then
        raise exception 'node % is revoked: enroll it under another name', p_name
            using errcode = '55000';
    end if;
    return v_now + p_ttl_ms;
end $$;

-- `spawn node drain|undrain|revoke <name>` of a v1 node. An undrain also
-- clears `degraded` and its strikes: the owner looked.
-- The attended agent jobs of node `p_name` (AR-5C) still queued, leased or
-- pending, dead-lettered in one step: their epoch moves once, no node holds
-- them, their finish is now (so a sweep keeps them its whole retention),
-- and the `remote_job.lease_fenced` facts (`next` `dead_letter`) are
-- returned for spawn_node_events. Called as the node is revoked, before
-- any other fence: nothing else may run them, so the task's alert comes
-- at once (agent_jobs' dead-letter alert).
create or replace function spawn_node_strand_attended(p_name text) returns jsonb
language plpgsql security definer as $$
declare
    v_facts jsonb;
begin
    perform spawn_lock_migrate_shared();
    with dead as (
        update spawn_remote_jobs j
           set lease_epoch = j.lease_epoch + 1, state = 'dead_letter',
               node_id = null, boot_id = null, lease_expires_ms = null,
               grace_until_ms = null, grant_seq = null, finished_at_ms = spawn_now_ms()
         where j.kind = 'agent' and j.attended_on = p_name
           and j.state in ('queued', 'leased', 'result_pending')
        returning j.job_id, j.lease_epoch, j.state, j.kind)
    select coalesce(jsonb_agg(jsonb_build_object(
               'name', p_name, 'type', 'remote_job.lease_fenced',
               'fields', jsonb_build_object('job_id', d.job_id, 'lease_epoch', d.lease_epoch,
                                            'reason', 'attended_node_revoked',
                                            'next', d.state, 'kind', d.kind),
               'key', 'remote_job:' || d.job_id || ':' || d.lease_epoch || ':fenced')
               order by d.job_id), '[]'::jsonb)
      into v_facts from dead d;
    return v_facts;
end $$;

create or replace function spawn_node_admin(p_name text, p_action text) returns boolean
language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_n spawn_node_state;
    v_facts jsonb := '[]'::jsonb;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner changes a node; % may not', session_user
            using errcode = '42501';
    end if;
    if p_action is null or p_action not in ('drain', 'undrain', 'revoke') then
        raise exception 'a node is drained, undrained or revoked, not %', p_action
            using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    -- The name, held: an attended job queued for it (spawn_remote_job_enqueue)
    -- commits wholly before or after this.
    perform pg_advisory_xact_lock(1399957403, hashtext(current_schema() || '/' || p_name));
    select * into v_n from spawn_node_state where name = p_name for update;
    if not found then
        raise exception 'no node is named %', p_name using errcode = 'P0002';
    end if;
    if p_action = 'drain' then
        if v_n.drained then return false; end if;
        update spawn_node_state set drained = true where name = p_name;
    elsif p_action = 'undrain' then
        if not v_n.drained and not v_n.degraded then return false; end if;
        update spawn_node_state set drained = false, degraded = false, host_fault_strikes = 0,
                                    degraded_at_ms = null, degraded_build_sha = null,
                                    degraded_spec_sha256 = null
         where name = p_name;
    else
        if v_n.status = 'revoked' then return false; end if;
        update spawn_node_state
           set status = 'revoked', revoked_at_ms = v_now, enroll_token_sha256 = null,
               enroll_expires_ms = null
         where name = p_name;
        -- R2 P1#2: the revoked node's atomic offer slot is released at once;
        -- a revoked node also returns `revoked` from every later beat.
        update spawn_node_release r
           set offer_node_id = null, offer_seq = null, offer_at_ms = null
         where r.id = 1 and r.offer_node_id = v_n.node_id;
        -- An attended agent job runs on this node alone (spawn_node_admits),
        -- and a revoked name never comes back: every one not yet run is
        -- dead-lettered first, in one step, never queued for it again; the
        -- fence then takes the node's other leases.
        v_facts := spawn_node_strand_attended(p_name);
        if v_n.node_id is not null then
            v_facts := v_facts || spawn_node_fence(v_n.node_id, p_name,
                                                   array['leased', 'result_pending'],
                                                   null, null, 'revoked', false);
        end if;
    end if;
    perform spawn_node_events(v_facts || jsonb_build_array(jsonb_build_object(
        'name', p_name,
        'type', case p_action when 'drain' then 'node.drained' when 'undrain' then 'node.undrained'
                              else 'node.revoked' end,
        'fields', jsonb_build_object('node_id', v_n.node_id))));
    return true;
end $$;

-- Controlled, auditable self-recovery of degraded nodes (PR self-heal
-- 2026-12-05, production n252): a node that took three host-fault strikes is
-- degraded and, until now, only `spawn node undrain` cleared it — even after
-- an upgrade with a fresh build_sha and healthy active/idle heartbeats with
-- strikes 0. The spawn loop/integrator calls this once per pass with the
-- cooldown from SPAWN_NODE_DEGRADED_COOLDOWN_SECS (default 900 s; tests pass
-- 0 or a small value). A degraded node recovers when:
--   A. its current beat's build_sha or spec_sha256 differs from the snapshot
--      recorded at the degradation flip (new code / config / capacity); or
--   B. the version is unchanged but the node has sent fresh, ready,
--      non-draining beats continuously for p_cooldown_ms, with no
--      `node.lost` record after degraded_at_ms (a loss+return breaks the run).
-- Each recovery clears degraded and strikes, resets the episode snapshot,
-- bumps auto_undegrade_count and emits one `node.auto_undegraded` fact on the
-- same node.recorded stream the board and the mission auto-resume signal read.
-- If the node then earns three more strikes it degrades again with a fresh
-- snapshot; the cooldown, the count and the audit event are the anti-flap
-- guard. Owner-only (the loop/integrator login).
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
        raise exception 'only the owner auto-recovers degraded nodes; % may not', session_user
            using errcode = '42501';
    end if;
    if p_cooldown_ms is null or p_cooldown_ms < 0 then
        raise exception 'the degraded-node cooldown is a non-negative number of milliseconds'
            using errcode = '22023';
    end if;
    perform spawn_lock_migrate_shared();
    for v_rec in select * from spawn_node_state where degraded = true order by name for update loop
        v_reason := null;
        -- Only an enrolled, not admin-drained node with a fresh ready beat is
        -- a candidate; pending/revoked/drained or silent nodes stay degraded.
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
        elsif v_rec.degraded_at_ms is not null
              and v_now - v_rec.degraded_at_ms >= p_cooldown_ms then
            -- Continuous online across the cooldown: a recorded loss after the
            -- degradation (a lost+back episode) breaks the healthy run.
            select exists (
                select 1 from spawn_events e
                 where e.session_id = 'session_control'
                   and e.event_name = 'node.recorded'
                   and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.lost'
                   and e.kind -> 'detail' -> 'record' ->> 'name' = v_rec.name
                   and e.recorded_at_ms > v_rec.degraded_at_ms
            ) into v_lost_after;
            if not coalesce(v_lost_after, false) then
                v_reason := 'cooldown';
            end if;
        end if;
        continue when v_reason is null;
        update spawn_node_state
           set degraded = false,
               host_fault_strikes = 0,
               degraded_at_ms = null,
               degraded_build_sha = null,
               degraded_spec_sha256 = null,
               auto_undegrade_count = auto_undegrade_count + 1,
               last_auto_undegrade_ms = v_now
         where name = v_rec.name;
        v_facts := v_facts || jsonb_build_object(
            'name', v_rec.name,
            'type', 'node.auto_undegraded',
            'fields', jsonb_build_object(
                'node_id', v_rec.node_id,
                'reason', v_reason,
                'build_sha', v_build,
                'spec_sha256', v_spec,
                'degraded_at_ms', v_rec.degraded_at_ms,
                'cooldown_ms', p_cooldown_ms,
                'auto_undegrade_count', v_rec.auto_undegrade_count + 1),
            'key', 'node:' || coalesce(v_rec.node_id, v_rec.name)
                   || ':auto_undegraded:' || v_now);
        v_recovered := v_recovered || jsonb_build_object(
            'name', v_rec.name, 'node_id', v_rec.node_id, 'reason', v_reason);
    end loop;
    perform spawn_node_events(v_facts);
    return jsonb_build_object('ok', true, 'recovered', v_recovered,
                              'count', jsonb_array_length(v_recovered));
end $$;

-- Whether `p_target` is a gateway path as `spawn_core::node_proto::
-- check_target` takes it (rule 3): `/node/v1/` then 1 to 220 of
-- `[A-Za-z0-9._:/-]`, an optional query of 1 to 200 `[A-Za-z0-9._=&-]`;
-- no `//` (the tail never starts with `/`), no `.` or `..` segment.
create or replace function spawn_node_target_ok(p_target text) returns boolean
language sql immutable as $$
    select coalesce(p_target ~ '^/node/v1/[A-Za-z0-9._:/-]{1,220}(\?[A-Za-z0-9._=&-]{1,200})?$'
                    and split_part(substr(p_target, 10), '?', 1) !~ '^/|//|(^|/)\.\.?(/|$)',
                    false) $$;

-- The integrator's enqueue. `p_job`: {job_id, kind, cell_id?, priority?,
-- judging_id?, mission_id?, task_id?, spec, requires, cost, base_commit?,
-- max_attempts?, queue_wait_ms?, attended_on?}. Returns the job's id.
-- What is wrong with agent job `p_job` (null: nothing), as agent runtime 2
-- (Go `startRuntime2`), the gateway's grant (`Grant::validate`) and the
-- ledger read it, so a job queued here is never one the gateway refuses
-- to grant: its id a terminal and an execution id's body (no `.`: the
-- ledger's events name `exec_<job_id>`); its terminal is its job (the
-- ledger ties the terminal's usage to the job by it); a workspace (`repo` a slug without `..`, `base` a
-- full commit), no `working_dir`; a known `prompt_mode`, and a non-empty
-- `resume_native_session_id` exactly under `resume`; no input but an
-- agent's (`AgentInputs`' members); the optional inputs strings, the timeouts integers below 2^53; env names only of
-- `AGENT_GRANT_ENV`, string values; `spec.requires` the holds (`registry`,
-- `web_lock`, `toolchain`, `pg`: strings) and `spec.artifact_urls` the
-- artifacts (a known role, a `sha256:` digest, an integer size, a gateway
-- path or an `https://` URL) the gateway's `JobSpec` reads; a
-- `context_digest` (a `sha256:` digest) exactly when the artifacts carry
-- one `context_pack`, of that digest and of 1 byte to 64 MiB
-- (`Grant::validate`, Track 2B); the grant
-- within 8 KiB (bounded from above by the spec's text); one slot of its
-- engine's pool; every charge (a tier's too) a positive integer below
-- 2^53; never both tiers; unattended exactly when `oneshot`, then an engine that needs no
-- operator and one tier charged; attended, never L0 (the jail's tmpfs).
create or replace function spawn_remote_agent_job_problem(p_job jsonb) returns text
language plpgsql immutable as $$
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
    v_artifacts jsonb := coalesce(nullif(p_job #> '{spec,artifact_urls}', 'null'::jsonb),
                                  '[]'::jsonb);
    c_env constant text[] := array['LANG', 'TERM', 'NO_COLOR', 'SPAWN_AGENT_MODEL',
                                   'SPAWN_EXECUTION_ID', 'SPAWN_SESSION_ID', 'SPAWN_TASK_ID',
                                   'SPAWN_MISSION_ID', 'CLAUDE_MODEL', 'ANTHROPIC_MODEL',
                                   'OPENAI_MODEL'];
begin
    if coalesce(p_job ->> 'job_id', '') !~ '^[a-z0-9][a-z0-9_-]{7,63}$' then
        return 'job_id';
    end if;
    if jsonb_typeof(v_inputs) is distinct from 'object'
       or jsonb_typeof(v_inputs -> 'engine') is distinct from 'string'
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
       or coalesce(v_repo, '') !~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$'
       or strpos(v_repo, '..') > 0
       or coalesce(v_inputs #>> '{workspace,base}', '') !~ '^[0-9a-f]{40}$' then
        return 'workspace';
    end if;
    if coalesce(v_inputs ->> 'working_dir', '') <> '' then
        return 'working_dir';
    end if;
    if coalesce(jsonb_typeof(v_inputs -> 'prompt_mode'), 'null') <> 'null'
       and (jsonb_typeof(v_inputs -> 'prompt_mode') <> 'string'
            or v_mode not in ('interactive', 'oneshot', 'resume')) then
        return 'prompt_mode';
    end if;
    if (case when v_mode = 'resume'
             then jsonb_typeof(v_inputs -> 'resume_native_session_id') is distinct from 'string'
                  or v_inputs ->> 'resume_native_session_id' = ''
             else coalesce(jsonb_typeof(v_inputs -> 'resume_native_session_id'), 'null')
                  <> 'null' end) then
        return 'resume_native_session_id';
    end if;
    -- Only an agent's members (Go `AgentGrantInputs`): a gate's (`repo`,
    -- `candidate`, ...) or any other is no agent's input.
    if exists (select 1 from jsonb_object_keys(v_inputs) as k
                where k not in ('engine', 'terminal', 'workspace', 'working_dir',
                                'prompt_mode', 'resume_native_session_id', 'initial_prompt',
                                'model', 'herdr_session', 'turn_timeout_s', 'context_digest'))
       or exists (select 1 from unnest(array['initial_prompt', 'model', 'herdr_session',
                                          'working_dir']) as f
                where coalesce(jsonb_typeof(v_inputs -> f), 'null') not in ('null', 'string'))
       or exists (select 1 from (values (v_inputs -> 'turn_timeout_s'),
                                        (p_job #> '{spec,timeout_s}')) t(v)
                   where case when coalesce(jsonb_typeof(t.v), 'null') = 'null' then false
                              when jsonb_typeof(t.v) <> 'number'
                                   or t.v::text !~ '^[0-9]{1,16}$' then true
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
                                               ('delta_bundle', 'baseline_bundle', 'controller_pack',
                                                'context_pack')
                                           or jsonb_typeof(a -> 'role') is distinct from 'string'
                                           or jsonb_typeof(a -> 'digest') is distinct from 'string'
                                           or (a ->> 'digest') !~ '^sha256:[0-9a-f]{64}$'
                                           or (case when jsonb_typeof(a -> 'size') = 'number'
                                                         and (a -> 'size')::text ~ '^[0-9]{1,16}$'
                                                    then (a -> 'size')::text::numeric
                                                         >= 9007199254740992
                                                    else true end)
                                           or jsonb_typeof(a -> 'url') is distinct from 'string'
                                           or not (case when left(a ->> 'url', 1) = '/'
                                                        then spawn_node_target_ok(a ->> 'url')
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
         where a ->> 'role' = 'context_pack')
       <> (case when v_inputs ->> 'context_digest' is null then 0 else 1 end)
       or exists (select 1 from jsonb_array_elements(v_artifacts) a
                   where a ->> 'role' = 'context_pack'
                     and ((a ->> 'digest') is distinct from (v_inputs ->> 'context_digest')
                          or (a ->> 'size')::numeric not between 1 and 67108864)) then
        return 'context_pack';
    end if;
    if octet_length(v_inputs::text) + octet_length(v_env::text) + octet_length(v_cost::text)
       + octet_length(v_requires::text) + octet_length(v_artifacts::text) + 512 > 8192 then
        return 'size';
    end if;
    if (v_cost -> ('agent_' || v_engine)) is distinct from '1'::jsonb then
        return 'engine slot';
    end if;
    if v_l0 and v_l1
       or exists (select 1 from unnest(array['tmpfs_mb', 'scratch_mb']) as k
                   where v_cost ? k
                     and case when jsonb_typeof(v_cost -> k) = 'number'
                                   and (v_cost -> k)::text ~ '^[1-9][0-9]{0,15}$'
                              then (v_cost -> k)::text::numeric >= 9007199254740992
                              else true end) then
        return 'tier';
    end if;
    -- Every pool's charge as the grant's `cost` (u64) reads it, and one a
    -- placement casts to bigint: a positive integer below 2^53. jsonb keeps
    -- a number as its numeric, so an exponent that is a whole number in
    -- range (`1e3`) is stored, and sent, as `1000`; any other (`1e-1`,
    -- `1.5e0`, `1e16`) is not of this shape.
    if (case when jsonb_typeof(v_cost) <> 'object' then true
             else exists (select 1 from jsonb_each(v_cost) e
                           where case when jsonb_typeof(e.value) = 'number'
                                           and e.value::text ~ '^[1-9][0-9]{0,15}$'
                                      then e.value::text::numeric >= 9007199254740992
                                      else true end)
             end) then
        return 'cost';
    end if;
    if v_unattended <> (coalesce(v_mode, '') = 'oneshot') then
        return 'prompt_mode';
    end if;
    if v_unattended and (v_engine not in ('claude', 'codex') or not (v_l0 or v_l1)) then
        return 'unattended';
    end if;
    if not v_unattended and v_l0 then
        return 'attended tier';
    end if;
    return null;
end $$;

create or replace function spawn_remote_job_enqueue(p_job jsonb) returns text
language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_problem text;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner queues a remote job; % may not', session_user
            using errcode = '42501';
    end if;
    if p_job ->> 'kind' = 'agent' then
        v_problem := spawn_remote_agent_job_problem(p_job);
        if v_problem is not null then
            raise exception 'agent job %: its % is not runtime 2''s', p_job ->> 'job_id', v_problem
                using errcode = '22023';
        end if;
    end if;
    perform spawn_lock_migrate_shared();
    -- An attended job for a revoked node would never run: refused. The
    -- name is held until this commits (as spawn_node_admin and
    -- spawn_node_enroll_token hold it), so a revoke, of an enrolled name or
    -- of one enrolled meanwhile, either ran first (refused here) or waits
    -- and dead-letters this job.
    if p_job ->> 'attended_on' is not null then
        perform pg_advisory_xact_lock(1399957403,
                                     hashtext(current_schema() || '/' || (p_job ->> 'attended_on')));
        if exists (select 1 from spawn_node_state n
                    where n.name = p_job ->> 'attended_on' and n.status = 'revoked') then
            raise exception 'agent job %: node % is revoked; an attended job runs on it alone',
                p_job ->> 'job_id', p_job ->> 'attended_on' using errcode = '22023';
        end if;
    end if;
    insert into spawn_remote_jobs (job_id, kind, cell_id, priority, judging_id, mission_id, task_id,
                                   spec, requires, cost, base_commit, max_attempts,
                                   enqueued_at_ms, queue_deadline_ms, attended_on)
    values (p_job ->> 'job_id', p_job ->> 'kind', coalesce(p_job ->> 'cell_id', 'c0'),
            coalesce((p_job ->> 'priority')::integer, 0), p_job ->> 'judging_id',
            (p_job ->> 'mission_id')::bigint, (p_job ->> 'task_id')::bigint,
            p_job -> 'spec', coalesce(p_job -> 'requires', '{}'::jsonb),
            coalesce(p_job -> 'cost', '{}'::jsonb), p_job ->> 'base_commit',
            coalesce((p_job ->> 'max_attempts')::integer, 2), v_now,
            v_now + coalesce((p_job ->> 'queue_wait_ms')::bigint, 30000),
            p_job ->> 'attended_on');
    return p_job ->> 'job_id';
end $$;

-- FALLBACK_LOCAL: the integrator takes back a job no node holds, at the
-- epoch it read. The same fenced compare-and-set as a node's result: one of
-- the two wins, never both.
create or replace function spawn_remote_job_take_local(p_job_id text, p_lease_epoch bigint)
returns boolean language plpgsql security definer as $$
declare
    v_done boolean;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner takes a remote job back; % may not', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    update spawn_remote_jobs
       set state = 'fallback_local', lease_epoch = lease_epoch + 1, finished_at_ms = spawn_now_ms()
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'queued'
    returning true into v_done;
    return coalesce(v_done, false);
end $$;

-- The integrator's reading of a completed job (spawn-cli gate.rs `decide`)
-- when it is the node's fault: a strike, three make it degraded (no grants
-- until `spawn node undrain`). `p_next`: 'queued' (another node, this one
-- excluded), 'fallback_local', 'dead_letter' or 'keep' (the row stays
-- completed, at the next epoch as after spawn_remote_job_valid, so
-- `remote_agent_jobs_completed` no longer lists it). A job that faulted on two nodes is the poison, not they: the
-- earlier nodes' strikes from it are given back and the job goes local
-- (gate), stays (gate_shadow) or is dead-lettered. A completion is judged
-- once: a second call for it answers ok false.
-- AR-5C, W3: a job the node's watchdog stopped for its RAM tier
-- (`tmpfs_budget_exceeded`) and queued again is spilled: its `tmpfs_mb`
-- becomes `scratch_mb` (L1, stored), it gets one more attempt, and the
-- node is not excluded (its data disk may run it).
-- Graceful drain (PR self-heal 2026-12-05, production task #8): an agent
-- job whose node cooperatively drained for a rolling upgrade/restart reports
-- `wrapper_error = 'agent_drained'` with `strike = false` and `next = queued`.
-- That is infrastructure maintenance, not the job's or the node's fault:
-- the attempt the claim consumed is refunded (`attempts - 1` on requeue),
-- the draining node is NOT appended to `excluded_nodes` (it returns active
-- after the upgrade and must still be able to take the job, including an
-- attended/pinned one), and the attended/pinned immediate dead-letter
-- shortcut does not fire. At most 6 refunds per job (`drain_refunds`) bound
-- an endless drain loop; after the cap the ordinary attempt accounting and
-- failover apply, so a repeatedly draining job still reaches dead_letter
-- instead of looping forever. Two consecutive drains of one job therefore
-- never dead-letter and the job is claimed and completed.
-- AR-5C: an agent job of a task is judged under its task's mission lock
-- (1399957402, the lock every delivery, report and publication of the
-- task takes), taken before the nodes and the job, and never while a
-- publication of the very return being judged is reserved
-- (spawn_remote_return_locks at the job's epoch): ok false, with
-- `reserved`, and nothing moves, so neither a fault nor a valid run moves
-- the epoch under a publication's commit.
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
        raise exception 'only the owner judges a remote job; % may not', session_user
            using errcode = '42501';
    end if;
    if p_next is null or p_next not in ('queued', 'fallback_local', 'dead_letter', 'keep') then
        raise exception 'a faulted job is queued, fallback_local, dead_letter or kept, not %', p_next
            using errcode = '22023';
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
    -- Every node the judging may change, first, in name order.
    perform 1 from spawn_node_state n
     where n.node_id = v_j.node_id or n.node_id = any(v_j.fault_nodes)
     order by n.name
       for update;
    select * into v_n from spawn_node_state where node_id = v_j.node_id;
    select * into v_j from spawn_remote_jobs
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'completed' for update;
    if not found or v_j.node_id = any(v_j.excluded_nodes) then
        return jsonb_build_object('ok', false);
    end if;
    if exists (select 1 from spawn_remote_return_locks l
                where l.task_id = v_j.task_id and l.job_id = v_j.job_id
                  and l.lease_epoch = v_j.lease_epoch) then
        return jsonb_build_object('ok', false, 'reserved', true);
    end if;
    v_spill := p_evidence = 'tmpfs_budget_exceeded' and p_next = 'queued'
               and coalesce(case when jsonb_typeof(v_j.cost -> 'tmpfs_mb') = 'number'
                                      and not (v_j.cost ? 'scratch_mb')
                                 then (v_j.cost ->> 'tmpfs_mb')::numeric > 0 end, false);
    v_max_attempts := v_j.max_attempts + case when v_spill then 1 else 0 end;
    -- Graceful cooperative drain (see the function header): refund the claim's
    -- attempt, bounded by c_drain_refund_cap refunds per job.
    v_drain := p_evidence = 'agent_drained' and p_next = 'queued'
               and not coalesce(p_strike, false);
    v_refund := v_drain and v_j.drain_refunds < c_drain_refund_cap;
    v_eff_attempts := v_j.attempts - case when v_refund then 1 else 0 end;
    v_poison := coalesce(p_strike, false) and cardinality(v_j.fault_nodes) >= 1
                and not (v_j.node_id = any(v_j.fault_nodes));
    if v_poison then
        update spawn_node_state n
           set host_fault_strikes = greatest(n.host_fault_strikes - 1, 0)
         where n.node_id = any(v_j.fault_nodes) and n.node_id <> v_j.node_id;
        v_next := case when v_j.kind = 'gate' then 'fallback_local'
                       when v_j.kind = 'gate_shadow' then 'keep' else 'dead_letter' end;
    elsif coalesce(p_strike, false) and v_n.name is not null then
        update spawn_node_state
           set host_fault_strikes = host_fault_strikes + 1,
               degraded = degraded or host_fault_strikes + 1 >= 3,
               -- Snapshot the degradation episode only on the false -> true
               -- flip, so auto-undegrade can tell a changed build/spec from a
               -- merely healthy-but-unchanged node (condition A vs B).
               degraded_at_ms = case when not degraded and host_fault_strikes + 1 >= 3
                                     then v_now else degraded_at_ms end,
               degraded_build_sha = case when not degraded and host_fault_strikes + 1 >= 3
                                          then beat ->> 'build_sha' else degraded_build_sha end,
               degraded_spec_sha256 = case when not degraded and host_fault_strikes + 1 >= 3
                                            then spec_sha256 else degraded_spec_sha256 end
         where name = v_n.name
        returning host_fault_strikes into v_strikes;
    end if;
    if v_next = 'queued' and v_eff_attempts >= v_max_attempts then
        v_next := case when v_j.kind = 'gate' then 'fallback_local'
                       when v_j.kind = 'gate_shadow' then 'keep' else 'dead_letter' end;
    end if;
    -- An attended job runs on its operator's node alone (spawn_node_admits):
    -- a requeue that excludes that node leaves it nowhere to run, so it is
    -- dead-lettered at once (a spill keeps the node, and stays queued).
    -- R2-3 (PR#400): an unattended job explicitly pinned to one node via
    -- `spec.target_node_id` is equally unschedulable once that pinned node is
    -- excluded by a non-spill host fault: dead-letter instead of looping in
    -- `queued` with zero eligible nodes. An unpinned unattended job carries
    -- no pin (the CLI leaves target_node_id null) and fails over to another
    -- node in its cell; a spill keeps the faulting node and stays queued.
    -- A graceful drain is the node's planned maintenance, not an exclusion:
    -- the same node returns after its upgrade and must take the job again
    -- (including an attended/pinned one), so the shortcut does not fire.
    if v_next = 'queued' and not v_spill and not v_drain
       and (v_j.attended_on is not null
            or (v_j.spec ->> 'target_node_id') = v_j.node_id) then
        v_next := 'dead_letter';
    end if;
    -- A spill is a requeue on L1, the node not excluded: the row is queued
    -- as if never run (no completion fields; `holders` keeps the node for
    -- its late usage), its own cost on L1, one attempt more.
    v_spill := v_spill and v_next = 'queued';
    update spawn_remote_jobs
       set fault_nodes = case when coalesce(p_strike, false)
                              then array_append(fault_nodes, v_j.node_id) else fault_nodes end,
           cost = case when v_spill
                       then (cost - 'tmpfs_mb') || jsonb_build_object('scratch_mb', cost -> 'tmpfs_mb')
                       else cost end,
           max_attempts = case when v_spill then v_max_attempts else max_attempts end,
           excluded_nodes = case when v_spill then excluded_nodes
                                 -- A refunded graceful drain requeues with
                                 -- the node still eligible (it returns after
                                 -- its upgrade). But when the refund cap is
                                 -- spent and this drain terminal-dead-letters
                                 -- the job, the ledger's dead-letter invariant
                                 -- (a dead job holding node_id names an
                                 -- excluded node) appends it.
                                 when v_drain and v_next = 'queued' then excluded_nodes
                                 else array_append(excluded_nodes, v_j.node_id) end,
           -- A graceful drain refunds the attempt its claim consumed; the cap
           -- stops the refund after c_drain_refund_cap drains per job.
           attempts = case when v_refund then greatest(attempts - 1, 0) else attempts end,
           drain_refunds = case when v_refund then drain_refunds + 1 else drain_refunds end,
           -- A fresh requeue with the node still eligible (an L0 spill, or a
           -- refunded graceful drain that keeps the draining node) clears the
           -- prior run's completion fields: the Rust ledger decoder rejects a
           -- `queued` row with empty excluded_nodes that still carries them.
           -- A drain that terminal-dead-letters keeps them (and appends the
           -- node to excluded_nodes above).
           finished_at_ms = case when v_spill or (v_drain and v_next = 'queued') then null else finished_at_ms end,
           exit_code = case when v_spill or (v_drain and v_next = 'queued') then null else exit_code end,
           result = case when v_spill or (v_drain and v_next = 'queued') then null else result end,
           result_sha256 = case when v_spill or (v_drain and v_next = 'queued') then null else result_sha256 end,
           log_sha256 = case when v_spill or (v_drain and v_next = 'queued') then null else log_sha256 end,
           log_bytes = case when v_spill or (v_drain and v_next = 'queued') then null else log_bytes end,
           state = case when v_next = 'keep' then state else v_next end,
           lease_epoch = lease_epoch + 1,
           node_id = case when v_next = 'queued' then null else node_id end,
           boot_id = case when v_next = 'queued' then null else boot_id end,
           grant_seq = null
     where job_id = p_job_id;
    perform spawn_node_events(jsonb_build_array(jsonb_build_object(
        'name', coalesce(v_n.name, 'unknown'), 'type', 'remote_job.host_fault',
        'fields', jsonb_build_object('job_id', p_job_id, 'lease_epoch', p_lease_epoch,
                                     'kind', v_j.kind, 'node_id', v_j.node_id,
                                     'evidence', p_evidence, 'exit_code', v_j.exit_code,
                                     'strike', coalesce(p_strike, false) and not v_poison,
                                     'strikes', v_strikes,
                                     'degraded', coalesce(v_strikes, 0) >= 3, 'poison', v_poison,
                                     'next', v_next, 'spill', v_spill,
                                     'drain', v_drain, 'drain_refund', v_refund,
                                     'drain_refunds', v_j.drain_refunds + case when v_refund then 1 else 0 end),
        'key', 'remote_job:' || p_job_id || ':' || p_lease_epoch || ':host_fault')));
    return jsonb_build_object('ok', true, 'next', v_next, 'poison', v_poison,
                              'strikes', v_strikes, 'degraded', coalesce(v_strikes, 0) >= 3);
end $$;

-- The integrator's reading of a completed job whose node gave a verdict on
-- the job's own inputs, believed or not (spawn-cli integrate/remote.rs
-- `settle`; never a rejection naming only test-database errors): the run
-- was valid, so the node's strikes go back to 0. `degraded` stays as it is
-- (only `spawn node undrain` clears it). Same lock order as
-- spawn_remote_job_fault (nodes in name order, then the job); the row stays
-- completed and its epoch moves, so a completion is judged once: a second
-- call, or a fault judging at the old epoch, answers ok false. An agent job
-- of a task is judged as spawn_remote_job_fault judges it: under the
-- task's mission lock first, and never while a publication of the return
-- is reserved (ok false, `reserved`).
create or replace function spawn_remote_job_valid(p_job_id text, p_lease_epoch bigint)
returns jsonb language plpgsql security definer as $$
declare
    v_j spawn_remote_jobs;
    v_n spawn_node_state;
    v_lock_mission bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner judges a remote job; % may not', session_user
            using errcode = '42501';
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
     where n.node_id = v_j.node_id
     order by n.name
       for update;
    select * into v_n from spawn_node_state where node_id = v_j.node_id;
    select * into v_j from spawn_remote_jobs
     where job_id = p_job_id and lease_epoch = p_lease_epoch and state = 'completed' for update;
    if not found or v_j.node_id = any(v_j.excluded_nodes) then
        return jsonb_build_object('ok', false);
    end if;
    if exists (select 1 from spawn_remote_return_locks l
                where l.task_id = v_j.task_id and l.job_id = v_j.job_id
                  and l.lease_epoch = v_j.lease_epoch) then
        return jsonb_build_object('ok', false, 'reserved', true);
    end if;
    update spawn_remote_jobs
       set lease_epoch = lease_epoch + 1,
           finished_at_ms = coalesce(finished_at_ms, spawn_now_ms())
     where job_id = p_job_id;
    if v_n.name is not null then
        update spawn_node_state set host_fault_strikes = 0 where name = v_n.name;
    end if;
    return jsonb_build_object('ok', true, 'prior_strikes', coalesce(v_n.host_fault_strikes, 0),
                              'strikes', 0);
end $$;

-- Owner-only latest durable checkpoint lookup for a remote agent job.
create or replace function spawn_remote_job_latest_checkpoint(p_job_id text)
returns jsonb language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads remote job checkpoints; % may not', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    return (
        select to_jsonb(c)
          from spawn_remote_checkpoints c
         where c.job_id = p_job_id
         order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc
         limit 1
    );
end $$;

-- Owner-only atomic task recovery: loads latest durable checkpoint, fences an
-- active prior lease so the stale holder can no longer checkpoint or mutate CAS,
-- and enqueues `p_new_job_id` carrying recovery checkpoint metadata and optional
-- `target_node_id` pin.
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
    v_problem text;
    v_effective_target text;
    -- R5-1 (PR#400): the caller's opt-in to refuse fencing a lease that is
    -- still live under the FOR UPDATE lock. Defaults false so every direct
    -- SQL caller that omits `require_lease_expired` keeps the exact R4
    -- fence behaviour.
    v_require_lease_expired boolean := false;
    -- R4-3: the resolved destination node id for the exclusion/append logic:
    -- the explicit pin when present, otherwise the unpinned attended job's
    -- operator node (read by `attended_on` name). NULL for unpinned
    -- unattended recoveries (cross-host planning always passes a pin from
    -- the CLI, but direct SQL callers may omit it).
    v_dest_node text;
    v_excluded text[];
    v_cand spawn_remote_jobs;
    v_facts jsonb := '[]'::jsonb;
    -- R10 (PR#495 R6 P1): the chain behind `p_job_id`, walked back before
    -- anything is fenced. `v_root` is the job the delivery itself named,
    -- `v_depth` how many hops are already behind this one, `v_seen` the
    -- jobs the walk passed (a cycle ends it), and `v_fan` how many
    -- predecessors one hop had (more than one is a chain nobody can
    -- read). `v_delivery_event_id` is the `task.delivered` event the
    -- chain hangs from, recorded with the successor so the reader can
    -- tell this delivery's recoveries from another delivery's.
    v_cur text;
    v_prev text;
    v_root text;
    v_seen text[];
    v_depth integer := 0;
    v_fan bigint;
    v_delivery_event_id bigint;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner recovers remote jobs; % may not', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    -- R2-1: the successor id uses the runtime-2 job-id grammar (the same
    -- predicate `spawn_remote_agent_job_problem` applies to `job_id`).
    if coalesce(p_new_job_id, '') !~ '^[a-z0-9][a-z0-9_-]{7,63}$'
       or (p_recovery_spec is not null and jsonb_typeof(p_recovery_spec) is distinct from 'object') then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    -- R3-2: the explicit target parameter, when present, is a non-empty id.
    if p_target_node_id is not null and p_target_node_id = '' then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    -- R5-1: `require_lease_expired` is a caller opt-in, not part of the
    -- persisted successor spec. A present value must be JSON null or a
    -- boolean; anything else is a bad request before the job row is locked
    -- or any write happens. Extraction happens here; the key is stripped
    -- from the merged spec below so it never reaches `spawn_remote_jobs.spec`.
    if p_recovery_spec ? 'require_lease_expired'
       and jsonb_typeof(p_recovery_spec -> 'require_lease_expired') not in ('null', 'boolean') then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;
    v_require_lease_expired := coalesce(
        (p_recovery_spec ->> 'require_lease_expired')::boolean, false
    );

    select j.* into v_old from spawn_remote_jobs j where j.job_id = p_job_id for update;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'unknown_job');
    end if;

    -- R6-1A (PR#400 R6 P1): re-sample the ledger clock ONLY AFTER the FOR
    -- UPDATE row lock is acquired. The `v_now` initializer at function entry
    -- uses volatile `spawn_now_ms()` (`clock_timestamp()`), but this call can
    -- block on the row lock behind a renewing/fencing transaction for longer
    -- than the lease's remaining lifetime. Judging
    -- `v_old.lease_expires_ms > v_now` against the pre-wait sample would
    -- falsely return `lease_still_live` for a lease that expired while this
    -- call waited. Every timestamp written below (fence `finished_at_ms`,
    -- successor `enqueued_at_ms`/`queue_deadline_ms`) likewise uses this
    -- post-lock sample. Under READ COMMITTED the locked `v_old` row is also
    -- the latest committed version (EvalPlanQual), so the guard compares the
    -- renewed/expired row against a clock taken after the wait.
    v_now := spawn_now_ms();

    -- R2-5: a job that already reached its successful terminal state is not
    -- recovered. The ledger's success state is `completed`; `succeeded` is
    -- accepted as well for callers using the CR's vocabulary.
    if v_old.state in ('completed', 'succeeded') then
        return jsonb_build_object('ok', false, 'error', 'already_succeeded');
    end if;

    -- R2-5/R3-5: single-successor idempotency. The partial unique index
    -- `spawn_remote_jobs_recovered_from_unique` is the hard guarantee; this
    -- lookup lets a lost-response retry return the canonical first successor
    -- and emit neither a second job nor a second recovery event. The full
    -- row is fetched so the dedup answer carries the successor's canonical
    -- pin and embedded recovery plan (a retry may name a different target).
    select j.* into v_existing
      from spawn_remote_jobs j
     where (j.spec ->> 'recovered_from_job_id') = p_job_id
     limit 1;
    if found then
        select c.* into v_ckpt
          from spawn_remote_checkpoints c
         where c.job_id = p_job_id
         order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc
         limit 1;
        return jsonb_build_object(
            'ok', true,
            'dedup', true,
            'old_job_id', p_job_id,
            'new_job_id', v_existing.job_id,
            'fenced_epoch', v_old.lease_epoch,
            'checkpoint', to_jsonb(v_ckpt),
            'target_node_id', v_existing.spec ->> 'target_node_id',
            'recovery_plan', coalesce(v_existing.spec -> 'recovery_plan', 'null'::jsonb)
        );
    end if;

    -- R10 (PR#495 R6 P1): a recovery chain is bounded, acyclic, single,
    -- and made of job ids nothing else ever used. Checked here, after the
    -- idempotent dedup and before anything is fenced, so every refusal
    -- below leaves `v_old` exactly as it was and writes nothing at all.
    -- The reader of the chain (`spawn_task_remote_job`) returns null
    -- rather than guess past any of these, which leaves the task waiting;
    -- refusing the recovery that would create one keeps the chain
    -- readable instead.
    if p_new_job_id = p_job_id then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'recovery_cycle');
    end if;
    -- A successor's id was never used: not by a job the ledger holds, not
    -- by either end of any recovery ever recorded, and not by any
    -- delivery. A reused id joins two chains once the first job is swept,
    -- and the reader would then walk from one delivery into another.
    if exists (select 1 from spawn_remote_jobs j where j.job_id = p_new_job_id)
       or exists (select 1 from spawn_events e
                   where e.session_id = 'session_control'
                     and e.event_name = 'node.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type'
                         = 'remote_job.recovery_enqueued'
                     and ((e.kind -> 'detail' -> 'record' ->> 'old_job_id') = p_new_job_id
                          or (e.kind -> 'detail' -> 'record' ->> 'new_job_id') = p_new_job_id))
       or exists (select 1 from spawn_events e
                   where e.session_id = 'session_control'
                     and e.event_name = 'control.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
                     and (e.kind -> 'detail' -> 'record' ->> 'remote_job') = p_new_job_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'job_id_reused');
    end if;
    -- R11 (PR#495 R7 P1): this job was recovered once already. The dedup
    -- above answers while the ledger still holds that successor; once the
    -- sweep takes its row only the record is left, and a second recovery
    -- would fork the chain where the reader cannot tell which hop is this
    -- delivery's — it would then trust neither, and the task would wait
    -- forever. Refused here, after the argument checks above and before
    -- anything is fenced, so `v_old` is left exactly as it was and the
    -- chain stays the one already recorded.
    if exists (select 1 from spawn_events e
                where e.session_id = 'session_control'
                  and e.event_name = 'node.recorded'
                  and e.kind -> 'detail' -> 'record' ->> 'type'
                      = 'remote_job.recovery_enqueued'
                  and (e.kind -> 'detail' -> 'record' ->> 'old_job_id') = p_job_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'already_recovered');
    end if;
    -- Back along the chain to the job the delivery named. Each hop's
    -- predecessors are the live row's `recovered_from_job_id` and the
    -- records of recoveries into it (scoped to this job's task where it
    -- has one) as one set, the same way the reader reads them forward: a
    -- row and a record that disagree are a chain nobody can read, not a
    -- row to be preferred.
    v_cur := p_job_id;
    v_seen := array[p_job_id];
    loop
        select count(distinct prev.old_job_id), min(prev.old_job_id)
          into v_fan, v_prev
          from (
              select j.spec ->> 'recovered_from_job_id' as old_job_id
                from spawn_remote_jobs j
               where j.job_id = v_cur
                 and (j.spec ->> 'recovered_from_job_id') is not null
              union
              select e.kind -> 'detail' -> 'record' ->> 'old_job_id'
                from spawn_events e
               where e.session_id = 'session_control'
                 and e.event_name = 'node.recorded'
                 and e.kind -> 'detail' -> 'record' ->> 'type'
                     = 'remote_job.recovery_enqueued'
                 and (e.kind -> 'detail' -> 'record' ->> 'new_job_id') = v_cur
                 and (v_old.task_id is null
                      or (e.kind -> 'detail' -> 'record' ->> 'task_id') is null
                      or (e.kind -> 'detail' -> 'record' ->> 'task_id') = v_old.task_id::text)
          ) prev
         where prev.old_job_id is not null;
        if v_fan > 1 then
            return jsonb_build_object('ok', false, 'error', 'bad_request',
                                      'problem', 'recovery_ambiguous');
        end if;
        exit when v_prev is null;
        if v_prev = any(v_seen) or p_new_job_id = any(v_seen) then
            return jsonb_build_object('ok', false, 'error', 'bad_request',
                                      'problem', 'recovery_cycle');
        end if;
        v_depth := v_depth + 1;
        -- 64 hops already behind this job would make the successor the
        -- 65th, one past what the reader walks: refused, nothing written.
        if v_depth >= 64 then
            return jsonb_build_object('ok', false, 'error', 'bad_request',
                                      'problem', 'recovery_depth');
        end if;
        v_seen := array_append(v_seen, v_prev);
        v_cur := v_prev;
    end loop;
    v_root := v_cur;
    if v_old.task_id is not null then
        select e.id into v_delivery_event_id
          from spawn_events e
         where e.session_id = 'session_control'
           and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
           and e.kind -> 'detail' -> 'record' ->> 'id' = v_old.task_id::text
           and (e.kind -> 'detail' -> 'record' ->> 'remote_job') = v_root
         order by e.id desc
         limit 1;
    end if;

    -- R2-1: only a runtime-2 agent job whose spec carries an object `inputs`
    -- can be copied into a valid successor.
    if v_old.kind is distinct from 'agent'
       or jsonb_typeof(v_old.spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;

    -- R12 (PR#495 R8 P1): this job is the one the delivery is now. The
    -- walk above reads the chain backward, one predecessor a hop, and a
    -- fork ahead of this job is invisible to it: a chain written before
    -- any of this could hold both a hop swept to the log and a live one,
    -- which the reader walking forward sees as two successors to choose
    -- between and so trusts none of. Recovering on such a chain would
    -- fence this job and queue work the collection then reads as nobody's
    -- (`spawn_task_remote_job` is null, so the return is unclaimed) while
    -- the task waits on forever. Asked of the reader itself, so the two
    -- can never disagree about which job a return belongs to, and asked
    -- before the checkpoint is read and before anything is fenced.
    if v_delivery_event_id is not null
       and spawn_task_remote_job(v_old.task_id) is distinct from p_job_id then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'recovery_ambiguous');
    end if;

    select c.* into v_ckpt
      from spawn_remote_checkpoints c
     where c.job_id = p_job_id
     order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc
     limit 1;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'no_checkpoint');
    end if;

    -- R5-1 (P1): never fence a lease a heartbeat has just renewed. The CLI
    -- samples its clock BEFORE reading the job, so a stale "expired" read can
    -- race a renewal that commits while this call waits on the row lock. Under
    -- the FOR UPDATE lock READ COMMITTED re-reads the committed renewed row
    -- (EvalPlanQual); when the caller opted in and the row is still leased to
    -- the exact checkpoint's node/epoch with a future expiry, refuse with
    -- `lease_still_live` and perform ZERO mutation: no fence, no successor,
    -- no event. The CLI converts this into a SameHostHotAdopt report. The
    -- conjunction on node_id + lease_epoch means a checkpoint from an older
    -- epoch (or another node) never blocks a legitimate failover.
    -- R6-1A (P2): `turn_seq` AND `native_session_id` are both echoed from the
    -- SAME locked `v_ckpt` row (the latest checkpoint read after the job row
    -- lock), so the CLI pairs one checkpoint's turn with its own native
    -- session id and never mixes a stale pre-lock CLI checkpoint read with a
    -- newer SQL turn_seq.
    if v_require_lease_expired
       and v_old.state = 'leased'
       and v_old.lease_expires_ms > v_now
       and v_old.node_id = v_ckpt.node_id
       and v_old.lease_epoch = v_ckpt.lease_epoch then
        return jsonb_build_object(
            'ok', false,
            'error', 'lease_still_live',
            'node_id', v_old.node_id,
            'lease_epoch', v_old.lease_epoch,
            'turn_seq', v_ckpt.turn_seq,
            'native_session_id', v_ckpt.native_session_id
        );
    end if;

    -- R3-1: build the merged successor spec and rewrite `inputs.terminal` to
    -- the NEW job id BEFORE any fencing or other write, then validate the
    -- complete successor against the same runtime-2 contract the enqueue
    -- path applies. A malformed recovery spec (`{"inputs":{}}`, non-object
    -- inputs, bad prompt_mode, ...) returns `bad_request` with the predicate
    -- reason and leaves `v_old` exactly as it was.
    v_spec := coalesce(v_old.spec, '{}'::jsonb)
              || coalesce(p_recovery_spec, '{}'::jsonb)
              || jsonb_build_object(
                  'recovered_from_job_id', p_job_id,
                  'checkpoint', to_jsonb(v_ckpt)
              );
    -- R5-1: the guard flag is control-plane only; remove it from the spec
    -- that becomes the successor row (and from any re-merged old spec).
    v_spec := v_spec - 'require_lease_expired';
    if jsonb_typeof(v_spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'inputs');
    end if;
    -- `create_if_missing = true` keeps a spec whose inputs object exists
    -- well-formed; the object guard above is what makes a missing/non-object
    -- `inputs` fail instead of corrupting the merge.
    v_spec := jsonb_set(v_spec, '{inputs,terminal}', to_jsonb(p_new_job_id), true);
    if jsonb_typeof(v_spec -> 'inputs') is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', 'inputs');
    end if;
    -- Phase 2A: a successor carries its predecessor's context pack. A
    -- contracted task's agent is given its contract and its records as a
    -- pack (`inputs.context_digest`, the pack itself among
    -- `artifact_urls`), and `spawn_node_admits` places such a job only on
    -- a node that unpacks one. A recovery spec that drops that digest, or
    -- names another, would run the recovered turn without the task's own
    -- contract: refused here, before anything is fenced and with zero
    -- mutation. A contracted task recovered with no pack at all is
    -- refused likewise, whatever its predecessor carried.
    if (v_old.spec #>> '{inputs,context_digest}') is not null
       and (v_spec #>> '{inputs,context_digest}')
           is distinct from (v_old.spec #>> '{inputs,context_digest}') then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'context_digest');
    end if;
    if v_old.task_id is not null
       and (v_spec #>> '{inputs,context_digest}') is null
       and exists (select 1 from coord_contracts c where c.task = v_old.task_id) then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'context_digest');
    end if;

    v_problem := spawn_remote_agent_job_problem(jsonb_build_object(
        'job_id', p_new_job_id,
        'kind', 'agent',
        'spec', v_spec,
        'cost', coalesce(v_old.cost, '{}'::jsonb),
        'attended_on', v_old.attended_on
    ));
    if v_problem is not null then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', v_problem);
    end if;
    -- And the pack itself is the predecessor's, whole: a recovery keeping
    -- the digest while replacing the artifact that names it (its URL, its
    -- size, another entry beside it) would have the successor fetch other
    -- bytes under the same name. Read after the predicate, which is what
    -- makes `artifact_urls` an array at all.
    if (v_old.spec #>> '{inputs,context_digest}') is not null
       and (select coalesce(jsonb_agg(a order by a), '[]'::jsonb)
              from jsonb_array_elements(
                       case when jsonb_typeof(v_spec -> 'artifact_urls') = 'array'
                            then v_spec -> 'artifact_urls' else '[]'::jsonb end) a
             where a ->> 'role' = 'context_pack')
           is distinct from
           (select coalesce(jsonb_agg(a order by a), '[]'::jsonb)
              from jsonb_array_elements(
                       case when jsonb_typeof(v_old.spec -> 'artifact_urls') = 'array'
                            then v_old.spec -> 'artifact_urls' else '[]'::jsonb end) a
             where a ->> 'role' = 'context_pack') then
        return jsonb_build_object('ok', false, 'error', 'bad_request',
                                  'problem', 'context_pack');
    end if;

    -- R3-2: the pin carried inside `p_recovery_spec` must be a JSON string
    -- (or JSON null) and non-empty; when the explicit parameter is also
    -- present the two must name the same node. The effective pin is the
    -- parameter, else the spec pin; an absent/null pin strips any stale pin
    -- inherited from the old spec so an unpinned recovery is never trapped
    -- by a predecessor's target.
    if p_recovery_spec ? 'target_node_id' then
        if jsonb_typeof(p_recovery_spec -> 'target_node_id') not in ('null', 'string')
           or (jsonb_typeof(p_recovery_spec -> 'target_node_id') = 'string'
               and (p_recovery_spec ->> 'target_node_id') = '') then
            return jsonb_build_object('ok', false, 'error', 'bad_request');
        end if;
        if p_target_node_id is not null
           and (p_recovery_spec ->> 'target_node_id') is not null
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
    -- Final contract check on the normalized spec (the pin is a top-level
    -- key the problem predicate ignores, but the merged inputs are final).
    v_problem := spawn_remote_agent_job_problem(jsonb_build_object(
        'job_id', p_new_job_id,
        'kind', 'agent',
        'spec', v_spec,
        'cost', coalesce(v_old.cost, '{}'::jsonb),
        'attended_on', v_old.attended_on
    ));
    if v_problem is not null then
        return jsonb_build_object('ok', false, 'error', 'bad_request', 'problem', v_problem);
    end if;

    -- R3-3/R4-3: the exclusion set is fixed BEFORE the fence. R4-3 first
    -- resolves an UNPINNED attended recovery's destination by the operator's
    -- `attended_on` node name with a plain read, BEFORE the exclusion set is
    -- computed, so the origin-append comparison below uses the real
    -- destination id (`v_dest_node`). The old code compared against the NULL
    -- effective pin: `NULL IS DISTINCT FROM origin` was true, so the
    -- attended operator's own origin was appended to its exclusion set and
    -- the attended gate then self-rejected with `ineligible_target` — an
    -- unpinned attended recovery could never succeed. A pinned call keeps
    -- `v_dest_node = v_effective_target`.
    if v_effective_target is null and v_old.attended_on is not null then
        select n.* into v_target from spawn_node_state n where n.name = v_old.attended_on;
    end if;
    v_dest_node := coalesce(
        v_effective_target,
        case when v_old.attended_on is not null then v_target.node_id end
    );
    v_excluded := coalesce(v_old.excluded_nodes, '{}');
    v_origin_node := v_old.node_id;
    -- A pin naming a node the old job already excludes (a prior host fault)
    -- is refused pre-write with zero mutation.
    if v_effective_target is not null and v_effective_target = any(v_excluded) then
        return jsonb_build_object('ok', false, 'error', 'ineligible_target');
    end if;
    -- Append the origin to the successor's exclusion set only when the
    -- destination is a DIFFERENT node and the origin is not already excluded.
    -- For a healthy unpinned attended recovery the destination IS the
    -- operator's origin node, so no self-exclusion is appended; the same
    -- job with an explicit pin naming that node takes the identical path.
    if v_origin_node is not null
       and v_dest_node is distinct from v_origin_node
       and not (v_origin_node = any(v_excluded)) then
        v_excluded := array_append(v_excluded, v_origin_node);
    end if;

    -- The synthetic successor row handed to the owner-5A admission
    -- predicate: new id/spec, the old cost/requires/attendance binding and
    -- the freshly computed exclusion set.
    v_cand := v_old;
    v_cand.job_id := p_new_job_id;
    v_cand.kind := 'agent';
    v_cand.spec := v_spec;
    v_cand.requires := coalesce(v_old.requires, '{}'::jsonb);
    v_cand.cost := coalesce(v_old.cost, '{}'::jsonb);
    v_cand.excluded_nodes := v_excluded;

    -- R3-2/R4-4: pre-write eligibility via PLAIN node reads (no `for update`),
    -- so the lock order stays safe against `spawn_node_gw_beat`, which locks
    -- the node row before the job rows. Every rejection below returns before
    -- the fence UPDATE; the `v_old` row lock is released at commit and the
    -- old job is untouched. R4-4: a node with `lost_recorded = true` is
    -- known-lost even while its row still says `status = 'active'`; both the
    -- pinned and the unpinned-attended gates reject it.
    if v_effective_target is not null then
        select n.* into v_target from spawn_node_state n where n.node_id = v_effective_target;
        if not found
           or v_target.status is distinct from 'active'
           or v_target.lost_recorded
           or v_target.drained
           or v_target.degraded
           or v_target.cell_id is distinct from v_old.cell_id
           or not spawn_node_admits(v_target.name, v_target.spec, v_cand) then
            return jsonb_build_object('ok', false, 'error', 'ineligible_target');
        end if;
        v_event_name := v_target.name;
    elsif v_old.attended_on is not null then
        -- An unpinned attended recovery can only land on the operator's own
        -- named node (owner decision 5A). Re-read the row here so this gate is
        -- self-contained against the final candidate/exclusion state. The
        -- `node_id = any(v_excluded)` check keeps a fault-excluded attended
        -- node rejected with `ineligible_target` and ZERO mutation (the
        -- healthy non-excluded attended node passes with NULL or explicit
        -- `p_target_node_id` alike thanks to R4-3).
        select n.* into v_target from spawn_node_state n where n.name = v_old.attended_on;
        if not found
           or v_target.status is distinct from 'active'
           or v_target.lost_recorded
           or v_target.drained
           or v_target.degraded
           or v_target.cell_id is distinct from v_old.cell_id
           or (v_target.node_id = any(v_excluded))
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
        update spawn_remote_jobs
           set state = 'cancelled',
               lease_epoch = v_fenced_epoch,
               finished_at_ms = v_now,
               node_id = null,
               boot_id = null,
               lease_expires_ms = null,
               grace_until_ms = null,
               grant_seq = null
         where job_id = p_job_id;
        v_facts := v_facts || jsonb_build_array(jsonb_build_object(
            'name', v_origin_name,
            'type', 'remote_job.lease_fenced',
            'fields', jsonb_build_object(
                'job_id', p_job_id, 'lease_epoch', v_fenced_epoch,
                'reason', 'recovered', 'next', 'cancelled', 'kind', v_old.kind
            ),
            'key', 'remote_job:' || p_job_id || ':' || v_fenced_epoch || ':fenced'
        ));
    end if;

    insert into spawn_remote_jobs (
        job_id, kind, cell_id, priority, judging_id, mission_id, task_id,
        spec, requires, cost, base_commit, excluded_nodes, max_attempts,
        enqueued_at_ms, queue_deadline_ms, attended_on
    ) values (
        p_new_job_id, 'agent', v_old.cell_id, v_old.priority, null, v_old.mission_id, v_old.task_id,
        v_spec, coalesce(v_old.requires, '{}'::jsonb), coalesce(v_old.cost, '{}'::jsonb),
        v_old.base_commit, v_excluded, v_old.max_attempts, v_now, v_now + 60000, v_old.attended_on
    );

    v_facts := v_facts || jsonb_build_array(jsonb_build_object(
        'name', v_event_name,
        'type', 'remote_job.recovery_enqueued',
        'fields', jsonb_build_object(
            'old_job_id', p_job_id, 'new_job_id', p_new_job_id,
            'target_node_id', v_effective_target, 'snapshot_digest', v_ckpt.snapshot_digest,
            'turn_seq', v_ckpt.turn_seq,
            -- What delivery this hop belongs to, so the reader walking a
            -- swept hop never follows a record of another delivery's.
            'task_id', v_old.task_id, 'delivery_event_id', v_delivery_event_id
        ),
        'key', 'remote_job:' || p_new_job_id || ':recovery'
    ));
    perform spawn_node_events(v_facts);

    return jsonb_build_object(
        'ok', true,
        'dedup', false,
        'old_job_id', p_job_id,
        'new_job_id', p_new_job_id,
        'fenced_epoch', v_fenced_epoch,
        'checkpoint', to_jsonb(v_ckpt),
        'target_node_id', v_effective_target,
        'recovery_plan', coalesce(v_spec -> 'recovery_plan', 'null'::jsonb)
    );
end $$;

-- The gateway's login (`spawn-node-gateway`): this database's
-- `spawn_node_gateway_<db>`, made without login like the others
-- (PostgresStore::migrate gives it one, and its timeouts: statement 5 s,
-- lock 2 s, idle in a transaction 5 s). It may connect, see the schema and
-- execute the spawn_node_gw_* functions; it holds no table privilege
-- and no row of spawn_grants, and spawn_mission_caller names it nobody.
-- Every function above is closed to public and pins its search path.
do $$
declare
    v_role text := spawn_login_role('spawn_node_gateway');
    v_function text;
begin
    if not exists (select 1 from pg_roles where rolname = v_role) then
        execute format('create role %I nologin', v_role);
    end if;
    if coalesce(shobj_description((select oid from pg_roles where rolname = v_role),
                                  'pg_authid'), '') !~ '^spawn login salt [0-9a-f]{64}$' then
        execute format('comment on role %I is %L', v_role,
                       'spawn login salt '
                       || replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''));
    end if;
    if not exists (select 1 from pg_database d cross join lateral aclexplode(d.datacl) a
                    where d.datname = current_database() and a.privilege_type = 'CONNECT'
                      and a.grantee = (select oid from pg_roles where rolname = v_role)) then
        execute format('grant connect on database %I to %I', current_database(), v_role);
    end if;
    execute format('grant usage on schema %I to %I', current_schema(), v_role);
    foreach v_function in array array[
        'spawn_node_event(text, text, jsonb, text)', 'spawn_node_events(jsonb)',
        'spawn_node_fence(text, text, text[], text[], text[], text, boolean)',
        'spawn_node_strand_attended(text)',
        'spawn_node_gw_enroll(bytea, bytea, text, text, jsonb)',
        'spawn_node_gw_beat(text, text, bigint, jsonb)',
        'spawn_node_gw_spec(text, text, text, jsonb)',
        'spawn_node_gw_result(text, text, bigint, jsonb)',
        'spawn_node_gw_result_preflight(text, text, bigint, text)',
        'spawn_node_gw_agent_events(text, text, text, jsonb)',
        'spawn_node_gw_cas_auth(text, text, text, bigint, boolean)',
        'spawn_node_gw_checkpoint(text, text, text, bigint, jsonb)',
        'spawn_node_set_failover_policy(bigint, bigint, bigint)',
        'spawn_node_set_release(text, text, jsonb)',
        'spawn_node_clear_release()',
        'spawn_node_platform(jsonb)', 'spawn_build_sha_same(text, text)',
        'spawn_node_sweep()', 'spawn_node_enroll_token(text, text, bytea, bigint)',
        'spawn_node_admin(text, text)', 'spawn_remote_job_enqueue(jsonb)',
        'spawn_remote_job_take_local(text, bigint)',
        'spawn_remote_job_fault(text, bigint, text, boolean, text)',
        'spawn_remote_job_valid(text, bigint)',
        'spawn_node_beat_valid(jsonb)', 'spawn_node_fits(jsonb, jsonb)',
        'spawn_node_avail(jsonb)', 'spawn_node_ready(jsonb)',
        'spawn_node_effective_holds(jsonb)',
        'spawn_node_place(text, jsonb, jsonb, text[], bigint, spawn_remote_jobs)',
        'spawn_node_admits(text, jsonb, spawn_remote_jobs)',
        'spawn_remote_agent_job_problem(jsonb)', 'spawn_node_target_ok(text)',
        'spawn_remote_job_latest_checkpoint(text)',
        'spawn_remote_job_recover(text, text, text, jsonb)',
        -- N252 self-heal batch RC2: owner-only node recovery (defined in
        -- this S1 block, so its hardening stays here too; the old-schema
        -- refold test strips the whole S1 block).
        'spawn_node_auto_undegrade(bigint)'] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_function, current_schema());
        execute format('revoke execute on function %s from public', v_function);
    end loop;
    foreach v_function in array array[
        'spawn_node_gw_enroll(bytea, bytea, text, text, jsonb)',
        'spawn_node_gw_beat(text, text, bigint, jsonb)',
        'spawn_node_gw_spec(text, text, text, jsonb)',
        'spawn_node_gw_result(text, text, bigint, jsonb)',
        'spawn_node_gw_result_preflight(text, text, bigint, text)',
        'spawn_node_gw_agent_events(text, text, text, jsonb)',
        'spawn_node_gw_cas_auth(text, text, text, bigint, boolean)',
        'spawn_node_gw_checkpoint(text, text, text, bigint, jsonb)'] loop
        execute format('grant execute on function %s to %I', v_function, v_role);
    end loop;
    -- Additive merge of PR#399 (spawn_remote_checkpoints D6 ledger) and
    -- PR#464 (spawn_node_release auto-upgrade ledger): revoke the union of
    -- both sides' tables from PUBLIC and from the gateway login.
    revoke all on spawn_node_state, spawn_remote_jobs, spawn_remote_checkpoints,
        spawn_node_failover_policy, spawn_node_release from public;
    execute format('revoke all on spawn_node_state, spawn_remote_jobs, spawn_remote_checkpoints, spawn_node_failover_policy, spawn_node_release from %I', v_role);
    execute format('grant select on spawn_node_failover_policy to %I', spawn_login_role('spawn_reader'));
    execute format('grant select on spawn_node_release to %I', spawn_login_role('spawn_reader'));
end
$$;
-- spawn-node v1 ledger: end (PR S1).


-- The alert transitions: the loop's `alert.fired` and `alert.cleared`
-- records (`spawn_alert_record`, owner only), each once per occurrence
-- (docs/fleet-architecture.md, "Alerts"). The checked writer refuses a
-- second `fired` for a key, a `cleared` without its `fired`, and a second
-- `cleared`; the fold does the same, so the log and the table agree.
create or replace function spawn_alert_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_type text := p_record ->> 'type';
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record alerts', session_user using errcode = '42501';
    end if;
    if v_type not in ('alert.fired', 'alert.cleared', 'alert.judged', 'alert.updated') then
        raise exception 'not an alert record: %', v_type;
    end if;
    -- The owner's judgement (objective 092): `{type, key, verdict}`, checked
    -- as the fold checks it, before anything is written.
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
        -- An open alert's current text and evidence (objective 219): the
        -- key's alert open (not a notice, not cleared), of that kind and
        -- subject, and a text.
        if not exists (select 1 from spawn_alerts
                        where key = p_record ->> 'key' and state = 'open' and not notice
                          and kind = p_record ->> 'kind'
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

-- Messages (objective 045; docs/fleet-architecture.md §3.4, "Messages"):
-- what the Bridge types for a command (an input, a start or a resume with a
-- prompt) ends with its marker, `[spawn message #<id>]`, and the transcript
-- line that holds it is the message taken (`message.taken`, detail
-- `command_id`, from the engine's transcript). A command's message is read
-- by its id from the records alone, never by its text or its order.

-- Each `message.taken` by session and command.
create index if not exists spawn_events_message_taken
    on spawn_events (session_id, ((kind -> 'detail' ->> 'command_id')::bigint), id)
    where event_name = 'message.taken';

-- When the first loop that types markers started (`host.messages_marked`),
-- null before any did.
create or replace function spawn_messages_marked_from() returns bigint
language sql stable as $$
    select min(e.recorded_at_ms) from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'host.messages_marked'
$$;

-- The message of command `p_id` (its session, action, state, creation and
-- finish; null for one that types nothing: a key, a
-- stop, a discard, a start or resume with no prompt), at `p_now`, its bound
-- `p_bound_ms` (SPAWN_MESSAGE_TAKEN_SECS) and the first marking loop's start
-- `p_marked_from`:
-- - `typed_at_ms`: the Bridge's `typed` step; `taken_at_ms`: the first
--   `message.taken` naming it, `taken` how many name it; `answered_at_ms`:
--   the session's first `turn.stopped` or `turn.failed` after that first
--   `message.taken`. `acted` (`{outcome, why}`) and `acted_at_ms`: its
--   answer, `message.acted` (an ack, or the report of the task it
--   delivered; objective 046), null until answered. `state` is `acted`,
--   else `answered`, else `taken`, else `typed`, else `recorded`. Times
--   are the records' (`recorded_at_ms`).
-- - `not_taken`: no `message.taken` names it, it is tracked, and its bound
--   has passed. Tracked: the Bridge recorded `message.typed` for it (the
--   text it typed carried the marker; the bound runs from the command's
--   creation), or nothing of it was ever typed (no `typing` step), it did
--   not finish failed (the Bridge refused it before typing: its sender is
--   told, and a loop's sends it again as a new command), and it was still
--   open, or finished, after the first marking loop started (the bound runs
--   from the later of its creation and that start). A command an
--   older Spawn typed has `typing` and no `message.typed`: never not taken.
--   Nothing is tracked that was sent while its session's transcript had
--   held no marker (no `message.taken` recorded at or before its creation):
--   an engine that does not keep the prompt it is given says nothing by its
--   silence. An input waits for its turn (the Bridge types it once the
--   session is ready): the bound runs from the session's last busy screen
--   (`screen.observed` `busy`, recorded again every `screen_refresh`, 30 s,
--   while a turn runs) or turn end (`turn.stopped`, `turn.failed`) after
--   that start and before the Bridge began typing it (its `typing` or
--   `message` step), or before now if it is not typed yet. So a message held
--   behind a running turn, its session's own or the turn of an input queued
--   ahead of it, is due one bound after that turn ends, not while it runs
--   (a bound longer than `screen_refresh`); one sent to a ready session runs
--   from its creation. A turn that never ends keeps a waiting message from
--   being due: that is the stuck agent's alert, not this one.
-- - `typed`: whether the Bridge recorded it typed; `ended`: the session ended
--   with it (what the alert clears on): the execution it was typed into, or
--   its own start's, ended; or, never typed or started, it finished while no
--   execution that is still live ran.
-- - `later_taken` and `later_taken_at_ms` (objective 138): for a tracked
--   message typed and not taken, the first `message.taken` (by event id) of
--   its session naming a later command (a greater id), its command and
--   time: the agent went on past it, its marker missed. Null otherwise or
--   when there is none: an untyped message is behind nothing the agent
--   took, and another session's taking never counts. Read through
--   spawn_events_message_taken.
create or replace function spawn_command_message(p_id bigint, p_session text, p_action jsonb,
                                                 p_state text, p_succeeded boolean,
                                                 p_created bigint,
                                                 p_finished bigint, p_bound_ms bigint,
                                                 p_marked_from bigint, p_now bigint)
returns jsonb language plpgsql stable as $$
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
    if not (v_type = 'input'
            or (v_type in ('start', 'resume') and coalesce(p_action ->> 'prompt', '') <> '')) then
        return null;
    end if;
    select min(e.recorded_at_ms) into v_typed_at from spawn_events e
     where e.session_id = p_session and e.source = 'bridge'
       and e.source_event_id = 'cmd_' || p_id || ':typed';
    select e.execution_id, e.recorded_at_ms, e.id into v_typing_exec, v_typing_at, v_typing_id
      from spawn_events e
     where e.session_id = p_session and e.source = 'bridge'
       and e.source_event_id in ('cmd_' || p_id || ':typing', 'cmd_' || p_id || ':message')
     order by e.id limit 1;
    v_marked := exists (select 1 from spawn_events e
                         where e.session_id = p_session and e.source = 'bridge'
                           and e.source_event_id = 'cmd_' || p_id || ':message');
    select count(*), min(e.id) into v_taken, v_taken_id from spawn_events e
     where e.session_id = p_session and e.event_name = 'message.taken'
       and (e.kind -> 'detail' ->> 'command_id')::bigint = p_id;
    if v_taken_id is not null then
        select e.recorded_at_ms into v_taken_at from spawn_events e where e.id = v_taken_id;
        select e.recorded_at_ms into v_answered_at from spawn_events e
         where e.session_id = p_session and e.event_name in ('turn.stopped', 'turn.failed')
           and e.id > v_taken_id
         order by e.id limit 1;
    end if;
    if not exists (select 1 from spawn_events e
                    where e.session_id = p_session and e.event_name = 'message.taken'
                      and e.recorded_at_ms <= p_created) then
        -- The session's transcript had held no marker when it was sent:
        -- its engine (or a stand-in) may not keep the prompt it is given,
        -- and its silence says nothing. Fixed when it is sent, so a later
        -- taking changes no earlier message.
        v_tracked := false;
    elsif v_marked then
        v_tracked := true;
        v_from := p_created;
    elsif v_typing_exec is null and p_marked_from is not null
          and not exists (select 1 from spawn_events e
                           where e.session_id = p_session and e.source = 'bridge'
                             and e.source_event_id = 'cmd_' || p_id || ':typing')
          and (p_finished is null or p_finished >= p_marked_from)
          and p_succeeded is not false then
        v_tracked := true;
        v_from := greatest(p_created, p_marked_from);
    else
        v_tracked := false;
    end if;
    -- It waited for its turn: the bound runs from the session's last busy
    -- screen or turn end after its start and before the Bridge began typing
    -- it (or before now). Only an untaken one is read: a taken one is never
    -- not taken. Each kind is the latest row before the typing's (by id,
    -- through spawn_events_session_name, read backwards from the typing or
    -- the end: a long-lived session's older readings are never scanned).
    if v_tracked and v_taken = 0 then
        select greatest(v_from, max(x.at)) into v_from from (
            (select e.recorded_at_ms as at from spawn_events e
              where e.session_id = p_session and e.event_name = 'screen.observed'
                and e.kind -> 'detail' ->> 'state' = 'busy'
                and (v_typing_id is null or e.id < v_typing_id)
              order by e.id desc limit 1)
            union all
            (select e.recorded_at_ms from spawn_events e
              where e.session_id = p_session and e.event_name = 'turn.stopped'
                and (v_typing_id is null or e.id < v_typing_id)
              order by e.id desc limit 1)
            union all
            (select e.recorded_at_ms from spawn_events e
              where e.session_id = p_session and e.event_name = 'turn.failed'
                and (v_typing_id is null or e.id < v_typing_id)
              order by e.id desc limit 1)) x
         where x.at <= coalesce(v_typing_at, p_now);
    end if;
    -- A later message of its session taken (objective 138): the first
    -- taking, by event id, naming a greater command id.
    if v_tracked and v_typed_at is not null and v_taken = 0 then
        select min(e.id) into v_later_id from spawn_events e
         where e.session_id = p_session and e.event_name = 'message.taken'
           and (e.kind -> 'detail' ->> 'command_id')::bigint > p_id;
        if v_later_id is not null then
            select (e.kind -> 'detail' ->> 'command_id')::bigint, e.recorded_at_ms
              into v_later, v_later_at from spawn_events e where e.id = v_later_id;
        end if;
    end if;
    -- The session ended with it: the execution it was typed into, or its
    -- own start's, ended.
    if v_type in ('start', 'resume') then
        select e.execution_id into v_own_exec from spawn_events e
         where e.session_id = p_session and e.event_name = 'execution.started'
           and (e.kind -> 'detail' ->> 'command_id')::bigint = p_id
         order by e.id limit 1;
    end if;
    v_exec := coalesce(v_typing_exec, v_own_exec);
    if v_exec is not null then
        v_ended := exists (select 1 from spawn_events e
                            where e.session_id = p_session and e.event_name = 'execution.ended'
                              and e.source = 'bridge' and e.execution_id = v_exec);
    else
        -- The session's live execution: its latest start, with no end.
        select s.recorded_at_ms into v_live_since from spawn_events s
         where s.session_id = p_session and s.event_name = 'execution.started'
           and not exists (select 1 from spawn_events x
                            where x.session_id = s.session_id and x.event_name = 'execution.ended'
                              and x.source = 'bridge' and x.execution_id = s.execution_id)
         order by s.id desc limit 1;
        -- An unfinished one has not ended: the Bridge finishes it, and a
        -- start or resume before it may give it an execution yet.
        v_ended := p_state in ('finished', 'failed', 'cancelled')
                   and (v_live_since is null or v_live_since > coalesce(p_finished, p_now));
    end if;
    -- Its answer (objective 046): the agent's ack, or the report of the
    -- task it delivered, recorded once (`message.acted`, keyed
    -- `<id>:acted`).
    select e.kind -> 'detail', e.recorded_at_ms into v_acted, v_acted_at from spawn_events e
     where e.session_id = p_session and e.source = 'bridge'
       and e.source_event_id = p_id || ':acted';
    return jsonb_build_object(
        'state', case when v_acted is not null then 'acted'
                      when v_answered_at is not null then 'answered'
                      when v_taken_at is not null then 'taken'
                      when v_typed_at is not null then 'typed'
                      else 'recorded' end,
        'acted', case when v_acted is not null
                      then jsonb_build_object('outcome', v_acted ->> 'outcome',
                                              'why', coalesce(v_acted -> 'why', 'null'::jsonb)) end,
        'acted_at_ms', v_acted_at,
        'typed_at_ms', v_typed_at,
        'taken_at_ms', v_taken_at,
        'answered_at_ms', v_answered_at,
        'taken', v_taken,
        'not_taken', v_taken = 0 and v_tracked and p_now - v_from >= p_bound_ms,
        'tracked', v_tracked,
        'due_ms', case when v_tracked and v_taken = 0 then v_from + p_bound_ms end,
        'typed', v_typed_at is not null,
        'ended', v_ended,
        'later_taken', v_later,
        'later_taken_at_ms', v_later_at);
end $$;

-- The owner (the loop) and `spawn serve`'s reader login read messages;
-- nobody else is handed a function over the log. Each runs with its
-- caller's rights.
revoke execute on function spawn_messages_marked_from() from public;
revoke execute on function spawn_command_message(bigint, text, jsonb, text, boolean, bigint,
                                                 bigint, bigint, bigint, bigint) from public;
do $$
begin
    execute format('grant execute on function spawn_messages_marked_from() to %I',
                   spawn_login_role('spawn_reader'));
    execute format('grant execute on function spawn_command_message(bigint, text, jsonb, text, '
                   'boolean, bigint, bigint, bigint, bigint, bigint) to %I',
                   spawn_login_role('spawn_reader'));
end
$$;

-- The backup records: the loop's `spawn backup dump|bundle|verify` writes
-- them through `spawn_backup_record` (owner only); each names what a copy
-- holds and what the run measured (docs/storage.md, "Where state lives").
-- Folded into no table, like `host.disk`.
create or replace function spawn_backup_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record backups', session_user using errcode = '42501';
    end if;
    if p_record ->> 'type' not in ('backup.dumped', 'backup.bundled', 'backup.verified',
                                   'backup.stored', 'backup.drilled.transcripts',
                                   'backup.drilled.missions',
                                   'backup.drilled.controllers', 'backup.drilled.sync') then
        raise exception 'not a backup record: %', p_record ->> 'type';
    end if;
    -- A `spawn store put` run (crate backup/store.rs): its shape is fixed,
    -- every field checked, and nothing else is taken (a record is read by
    -- anyone who reads the log; nothing of a file's content goes in it).
    if p_record ->> 'type' = 'backup.stored' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'area', 'host', 'account', 'manifest', 'files',
                                    'unchanged', 'grown', 'whole', 'segments_written',
                                    'segments_found', 'bytes_written', 'sealed_with')) then
            raise exception 'a backup.stored record has type, area, host, account, manifest, files, unchanged, grown, whole, segments_written, segments_found, bytes_written and optionally sealed_with, and nothing else';
        end if;
        -- The key that sealed the run's objects (objective 115): optional
        -- (a record without it is taken as before), and when present only
        -- a key's name, never anything of the key.
        if p_record ? 'sealed_with'
           and (jsonb_typeof(p_record -> 'sealed_with') is distinct from 'string'
                or p_record ->> 'sealed_with' !~ '^k[1-9][0-9]*$') then
            raise exception 'a backup.stored record''s sealed_with, when present, is a key''s name: a string k1, k2, ...';
        end if;
        if p_record ->> 'area' is null or p_record ->> 'area' not in ('transcripts', 'sessions')
           or jsonb_typeof(p_record -> 'host') is distinct from 'string'
           or jsonb_typeof(p_record -> 'account') is distinct from 'string'
           or jsonb_typeof(p_record -> 'manifest') is distinct from 'string'
           or exists (select 1 from unnest(array['files', 'unchanged', 'grown', 'whole',
                                                 'segments_written', 'segments_found',
                                                 'bytes_written']) f
                       where jsonb_typeof(p_record -> f) is distinct from 'number'
                          or (p_record ->> f)::numeric < 0
                          or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)) then
            raise exception 'a backup.stored record: area transcripts or sessions, host, account and manifest strings, the counts whole numbers';
        end if;
    end if;
    -- A restore drill's verdict on one resource (`spawn backup
    -- restore-drill`, objective 104): its shape is fixed, every field
    -- checked, and nothing else is taken.
    -- The notes folder's drill (objective 217, `--only sync`) has the same
    -- shape.
    if p_record ->> 'type' in ('backup.drilled.transcripts', 'backup.drilled.missions',
                               'backup.drilled.sync') then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'ok', 'reason', 'bundle', 'bundle_event_id',
                                    'mismatches', 'duration_ms')) then
            raise exception 'a drill record has type, ok, reason, bundle, bundle_event_id, mismatches and duration_ms, and nothing else';
        end if;
    end if;
    -- The controllers' drill (objective 198), one record per controller:
    -- the drill record's fields, and the run's start, the controller, its
    -- missions and source, its current tree and its previous one (null when
    -- there is none), what was left out; each of its kind, nothing else.
    -- Each tree may say what the backup holds of it (objective 199): held,
    -- null (no commit of its history) or {commit, lag_commits, lag_hours,
    -- ok, files, differing, counts}. PR #523 adds the failure
    -- classification (`failure_category` at the record and `category` /
    -- `error` / `held_error` on each tree) and the four diff facets
    -- (`live.counts` / `held.counts`); all additive and optional for
    -- records written before them. A run that cannot restore the backup
    -- records one failed record of the drill record's fields alone, plus
    -- its derived `failure_category` when the writer classifies it.
    if p_record ->> 'type' = 'backup.drilled.controllers' then
        if exists (select 1 from jsonb_object_keys(p_record) k
                    where k not in ('type', 'ok', 'reason', 'bundle', 'bundle_event_id',
                                    'mismatches', 'duration_ms', 'run', 'controller',
                                    'missions', 'source', 'current', 'prev', 'left_out',
                                    'failure_category')) then
            raise exception 'a controllers drill record has type, ok, reason, bundle, bundle_event_id, mismatches, duration_ms, run, controller, missions, source, current, prev, left_out and optionally failure_category, and nothing else';
        end if;
        if coalesce(jsonb_typeof(p_record -> 'failure_category'), 'absent')
               not in ('string', 'null', 'absent')
           or length(p_record ->> 'failure_category') > 64 then
            raise exception 'a controllers drill record''s failure_category, when present, is a short (at most 64 characters) string';
        end if;
        -- R3 (PR #525): `run` is the drill run's start clock ms and orders
        -- overlapping runs in the alert fold. Every per-controller record
        -- carries it; the controller-less unrestorable record gained it in
        -- R3 and legacy run-less records stay accepted. When present it must
        -- be a non-negative whole number (a JSON null is taken as absent).
        if coalesce(jsonb_typeof(p_record -> 'run'), 'absent')
               not in ('number', 'null', 'absent')
           or (jsonb_typeof(p_record -> 'run') = 'number'
               and ((p_record ->> 'run')::numeric < 0
                    or (p_record ->> 'run')::numeric
                       <> trunc((p_record ->> 'run')::numeric))) then
            raise exception 'a controllers drill record''s run, when present, is a non-negative whole number (the run start in milliseconds)';
        end if;
    end if;
    if p_record ->> 'type' = 'backup.drilled.controllers'
       and (jsonb_typeof(p_record -> 'ok') is distinct from 'boolean'
            or (p_record ->> 'ok')::boolean
            or exists (select 1 from jsonb_object_keys(p_record) k
                        where k in ('controller', 'missions', 'source', 'current',
                                    'prev', 'left_out'))) then
        -- `run` is deliberately NOT in the key-presence trigger above: a
        -- controller-less unrestorable record may carry only `run` (R3),
        -- and the first block validates its shape. Inside this branch a
        -- compared controller record still requires `run` as a number.
        if jsonb_typeof(p_record -> 'run') is distinct from 'number'
           or (p_record ->> 'run')::numeric < 0
           or (p_record ->> 'run')::numeric <> trunc((p_record ->> 'run')::numeric)
           or jsonb_typeof(p_record -> 'controller') is distinct from 'string'
           or p_record ->> 'controller' = ''
           or jsonb_typeof(p_record -> 'source') is distinct from 'string'
           or jsonb_typeof(p_record -> 'missions') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'missions') m
                       where jsonb_typeof(m) is distinct from 'number'
                          or (m #>> '{}')::numeric <> trunc((m #>> '{}')::numeric))
           or jsonb_typeof(p_record -> 'left_out') is distinct from 'array'
           or exists (select 1 from jsonb_array_elements(p_record -> 'left_out') l
                       where jsonb_typeof(l) is distinct from 'string')
           or jsonb_typeof(p_record -> 'current') is distinct from 'object'
           or coalesce(jsonb_typeof(p_record -> 'prev'), 'absent') not in ('object', 'null')
           or exists (select 1 from (values (p_record -> 'current'), (p_record -> 'prev')) t(tree)
                       where jsonb_typeof(tree) = 'object'
                         and (exists (select 1 from jsonb_object_keys(tree) k
                                       where k not in ('commit', 'live', 'held',
                                                       'category', 'error', 'held_error'))
                              or coalesce(jsonb_typeof(tree -> 'category'), 'absent')
                                   not in ('string', 'null', 'absent')
                              or coalesce(jsonb_typeof(tree -> 'error'), 'absent')
                                   not in ('string', 'null', 'absent')
                              or coalesce(jsonb_typeof(tree -> 'held_error'), 'absent')
                                   not in ('string', 'null', 'absent')
                              or length(tree ->> 'error') > 1000
                              or length(tree ->> 'held_error') > 1000
                              or coalesce(jsonb_typeof(tree -> 'held'), 'null') not in ('object', 'null')
                              or (jsonb_typeof(tree -> 'held') = 'object'
                                  and (exists (select 1 from jsonb_object_keys(tree -> 'held') k
                                                where k not in ('commit', 'lag_commits', 'lag_hours',
                                                                'ok', 'files', 'differing', 'counts'))
                                       or jsonb_typeof(tree -> 'held' -> 'commit') is distinct from 'string'
                                       or jsonb_typeof(tree -> 'held' -> 'ok') is distinct from 'boolean'
                                       or exists (select 1 from unnest(array['lag_commits', 'lag_hours', 'files']) f
                                                   where jsonb_typeof(tree -> 'held' -> f) is distinct from 'number'
                                                      or (tree -> 'held' ->> f)::numeric < 0
                                                      or (tree -> 'held' ->> f)::numeric
                                                         <> trunc((tree -> 'held' ->> f)::numeric))
                                       or jsonb_typeof(tree -> 'held' -> 'differing') is distinct from 'array'
                                       or jsonb_array_length(tree -> 'held' -> 'differing') > 20
                                       or exists (select 1 from jsonb_array_elements(tree -> 'held' -> 'differing') d
                                                   where jsonb_typeof(d) is distinct from 'string')
                                       or coalesce(jsonb_typeof(tree -> 'held' -> 'counts'), 'absent')
                                            not in ('object', 'absent')
                                       or (jsonb_typeof(tree -> 'held' -> 'counts') = 'object'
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
                              or (tree -> 'live' ->> 'files')::numeric < 0
                              or (tree -> 'live' ->> 'files')::numeric
                                 <> trunc((tree -> 'live' ->> 'files')::numeric)
                              or jsonb_typeof(tree -> 'live' -> 'differing') is distinct from 'array'
                              or jsonb_array_length(tree -> 'live' -> 'differing') > 20
                              or exists (select 1 from jsonb_array_elements(tree -> 'live' -> 'differing') d
                                          where jsonb_typeof(d) is distinct from 'string')
                              or coalesce(jsonb_typeof(tree -> 'live' -> 'counts'), 'absent')
                                   not in ('object', 'absent')
                              or (jsonb_typeof(tree -> 'live' -> 'counts') = 'object'
                                  and (exists (select 1 from jsonb_object_keys(tree -> 'live' -> 'counts') k
                                                where k not in ('live_only', 'archive_only',
                                                                'changed_bytes', 'mode_or_symlink'))
                                       or exists (select 1 from unnest(array['live_only', 'archive_only',
                                                                                           'changed_bytes',
                                                                                           'mode_or_symlink']) f
                                                   where jsonb_typeof(tree -> 'live' -> 'counts' -> f)
                                                         is distinct from 'number'
                                                      or (tree -> 'live' -> 'counts' ->> f)::numeric < 0
                                                      or (tree -> 'live' -> 'counts' ->> f)::numeric
                                                         <> trunc((tree -> 'live' -> 'counts' ->> f)::numeric)))))) then
            raise exception 'a controllers drill record is {run: a whole number, controller: a name, source: a string, missions: mission ids, left_out: strings, failure_category (optional): a short string, current: {commit: a string, category/error/held_error (optional): strings or null, live: {ok: boolean, files: a whole number, differing: at most 20 strings, counts (optional): {live_only, archive_only, changed_bytes, mode_or_symlink} whole numbers}, held (optional): null or {commit: a string, ok: boolean, lag_commits, lag_hours and files whole numbers, differing: at most 20 strings, counts: the same four facets}}, prev: the same or null}';
        end if;
    end if;
    if p_record ->> 'type' in ('backup.drilled.transcripts', 'backup.drilled.missions',
                               'backup.drilled.controllers', 'backup.drilled.sync') then
        if jsonb_typeof(p_record -> 'ok') is distinct from 'boolean'
           or jsonb_typeof(p_record -> 'reason') is distinct from 'string'
           or length(p_record ->> 'reason') > 500
           or (p_record ->> 'ok')::boolean is distinct from (p_record ->> 'reason' = '')
           or jsonb_typeof(p_record -> 'bundle') is distinct from 'string'
           or exists (select 1 from unnest(array['bundle_event_id', 'mismatches', 'duration_ms']) f
                       where jsonb_typeof(p_record -> f) is distinct from 'number'
                          or (p_record ->> f)::numeric < 0
                          or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)) then
            raise exception 'a drill record is {ok: boolean, true exactly when reason is empty, reason: at most 500 characters, bundle: a string, bundle_event_id, mismatches and duration_ms whole numbers}';
        end if;
    end if;
    return spawn_control_record(p_record);
end $$;

-- How a deploy ended (#54): deploy/deploy.sh writes one `deploy.finished`
-- through `spawn mission deployed` once it holds the deploy lock, for every
-- kind of deploy (`by`: `landing` for deploy/on-landing.sh, `owner` for a
-- hand deploy), `ok` false with the reason the deploy said, true once the
-- services restarted on the new build. The alert step raises
-- `deploy_failed` on a failure and clears it at the next success. Its shape
-- is fixed, every field checked, and nothing else is taken: a record is
-- read by anyone who reads alerts, so nothing in it may come from the
-- deploy's environment but the reason's text, which deploy.sh writes.
create or replace function spawn_deploy_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
begin
    perform spawn_lock_migrate_shared();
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
    if jsonb_typeof(p_record -> 'ok') is distinct from 'boolean'
       or coalesce(p_record ->> 'head', '') !~ '^[0-9a-f]{40}$'
       or coalesce(p_record ->> 'by', '') not in ('landing', 'owner')
       or jsonb_typeof(p_record -> 'reason') is distinct from 'string'
       or length(p_record ->> 'reason') > 500 then
        raise exception 'a deploy record is {ok: boolean, head: a commit, by: landing|owner, '
                        'reason: at most 500 characters}';
    end if;
    return spawn_control_record(p_record);
end $$;

-- An objective's verification after its landing (objective 133): `spawn
-- verify <mission>/<objective>` writes one `objective.verified` through
-- `spawn_verification_record` (owner only): who looked (`by`), how (`how`)
-- and what they saw (`result`, pass or fail). Its shape is fixed, every
-- field checked, and nothing else is taken. Objectives are numbered per
-- mission, so the record names both; an objective that never landed in
-- that mission (no `task.landed` of a task of that mission and objective)
-- is refused. Folded into no table: `spawn verify list` reads the records.
create or replace function spawn_verification_record(p_record jsonb)
returns bigint language plpgsql security definer as $$
declare
    v_mission bigint;
    v_objective integer;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(
        1399957402,
        spawn_mission_lock_key(
            case when jsonb_typeof(p_record -> 'mission') = 'number'
                      and (p_record ->> 'mission') ~ '^[0-9]{1,9}$'
                 then (p_record ->> 'mission')::bigint end
        )
    );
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
                where case when jsonb_typeof(p_record -> f) = 'number'
                           then (p_record ->> f)::numeric < 1
                                or (p_record ->> f)::numeric > 2147483647
                                or (p_record ->> f)::numeric <> trunc((p_record ->> f)::numeric)
                           else true end) then
        raise exception 'a verification record''s mission and objective are whole numbers from 1';
    end if;
    if jsonb_typeof(p_record -> 'by') is distinct from 'string'
       or char_length(p_record ->> 'by') not between 1 and 80
       or p_record ->> 'by' ~ '^[[:space:]]*$' then
        raise exception 'a verification record''s by is 1 to 80 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'how') is distinct from 'string'
       or char_length(p_record ->> 'how') not between 1 and 500
       or p_record ->> 'how' ~ '^[[:space:]]*$' then
        raise exception 'a verification record''s how is 1 to 500 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'result') is distinct from 'string'
       or p_record ->> 'result' not in ('pass', 'fail') then
        raise exception 'a verification record''s result is pass or fail';
    end if;
    v_mission := (p_record ->> 'mission')::numeric::bigint;
    v_objective := (p_record ->> 'objective')::numeric::integer;
    if not exists (
        select 1
          from mission_tasks t
          join spawn_events e
            on e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
           and e.kind -> 'detail' -> 'record' -> 'id' = to_jsonb(t.id)
         where t.mission_id = v_mission and t.objective = v_objective) then
        raise exception 'objective %/% never landed', v_mission, v_objective;
    end if;
    return spawn_control_record(p_record);
end $$;

-- An objective retired by hand (objective 210, GitHub #65): `spawn
-- objective retire` writes one `objective.retired` {type, id: mission,
-- objective, kind, by, reason, caller} through `spawn_objective_retire`,
-- for an objective that can never land. Only the owner's and the
-- supervisor's logins may; `caller` is set here from the login, never
-- taken from the input. The input has exactly type, id, objective, kind,
-- by and reason; the mission must exist and have a backlog; the objective
-- need not be in it (retiring a renumbered one is the point). Refused,
-- recording nothing: an objective with a task in flight, or one already
-- closed (a landed task, an objective.solved or an objective.retired).
--
-- The kind (objective 223) is on-main, renumbered or obsolete, named by
-- the caller, never guessed from the reason's words. on-main is a claim
-- the gate's own records must show: an accepted `task.gated` of a task of
-- the same mission, that task now landed, whose `passed` or `reused` names
-- the objective's scenario (`<NNN>.sh`, the number zero-padded to three
-- digits, as objectives.rs names it), with no `task.gated` of the mission
-- recorded after the newest such gate naming it in `main_red_scenarios`
-- (a gate that repairs a red scenario names it in both lists: its own red
-- is not after its pass). A landing's title is not a gate record (9/61 on
-- 2026-11-18: retired "already on main" while 061.sh was red on main).
-- renumbered and obsolete need no record.
--
-- Cost: the gates that may show it are read before the append lock, up to
-- the newest control event when the read began (v_seen: every append
-- takes the lock and numbers its event max + 1, so every event up to it is
-- committed); under the lock only the control events after v_seen are
-- read, and the states of the tasks read, so a landing or a gate recorded
-- meanwhile counts. Only an on-main retire reads them.
create or replace function spawn_objective_retire(p_record jsonb)
returns bigint language plpgsql security definer as $$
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
                where case when jsonb_typeof(p_record -> f) = 'number'
                           then (p_record ->> f)::numeric < 1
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
    if jsonb_typeof(p_record -> 'by') is distinct from 'string'
       or char_length(p_record ->> 'by') not between 1 and 80
       or p_record ->> 'by' ~ '^[[:space:]]*$' then
        raise exception 'a retirement record''s by is 1 to 80 characters, not blank';
    end if;
    if jsonb_typeof(p_record -> 'reason') is distinct from 'string'
       or char_length(p_record ->> 'reason') not between 1 and 500
       or p_record ->> 'reason' ~ '^[[:space:]]*$' then
        raise exception 'a retirement record''s reason is 1 to 500 characters, not blank';
    end if;
    perform spawn_lock_migrate_shared();
    v_mission := (p_record ->> 'id')::numeric::bigint;
    v_objective := (p_record ->> 'objective')::numeric::integer;
    v_kind := p_record ->> 'kind';
    -- At least three digits: lpad alone would cut 1234 to 123.
    v_scenario := lpad(v_objective::text, greatest(3, char_length(v_objective::text)), '0')
                  || '.sh';

    -- on-main, before the lock: the mission's gates that may show it, up
    -- to v_seen.
    if v_kind = 'on-main' then
        select coalesce(max(session_seq), 0) into v_seen
          from spawn_events where session_id = 'session_control';
        select coalesce(jsonb_agg(jsonb_build_object(
                   'seq', e.session_seq, 'task', t.id, 'base', r ->> 'base',
                   'pass', r ->> 'verdict' = 'accepted'
                           and (coalesce(r -> 'passed' ? v_scenario, false)
                                or coalesce(r -> 'reused' ? v_scenario, false)),
                   'red', coalesce(r -> 'main_red_scenarios' ? v_scenario, false))), '[]'::jsonb)
          into v_part
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
          join mission_tasks t on to_jsonb(t.id) = r -> 'id' and t.mission_id = v_mission
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and r ->> 'type' = 'task.gated'
           and e.session_seq > 0 and e.session_seq <= v_seen
           and ((r ->> 'verdict' = 'accepted'
                 and (coalesce(r -> 'passed' ? v_scenario, false)
                      or coalesce(r -> 'reused' ? v_scenario, false)))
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
                  and state in ('assigned', 'delivered', 'revise', 'reported', 'accepted',
                                'landing')) then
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
        -- Under the lock: the control events after v_seen, and the tasks'
        -- states now.
        select coalesce(jsonb_agg(jsonb_build_object(
                   'seq', e.session_seq, 'task', t.id, 'base', r ->> 'base',
                   'pass', r ->> 'verdict' = 'accepted'
                           and (coalesce(r -> 'passed' ? v_scenario, false)
                                or coalesce(r -> 'reused' ? v_scenario, false)),
                   'red', coalesce(r -> 'main_red_scenarios' ? v_scenario, false))), '[]'::jsonb)
          into v_part
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
          join mission_tasks t on to_jsonb(t.id) = r -> 'id' and t.mission_id = v_mission
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and r ->> 'type' = 'task.gated'
           and e.session_seq > v_seen
           and ((r ->> 'verdict' = 'accepted'
                 and (coalesce(r -> 'passed' ? v_scenario, false)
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
         where (g ->> 'red')::boolean and (g ->> 'seq')::bigint > v_pass
         order by (g ->> 'seq')::bigint
         limit 1;
        if found then
            raise exception 'objective %/% is not shown on main: % is red on main since task #%''s gate (%); run its scenario through a gate, or retire it as renumbered or obsolete',
                v_mission, v_objective, v_scenario, v_red.task, coalesce(v_red.base, 'no base');
        end if;
    end if;
    return spawn_control_record(jsonb_build_object(
        'type', 'objective.retired', 'id', v_mission, 'objective', v_objective,
        'kind', v_kind, 'by', p_record ->> 'by', 'reason', p_record ->> 'reason',
        'caller', v_caller));
end $$;

-- The landings and the deploy records, found without reading the rest of
-- the stream: deploy/on-landing.sh reads main's landing and the last deploy
-- every minute (`MAIN_LANDING`).
create index if not exists spawn_events_landing
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('task.landed', 'source.moved',
                                                      'deploy.finished');

-- The backup records, found without reading the rest of the stream: a run
-- reads the ones before it to decide its tiers and its bundle's base.
create index if not exists spawn_events_backup
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type'
          in ('backup.dumped', 'backup.bundled', 'backup.verified');

-- The alert transitions, found without reading the rest of the stream.
create index if not exists spawn_events_alert
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' in ('alert.fired', 'alert.cleared');

-- The `source.moved` records (deploys), found without reading the rest of
-- the stream: the dispatcher reads the latest on every step
-- (`LATEST_SOURCE_MOVED`).
create index if not exists spawn_events_source_moved
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved';

-- The `no_room` gate records that escalate, found without reading the rest
-- of the stream (the dispatcher reads them on every step).
create index if not exists spawn_events_gate_room
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'no_room'
      and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';

-- The `host_fault` gate records that escalate (the second host fault in a
-- row), found the same way.
create index if not exists spawn_events_gate_host_fault
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
      and kind -> 'detail' -> 'record' ->> 'escalate' = 'true';

-- The `host_fault` gate records whose base disagreed with itself and that
-- carry `alert` (the mission's third in a row, objective 033), found the
-- same way: the dispatcher's digest takes each to the supervisor once.
create index if not exists spawn_events_gate_base_disagrees
    on spawn_events (session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
      and kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
      and kind -> 'detail' -> 'record' ->> 'evidence' = 'base_disagrees'
      and kind -> 'detail' -> 'record' ->> 'alert' = 'true';

-- A task's stages, oldest first: `[{stage, verdict?, at_ms, took_ms?}]`.
-- `stage` is the record type without `task.`; `verdict` is a gate's verdict
-- or a review's (`accepted`, `rejected`); `took_ms` is the time since the
-- task's previous record (none on the first). Runs as the owner, so the
-- supervisor's login, which may not read `spawn_events`, reads it too.
create or replace function spawn_task_stages(p_task bigint)
returns jsonb language sql stable security definer as $$
    -- A verdict's `class`, `inputs` and `env` (objective 035) as recorded,
    -- their nulls kept (a controller that was unknown, a run that printed
    -- no toolchain); a record from before them shows none.
    select coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
               'stage', substr(s.type, 6), 'verdict', s.verdict, 'at_ms', s.at_ms,
               'took_ms', s.at_ms - s.previous_ms))
               || s.binding order by s.seq), '[]'::jsonb)
      from (select e.session_seq as seq, r.record ->> 'type' as type,
                   case when r.record ->> 'type' = 'task.gated' then
                     r.record - array(select k from jsonb_object_keys(r.record) k
                                       where k not in ('class', 'inputs', 'env', 'head_inputs'))
                   -- A move (objective 239): from and to whose session, by whom.
                   when r.record ->> 'type' = 'task.stolen' then
                     jsonb_build_object('from', r.record ->> 'from_session',
                                        'to', r.record ->> 'to_session',
                                        'by', r.record ->> 'by')
                   else '{}'::jsonb end as binding,
                   case r.record ->> 'type'
                     when 'task.gated' then r.record ->> 'verdict'
                     when 'task.reviewed' then
                       case when (r.record ->> 'accepted')::boolean then 'accepted'
                            else 'rejected' end
                   end as verdict,
                   e.recorded_at_ms as at_ms,
                   lag(e.recorded_at_ms) over (order by e.session_seq) as previous_ms
              from spawn_events e
             cross join lateral (select e.kind -> 'detail' -> 'record' as record) r
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and (e.kind -> 'detail' -> 'record' ->> 'id') = p_task::text
               and r.record ->> 'type' like 'task.%') s
$$;

-- A database from before the control stream has rows and no records. Each
-- row becomes one `legacy.imported` record, once.
do $$
declare
    v_row record;
begin
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    if exists (select 1 from spawn_events where session_id = 'session_control')
       or not exists (select 1 from mission_missions union all select 1 from mission_residents) then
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
        select name, row from spawn_legacy_rows
         order by part, ord
    loop
        perform spawn_control_record(jsonb_build_object(
            'type', 'legacy.imported', 'table', v_row.name, 'row', v_row.row));
    end loop;
end
$$;

-- The closure rule's functions: search_path pinned, closed to public.
do $$
declare
    v_function text;
begin
    foreach v_function in array array[
        'spawn_task_may_continue(text, text, boolean, text)',
        'spawn_task_may_move(bigint, text)',
        'spawn_task_record_cancelled(bigint[])', 'spawn_task_cancel_by()'] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_function, current_schema());
        execute format('revoke execute on function %s from public', v_function);
    end loop;
end
$$;

-- The reassign's rule, offered on the fleet board, and the executions a
-- Bridge vouches for: the reader runs them.
do $$
begin
    execute format('alter function spawn_watched(text, text) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_watched(text, text) from public';
    execute format('grant execute on function spawn_watched(text, text) to %I',
                   spawn_login_role('spawn_reader'));
    execute format('alter function spawn_task_may_reassign(bigint) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_task_may_reassign(bigint) from public';
    execute format('grant execute on function spawn_task_may_reassign(bigint) to %I',
                   spawn_login_role('spawn_reader'));
end
$$;

-- Closes and retirements from before the closure rule left work open that
-- the rule drops (a dropped mission's delivered task, a retired resident's
-- report): each such task is recorded cancelled, once.
do $$
declare
    v_task bigint;
begin
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    for v_task in
        select k.id from mission_tasks k
          join mission_missions m on m.id = k.mission_id
          left join mission_residents r on r.agent_id = k.agent_id
         where not spawn_task_may_continue(k.state, m.state, m.gate is not null, r.state)
         order by k.id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task,
                                                        'by', 'spawn-migrate'));
    end loop;
end
$$;

-- Closes and retirements from before their writers recorded what they
-- cancelled (spawn_task_record_cancelled) left tasks the fold cancelled with
-- no record of it: their stages end at `assigned`, `delivered` or
-- `reported`. Each cancelled task whose last `task.%` record closes nothing
-- is recorded cancelled, once: a task that ends with `task.cancelled`,
-- `task.aborted` or `task.over_budget` (cancelled over budget, its work
-- kept) gets none, and neither does a row
-- from before the control stream (`legacy.imported`, no `task.%` records).
do $$
declare
    v_task bigint;
begin
    perform pg_advisory_xact_lock(1399957402, 0);
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    for v_task in
        select k.id
          from mission_tasks k
          join (select distinct on (r.record ->> 'id') r.record ->> 'id' as id,
                       r.record ->> 'type' as type
                  from spawn_events e
                 cross join lateral (select e.kind -> 'detail' -> 'record' as record) r
                 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                   and r.record ->> 'type' like 'task.%'
                 order by r.record ->> 'id', e.session_seq desc) last on last.id = k.id::text
         where k.state = 'cancelled'
           and last.type not in ('task.cancelled', 'task.aborted', 'task.over_budget')
         order by k.id
    loop
        perform spawn_control_record(jsonb_build_object('type', 'task.cancelled', 'id', v_task,
                                                        'by', 'spawn-migrate'));
    end loop;
end
$$;

-- Fold the sessions the projection is missing or behind on: runs after the
-- L2(0) control migration blocks above so schema migration strictly obeys
-- L2 -> L3 order; each session is locked under L3 NS_SESSION
-- (1399957401, hashtext(session_id)) in ascending lock-key order.
select spawn_session_fold(f.session_id)
from (select e.session_id, max(e.session_seq) as last_seq
      from spawn_events e
     where e.session_id <> 'session_control'
     group by e.session_id) f
left join spawn_session_state p on p.session_id = f.session_id
where p.last_session_seq is distinct from f.last_seq
order by hashtext(f.session_id), f.session_id;

-- Experience (objective 043; docs/fleet-architecture.md §4): decisions,
-- interventions, outcomes and escalations, one row per item with `at_ms`
-- (when it counts), derived from the log alone, so every reader (the
-- scorecard's "How the fleet decides", `/api/fleet`'s ladder, RSI) counts
-- the same rows. Views read with their owner's rights: the reader selects
-- them with every table, the supervisor by the grant below. The helper
-- views (`spawn_experience_*`, `spawn_task_spans`, `spawn_mission_spans`)
-- fold the control stream as the scorecard does (docs/design.md §15):
-- a task's interval runs from each assignment to its first closing record,
-- a review accepted closes only on a mission without a gate as of that
-- review, and a record that names a closed task changes nothing.

-- A JSON number, or a number written as text, as a bigint; null otherwise.
create or replace function spawn_experience_int(p_value jsonb) returns bigint
language sql immutable parallel safe as $$
    select case
             when jsonb_typeof(p_value) = 'number' and (p_value #>> '{}') ~ '^-?[0-9]{1,18}$'
               then (p_value #>> '{}')::bigint
             when jsonb_typeof(p_value) = 'string' and btrim(p_value #>> '{}') ~ '^-?[0-9]{1,18}$'
               then btrim(p_value #>> '{}')::bigint
           end $$;

-- The control records by the ids the experience views look them up by,
-- each lookup "the first or latest record of this task (mission) after a
-- seq": spawn_task_spans' closing record (`record -> 'id'`), and
-- spawn_experience_settings' and spawn_experience_assignments' (`id`, or a
-- legacy row's `row -> 'id'`). Without them each lookup decoded the whole
-- control stream, once per assignment: /api/interventions took 12 s and the
-- scorecard's window 61 s on a copy of the live log of 2026-11-11 (2736
-- control records), 0.5 s and 1.1 s with them.
create index if not exists spawn_events_control_record_int_id
    on spawn_events (spawn_experience_int(kind -> 'detail' -> 'record' -> 'id'), session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';
create index if not exists spawn_events_control_record_row_id
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'id')),
                     session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded';

-- The control records, in stream order.
create or replace view spawn_experience_records as
select e.session_seq as seq,
       e.recorded_at_ms as at_ms,
       e.kind -> 'detail' -> 'record' ->> 'type' as type,
       e.kind -> 'detail' -> 'record' as record
from spawn_events e
where e.session_id = 'session_control' and e.event_name = 'control.recorded';

-- Each record that sets a mission's settings: `mission.added` (no gate,
-- accepted by review), `mission.configured` and a legacy mission row.
create or replace view spawn_experience_settings as
select r.seq,
       spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as mission_id,
       case when r.type = 'mission.added' then false
            else coalesce(jsonb_typeof(coalesce(r.record -> 'gate', r.record -> 'row' -> 'gate')), 'null')
                 <> 'null' end as gated,
       case when r.type = 'mission.added' then true
            else case when jsonb_typeof(coalesce(r.record -> 'accept', r.record -> 'row' -> 'accept'))
                               = 'string'
                      then coalesce(r.record -> 'accept', r.record -> 'row' -> 'accept') #>> '{}' = 'review'
                      else true end end as review
from spawn_experience_records r
where r.type in ('mission.added', 'mission.configured')
   or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_missions');

-- Every assignment of a task (a `task.assigned`, or a legacy task row at its
-- row's creation), with the next assignment of the same task after it.
create or replace view spawn_experience_assignments as
select a.*, lead(a.seq) over (partition by a.task_id order by a.seq) as next_seq
from (
    select r.seq,
           r.type,
           spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
           spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
               as mission_id,
           case when r.type = 'task.assigned' then r.at_ms
                else coalesce(spawn_experience_int(r.record -> 'row' -> 'created_at_ms'), r.at_ms)
           end as assigned_at_ms,
           coalesce(r.record ->> 'created_by', r.record -> 'row' ->> 'created_by') as created_by,
           spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective'))
               as objective,
           coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') as brief,
           r.record
      from spawn_experience_records r
     where r.type = 'task.assigned'
        or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks')
) a
where a.task_id is not null and a.mission_id is not null;

-- Each assignment's interval: from the assignment to its first closing
-- record before the task's next assignment (`closed_at_ms` null while
-- open), with that record's outcome; a legacy row closed as its row says
-- (at its `updated_at_ms`, no outcome: no record of one).
create or replace view spawn_task_spans as
select a.task_id,
       a.mission_id,
       a.seq as assigned_seq,
       a.assigned_at_ms,
       coalesce(c.at_ms, l.closed_at_ms) as closed_at_ms,
       c.seq as closed_seq,
       c.outcome,
       c.by,
       a.created_by,
       a.objective,
       a.brief
from spawn_experience_assignments a
left join lateral (
    select case when a.type = 'legacy.imported'
                     and (a.record -> 'row' ->> 'state' in ('cancelled', 'landed')
                          or (a.record -> 'row' ->> 'state' = 'accepted'
                              and not coalesce((select s.gated from spawn_experience_settings s
                                                 where s.mission_id = a.mission_id and s.seq < a.seq
                                                 order by s.seq desc limit 1), false)))
                then coalesce(spawn_experience_int(a.record -> 'row' -> 'updated_at_ms'),
                              (select r.at_ms from spawn_experience_records r where r.seq = a.seq))
           end as closed_at_ms
) l on true
left join lateral (
    select r.seq,
           r.at_ms,
           case r.type when 'task.landed' then 'landed'
                       when 'task.reviewed' then 'accepted'
                       when 'task.cancelled' then 'cancelled'
                       when 'task.aborted' then 'aborted'
                       when 'task.over_budget' then 'over_budget' end as outcome,
           r.record ->> 'by' as by
      from spawn_experience_records r
     where l.closed_at_ms is null
       and r.seq > a.seq and (a.next_seq is null or r.seq < a.next_seq)
       and spawn_experience_int(r.record -> 'id') = a.task_id
       and (r.type in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget')
            or (r.type = 'task.reviewed'
                and lower(r.record ->> 'accepted') in ('true', 't')
                and not coalesce((select s.gated from spawn_experience_settings s
                                   where s.mission_id = a.mission_id and s.seq < r.seq
                                   order by s.seq desc limit 1), false)))
     order by r.seq
     limit 1
) c on true;

-- Each mission's open span: from its `mission.added` to its first
-- `mission.closed` after (null while open); a legacy mission row from its
-- row's creation to its update when the row is closed.
create or replace view spawn_mission_spans as
select m.mission_id, m.text, m.opened_at_ms, m.closed_at_ms
from (
    select spawn_experience_int(r.record -> 'id') as mission_id,
           r.record ->> 'text' as text,
           r.at_ms as opened_at_ms,
           (select c.at_ms from spawn_experience_records c
             where c.type = 'mission.closed' and c.seq > r.seq
               and spawn_experience_int(c.record -> 'id') = spawn_experience_int(r.record -> 'id')
             order by c.seq limit 1) as closed_at_ms
      from spawn_experience_records r
     where r.type = 'mission.added'
    union all
    select spawn_experience_int(r.record -> 'row' -> 'id'),
           r.record -> 'row' ->> 'text',
           coalesce(spawn_experience_int(r.record -> 'row' -> 'created_at_ms'), r.at_ms),
           case when coalesce(r.record -> 'row' ->> 'state', 'open') not in ('open', 'active')
                then coalesce(spawn_experience_int(r.record -> 'row' -> 'updated_at_ms'), r.at_ms) end
      from spawn_experience_records r
     where r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_missions'
) m
where m.mission_id is not null;

-- A person's intents (objective 049; docs/fleet-architecture.md §0): a
-- command of the board or the CLI (principal `human` or `spawn`) continues
-- the intent of the latest earlier command of the same principal, session
-- and action (the whole JSON, as jsonb) when that one finished failed at or
-- before this one was created, at most 60 minutes before it; otherwise it
-- starts one. From the records alone, never the text's meaning. One row per
-- intent: its time (its first command's creation), its first command's id,
-- its commands in order and their count, and its outcome, its last
-- command's (`taken`, `failed`, `pending` while unfinished). The arrays
-- after give each command's creation, finish and result in the same order,
-- so a reader can take the intent as it stood at an earlier time (the
-- commands created before it, the last one's result if it finished before).
create or replace view spawn_human_intents as
with person as (
    select c.id, c.principal, c.agent_id, c.session_id, c.action, c.created_at_ms,
           c.finished_at_ms, c.succeeded,
           lag(c.succeeded) over k as prev_succeeded,
           lag(c.finished_at_ms) over k as prev_finished_at_ms
      from spawn_commands c
     where c.principal in ('human', 'spawn')
    window k as (partition by c.principal, c.session_id, c.action order by c.id)
), marked as (
    select p.*,
           not coalesce(p.prev_succeeded is false
                        and p.prev_finished_at_ms <= p.created_at_ms
                        and p.created_at_ms - p.prev_finished_at_ms <= 3600000, false) as starts
      from person p
), chained as (
    select m.*,
           sum(case when m.starts then 1 else 0 end)
               over (partition by m.principal, m.session_id, m.action order by m.id) as chain
      from marked m
), intents as (
    select min(c.created_at_ms) as at_ms,
           min(c.id) as intent,
           c.principal,
           (array_agg(c.agent_id order by c.id))[1] as agent_id,
           c.session_id,
           array_agg(c.id order by c.id) as commands,
           count(*) as attempts,
           (array_agg(c.finished_at_ms order by c.id desc))[1] as last_finished_at_ms,
           (array_agg(c.succeeded order by c.id desc))[1] as last_succeeded,
           array_agg(c.created_at_ms order by c.id) as created_at_ms,
           array_agg(c.finished_at_ms order by c.id) as finished_at_ms,
           array_agg(c.succeeded order by c.id) as succeeded,
           (array_agg(c.action order by c.id))[1] as action
      from chained c
     group by c.principal, c.session_id, c.action, c.chain
)
select i.at_ms, i.intent, i.principal, i.agent_id, i.session_id, i.commands, i.attempts,
       case when i.last_finished_at_ms is null then 'pending'
            when i.last_succeeded then 'taken'
            else 'failed' end as outcome,
       i.created_at_ms, i.finished_at_ms, i.succeeded, i.action
from intents i;

-- Every decision: each judgement at its time (tier `rules` when the rules
-- judged, else `model`), each command at its creation, by its principal's
-- tier (`dispatcher`, `supervisor`, `liveness`, any other principal as its
-- own tier), and each intent of a person (the board's and the CLI's
-- commands, `spawn_human_intents`: a refused command sent again is one) at
-- its time, tier `human`. `source`: the judge or the principal.
create or replace view spawn_decisions as
select j.recorded_at_ms as at_ms,
       case when j.observation ->> 'judge' = 'rules' then 'rules' else 'model' end as tier,
       j.session_id,
       j.agent_id,
       coalesce(j.observation ->> 'judge', 'model') as source
from agent_judgements j
union all
select c.created_at_ms,
       case c.principal when 'spawn-dispatch' then 'dispatcher'
                        when 'spawn_supervisor' then 'supervisor'
                        when 'spawn-liveness' then 'liveness'
                        else c.principal end,
       c.session_id,
       c.agent_id,
       c.principal
from spawn_commands c
where c.principal not in ('human', 'spawn')
union all
select i.at_ms, 'human', i.session_id, i.agent_id, i.principal
from spawn_human_intents i;

-- The assignment records (a `task.assigned`, a legacy task row) by mission
-- and objective, and by mission and brief: spawn_interventions finds a
-- cancelled task's attempts of the same work and the next assignment of it
-- by these, never by reading the rest of the control stream.
create index if not exists spawn_events_control_assignment_objective
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'mission_id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'mission_id')),
                     spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'objective',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'objective')),
                     session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
           or (kind -> 'detail' -> 'record' ->> 'type' = 'legacy.imported'
               and kind -> 'detail' -> 'record' ->> 'table' = 'mission_tasks'));
create index if not exists spawn_events_control_assignment_brief
    on spawn_events (spawn_experience_int(coalesce(kind -> 'detail' -> 'record' -> 'mission_id',
                                                   kind -> 'detail' -> 'record' -> 'row' -> 'mission_id')),
                     md5(coalesce(kind -> 'detail' -> 'record' ->> 'brief',
                                  kind -> 'detail' -> 'record' -> 'row' ->> 'brief')),
                     session_seq)
    where session_id = 'session_control' and event_name = 'control.recorded'
      and (kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
           or (kind -> 'detail' -> 'record' ->> 'type' = 'legacy.imported'
               and kind -> 'detail' -> 'record' ->> 'table' = 'mission_tasks'));

-- The control records of a type, by time: a window's records of a type
-- (spawn_interventions' assignments and resumptions of `[$1, $2)`) and the
-- newest record of a type (host.rs's NEWEST_PASSED, spelled as it spells
-- the type) are read without reading the stream, under a generic plan too
-- (the window and the type parameters).
create index if not exists spawn_events_control_record_type
    on spawn_events ((kind -> 'detail' -> 'record' ->> 'type'), recorded_at_ms, id)
    where session_id = 'session_control' and event_name = 'control.recorded';

-- Every intervention, exactly the scorecard's (docs/design.md §15, autonomy
-- (a)-(d)): `command`, a person's intent (`spawn_human_intents`: a refused
-- command sent again is one), at its time, `command_id` its first command;
-- `resume`, a `mission.resumed` or the owner's release of a pause
-- (`mission.unpaused`); `pause`, the owner's `mission.paused`; `owner_task`, a task a person assigned on
-- a mission accepted by review; `cancel_reassign`, a person's cancellation
-- of an open task followed by the same work (the same objective, or without
-- one the same brief) assigned again in the mission, at that assignment
-- (`task_id` the new task, `cancelled_task_id` the one cancelled).
--
-- Each kind's time is a column of its base scan, so a reader's window
-- (`at_ms >= $1 and at_ms < $2`, under a generic plan too, or bounds that
-- are values such as `(select ms from now)`; never a join with another
-- relation, which is applied after the whole history) reaches the scan
-- and the read grows with the window, not the log (the view before worked
-- the whole history out and bounded it last: 1.1 s on the live log of
-- 2026-11-13). A reassignment starts from the assignment (`task.assigned`,
-- in the window by spawn_events_control_record_type): the earlier assignments of the
-- same work in its mission (its objective, or without one its brief:
-- spawn_events_control_assignment_objective, _brief), each one's span closed
-- as spawn_task_spans closes it (its next assignment and first closing
-- record by the task's id; a legacy row its row closed has no closing
-- record), kept when a person cancelled it and no assignment of that work
-- came between: this assignment is its reassignment. The view before is
-- the tests' oracle (tests/experience.rs). A further kind is one more
-- branch whose time is its base scan's.
create or replace view spawn_interventions as
select i.at_ms, 'command'::text as kind, null::bigint as mission_id,
       null::bigint as task_id, i.intent as command_id, null::bigint as cancelled_task_id
from spawn_human_intents i
union all
select r.at_ms, case r.type when 'mission.paused' then 'pause' else 'resume' end,
       spawn_experience_int(r.record -> 'id'), null, null, null
from spawn_experience_records r
where r.type in ('mission.resumed', 'mission.paused', 'mission.unpaused')
  and spawn_experience_int(r.record -> 'id') is not null
union all
select r.at_ms, 'owner_task', a.mission_id, a.task_id, null, null
  from spawn_experience_records r
 cross join lateral (
       select spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
                  as mission_id) a
 where r.type = 'task.assigned'
   and a.task_id is not null and a.mission_id is not null
   and coalesce(r.record ->> 'created_by', r.record -> 'row' ->> 'created_by') = 'human'
   and coalesce((select s.review from spawn_experience_settings s
                  where s.mission_id = a.mission_id and s.seq < r.seq
                  order by s.seq desc limit 1), true)
union all
select w.at_ms, 'cancel_reassign', n.mission_id, n.task_id, null, p.task_id
  from spawn_experience_records w
 cross join lateral (
       select w.seq,
              spawn_experience_int(coalesce(w.record -> 'id', w.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(w.record -> 'mission_id', w.record -> 'row' -> 'mission_id'))
                  as mission_id,
              spawn_experience_int(coalesce(w.record -> 'objective', w.record -> 'row' -> 'objective'))
                  as objective,
              coalesce(w.record ->> 'brief', w.record -> 'row' ->> 'brief') as brief) n
 cross join lateral (
       -- The earlier assignments of n's work in its mission: of its
       -- objective, or (one without an objective) of its brief.
       select r.seq, r.type, r.record,
              spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as task_id,
              spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective'))
                  as objective,
              coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') as brief
         from spawn_experience_records r
        where (r.type = 'task.assigned'
               or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks'))
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
              = n.mission_id
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective'))
              = n.objective
          and r.seq < n.seq
       union all
       select r.seq, r.type, r.record,
              spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')),
              null::bigint,
              coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')
         from spawn_experience_records r
        where (r.type = 'task.assigned'
               or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_tasks'))
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
              = n.mission_id
          and md5(coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')) = md5(n.brief)
          and coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') = n.brief
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective'))
              is null
          and r.seq < n.seq
     ) p
 -- Its span, as spawn_task_spans closes it: up to the task's next
 -- assignment; a legacy row its row closed has no closing record. Found
 -- among the task's own records (spawn_events_control_record_row_id, by
 -- its id and seq), the first that is an assignment. The type test is
 -- spelled so that no assignment index (_objective, _brief: their
 -- predicate) applies: by one of them this lookup walked every later
 -- assignment of the log for each cancelled attempt (a 7-day window 1.4 s
 -- on the live log of 2026-11-13, more as history followed it).
 left join lateral (
       select r.seq as next_seq
         from spawn_experience_records r
        where spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) = p.task_id
          and r.seq > p.seq
          and r.type in ('task.assigned', 'legacy.imported')
          and (r.type = 'task.assigned' or r.record ->> 'table' = 'mission_tasks')
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
              is not null
        order by r.seq
        limit 1) x on true
 cross join lateral (
       select r.seq, r.type, r.record
         from spawn_experience_records r
        where r.seq > p.seq and (x.next_seq is null or r.seq < x.next_seq)
          and spawn_experience_int(r.record -> 'id') = p.task_id
          and (r.type in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget')
               or (r.type = 'task.reviewed'
                   and lower(r.record ->> 'accepted') in ('true', 't')
                   and not coalesce((select s.gated from spawn_experience_settings s
                                      where s.mission_id = n.mission_id and s.seq < r.seq
                                      order by s.seq desc limit 1), false)))
        order by r.seq
        limit 1) c
 where w.type = 'task.assigned'
   and n.task_id is not null and n.mission_id is not null and p.task_id is not null
   and not (p.type = 'legacy.imported'
            and (p.record -> 'row' ->> 'state' in ('cancelled', 'landed')
                 or (p.record -> 'row' ->> 'state' = 'accepted'
                     and not coalesce((select s.gated from spawn_experience_settings s
                                        where s.mission_id = n.mission_id and s.seq < p.seq
                                        order by s.seq desc limit 1), false))))
   and c.type = 'task.cancelled' and c.seq < n.seq
   and (jsonb_typeof(c.record -> 'by') is distinct from 'string' or c.record ->> 'by' = 'human')
   -- No assignment of the cancelled task's work came between: n is the
   -- first after the cancellation (of its objective; without one, of its
   -- brief, whatever objective that assignment has).
   and (p.objective is null or not exists (
       select 1 from spawn_experience_records r
        where r.type = 'task.assigned' and r.seq > c.seq and r.seq < n.seq
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
              = n.mission_id
          and spawn_experience_int(coalesce(r.record -> 'objective', r.record -> 'row' -> 'objective'))
              = p.objective
          and spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) is not null))
   and (p.objective is not null or not exists (
       select 1 from spawn_experience_records r
        where r.type = 'task.assigned' and r.seq > c.seq and r.seq < n.seq
          and spawn_experience_int(coalesce(r.record -> 'mission_id', r.record -> 'row' -> 'mission_id'))
              = n.mission_id
          and md5(coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief')) = md5(p.brief)
          and coalesce(r.record ->> 'brief', r.record -> 'row' ->> 'brief') = p.brief
          and spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) is not null));

-- Each task's closing record: `landed`, `accepted` (a review that closes it),
-- `cancelled`, `aborted` or `over_budget`; `by`, the record's own.
create or replace view spawn_outcomes as
select t.closed_at_ms as at_ms, t.outcome, t.task_id, t.mission_id, t.by
from spawn_task_spans t
where t.outcome is not null;

-- Every escalation: each distinct tag of the dispatcher's inputs into the
-- supervisor (`Escalation::tag`, `<session> <id>`; a charter's tag and a
-- coordinator view's, `context <digest>`, are not one), once, at the first
-- command that carried it.
create or replace view spawn_escalations as
select distinct on (g.tag) c.created_at_ms as at_ms, g.tag, c.id as command_id
from spawn_commands c
cross join lateral jsonb_array_elements_text(
    case when jsonb_typeof(c.action -> 'tags') = 'array' then c.action -> 'tags'
         else '[]'::jsonb end) g(tag)
where c.principal = 'spawn-dispatch' and c.session_id = 'session_supervisor'
  and c.action ->> 'type' = 'input' and g.tag like '% %' and g.tag not like 'charter %'
  and g.tag not like 'context %'
order by g.tag, c.id;

revoke all on mission_missions, mission_residents, mission_tasks, mission_source_holds,
               mission_source_reds, mission_source_red_probes, spawn_alerts,
               mission_retired_objectives,
               grading_presets, coord_contracts, coord_leases, coord_decisions from public;
-- Every mission function: search_path pinned, closed to public. The
-- supervisor may call the ones it decides with; the rest are the owner's
-- (humans, the dispatcher, the integrator).
do $$
declare
    v_function text;
begin
    foreach v_function in array array[
        'spawn_mission_add(text, jsonb, text)', 'spawn_mission_close(bigint, text, text)',
        'spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb, text, text)',
        'spawn_task_review(bigint, boolean, text, integer, text, text, text)',
        'spawn_task_cancel(bigint)', 'spawn_task_reissue(bigint, jsonb)',
        'spawn_task_restart(bigint, text)', 'spawn_task_reassign(bigint, text)',
        'spawn_task_restart_as(bigint, text, text, text)', 'spawn_task_reassign_as(bigint, text, text, text)',
        'spawn_resident_propose(text, text, text)',
        'spawn_resident_retire(text)', 'spawn_resident_approve(text)',
        'spawn_task_steal(bigint, text, text, text)', 'spawn_cancel_notice_untold(text)',
        'spawn_task_delivered(bigint, bigint)',
        'spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint, text, bigint)',
        'spawn_task_local_delivery_claimed(bigint)',
        'spawn_task_delivery_submit(bigint, text, text, text, text, jsonb, bigint)',
        'spawn_agent_remote_return_gen(text)', 'spawn_agent_handoff_gen(text)',
        'spawn_task_remote_job(bigint)',
        'spawn_task_is_remote_delivery(bigint)',
        'spawn_session_local_submit(text, text, text, text, jsonb)',
        'spawn_remote_job_dead_unalerted(text, text, text, bigint)',
        'spawn_task_reported_remote(bigint, text, text, text, jsonb, text)',
        'spawn_task_report_lock(bigint)',
        'spawn_task_remote_return_current(bigint, text, bigint)',
        'spawn_task_remote_return_reserve(bigint, text, bigint, text, text, text, bigint)',
        'spawn_task_remote_return_held(bigint, text, bigint, text, text)',
        'spawn_task_remote_return_release(bigint, text, bigint, text)',
        'spawn_task_remote_return_uncertain(bigint, text, bigint, text)',
        'spawn_task_remote_return_settled(bigint, text, bigint, text)',
        'spawn_task_remote_return_reservation(bigint)',
        'spawn_task_report_record(bigint, text, text, jsonb, text, text)',
        'spawn_task_reported(bigint, text)',
        'spawn_task_reported(bigint, text, text, jsonb, text)',
        'spawn_task_contract(text)', 'spawn_decision_record(text)',
        'spawn_task_drifted(jsonb)',
        'spawn_task_report_unfinished(bigint, text, jsonb, text, bigint)',
        'spawn_task_report_unfinished_recorded(bigint, text)',
        'spawn_task_fork_failed(bigint, bigint, text, text)',
        'spawn_control_apply(jsonb, bigint, bigint)', 'spawn_control_record(jsonb)',
        'spawn_control_record_keyed(jsonb, text)',
        'spawn_control_refold()', 'spawn_mission_configure(bigint, text, text, jsonb, jsonb)',
        'spawn_mission_reconfigure(bigint, jsonb)', 'spawn_settings_merge(jsonb, jsonb, text)',
        'spawn_mission_resume(bigint)', 'spawn_mission_pause(bigint, text)',
        'spawn_integrator_record(jsonb)',
        'spawn_source_moved(text, text, text)', 'spawn_host_record(jsonb)',
        'spawn_node_record(jsonb)',
        'spawn_alert_record(jsonb)', 'spawn_backup_record(jsonb)',
        'spawn_deploy_record(jsonb)', 'spawn_verification_record(jsonb)',
        'spawn_objective_retire(jsonb)', 'spawn_cost_record(jsonb)',
        'spawn_cost_usd(jsonb, bigint, bigint, bigint, bigint)',
        'spawn_cost_archive_record(jsonb, jsonb)',
        'spawn_cost_session_record(jsonb, jsonb, jsonb)',
        'spawn_objective_assign(bigint, integer, text, text, bigint, text, integer, text, jsonb)',
        'spawn_task_stages(bigint)',
        'spawn_landing_hold(bigint)', 'spawn_landing_release()',
        'spawn_source_holdable(text)', 'spawn_source_hold_lock(text)',
        'spawn_source_hold(text, text, integer, text)', 'spawn_source_release(text)',
        'spawn_source_push_request(text, text, text, boolean, boolean, text)',
        'spawn_source_push_hold()',
        'spawn_task_reroute(bigint, text, integer, integer)',
        'spawn_grading_apply(jsonb, bigint, bigint)', 'spawn_grading_record(jsonb)',
        'spawn_grading_refold()',
        -- N252 self-heal batch RC3: owner-only mission repair-signal read in
        -- the core mission section (outside the stripped S1 ledger block).
        'spawn_mission_auto_resume_signals(bigint, bigint)'] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_function, current_schema());
        execute format('revoke execute on function %s from public', v_function);
    end loop;
    foreach v_function in array array[
        'spawn_mission_add(text, jsonb, text)', 'spawn_mission_close(bigint, text, text)',
        'spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb, text, text)',
        'spawn_task_review(bigint, boolean, text, integer, text, text, text)',
        'spawn_task_cancel(bigint)', 'spawn_task_restart(bigint, text)',
        'spawn_task_reassign(bigint, text)', 'spawn_resident_propose(text, text, text)',
        'spawn_resident_retire(text)', 'spawn_task_stages(bigint)',
        'spawn_objective_retire(jsonb)', 'spawn_task_reroute(bigint, text, integer, integer)',
        'spawn_task_contract(text)', 'spawn_decision_record(text)'] loop
        execute format('grant execute on function %s to %I', v_function,
                       spawn_login_role('spawn_supervisor'));
    end loop;
    execute format('grant select on mission_missions, mission_residents, mission_tasks, '
                   'mission_source_holds, mission_source_reds, mission_source_red_probes, '
                   'spawn_alerts, '
                   'mission_retired_objectives, grading_presets, '
                   'coord_contracts, coord_leases, coord_decisions, '
                   'spawn_alert_scores, spawn_decisions, spawn_interventions, spawn_outcomes, '
                   'spawn_escalations, spawn_human_intents to %I',
                   spawn_login_role('spawn_supervisor'));
end
$$;

-- The supervisor commands residents too (stop, steer).
insert into spawn_grants (principal, agent_id, scope) values
    ('spawn_supervisor', 'agent_resident_*', 'all')
on conflict (principal, agent_id) do nothing;

-- `spawn serve` connects with this login. It reads every table and writes
-- nothing, so the dashboard cannot change the log or the queue even if it is
-- tricked into running a query. Its password is set like the supervisor's.
-- The board it serves carries every task's stages. The publications of
-- nodes' returns under way (`spawn_remote_return_locks`, AR-5C) are the
-- owner's alone: taken back from every login on every apply, since
-- `revoke ... from public` does not take back the grant made above by name.
do $$
declare
    v_login text;
begin
    execute format('grant select on all tables in schema %I to %I', current_schema(),
                   spawn_login_role('spawn_reader'));
    execute format('grant execute on function spawn_task_stages(bigint) to %I',
                   spawn_login_role('spawn_reader'));
    -- The board and the dispatcher's stall facts name the job a delivered
    -- task waits on now, which is the end of that delivery's recovery
    -- chain (`spawn_task_remote_job`, SECURITY INVOKER over
    -- `spawn_events` and `spawn_remote_jobs`, both of which the table
    -- grant above already exposes to the reader).
    execute format('grant execute on function spawn_task_remote_job(bigint) to %I',
                   spawn_login_role('spawn_reader'));
    -- The board also tells a delivery to a node from a local one, which
    -- the chain reader cannot answer (it is fail-closed, so a chain it
    -- cannot trust reads as no job at all): the delivery record itself
    -- says so, over `spawn_events`, which the table grant above already
    -- exposes to the reader.
    execute format('grant execute on function spawn_task_is_remote_delivery(bigint) to %I',
                   spawn_login_role('spawn_reader'));
    -- The coordinator view (coord_view.rs) folds every open task's contract
    -- chain through spawn_coord_held_digests; that SECURITY INVOKER function
    -- and the walk-back helper it calls over an empty legacy row, plus the
    -- shared-extension predicate the walk uses, must be executable by the
    -- read-only login too. They only read coord_contracts (which the table
    -- grant already exposes) and return digests.
    execute format('grant execute on function spawn_coord_held_digests(bigint, integer) to %I',
                   spawn_login_role('spawn_reader'));
    execute format('grant execute on function spawn_coord_valid_digests(bigint, integer, text, jsonb) to %I',
                   spawn_login_role('spawn_reader'));
    execute format('grant execute on function spawn_coord_shared_extension(jsonb, jsonb) to %I',
                   spawn_login_role('spawn_reader'));
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on table spawn_remote_return_locks from %I',
                       spawn_login_role(v_login));
    end loop;
end
$$;

-- `spawn_append` is now SECURITY DEFINER, so it must not resolve names
-- through the caller's `search_path`.
do $$
begin
    execute format(
        'alter function spawn_append(text, text, text, text, text, jsonb)
             set search_path = %I, pg_temp',
        current_schema()
    );
    execute format(
        'alter function spawn_append_trusted(text, text, text, text, text, jsonb)
             set search_path = %I, pg_temp',
        current_schema()
    );
end
$$;


-- Universal file provenance (PV1): which change made each file as it is,
-- who made it (agent, execution, task, preset, model) and what it used.
-- Three append-only tables:
-- - `prov_changes`: one row per recorded change, keyed by its
--   `(change_id, rev)`; `base` and `result` are the tree digests before and
--   after it, `boundary` the point at which it was recorded.
-- - `prov_entries`: the paths a change touched, each with its content digest
--   before and after (null: absent), and `origin` the earlier change its
--   content came from (a revert, a cherry-pick, an import).
-- - `prov_edges`: what a change used, included, superseded or redacted;
--   `dst` names a change by its `change_id`, a tree digest (`result`) or a
--   content digest (`prov_entries.after`).
-- Every value is checked once, as it is written (rows are never changed):
-- non-empty ids, digests, domain and path, a revision from 1, a size of 0 or
-- more and an edge's detail a JSON object.
-- Only `spawn_prov_record_change` (owner only) writes them; every update,
-- delete and truncate is refused by trigger. The reader selects them.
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
    unique (change_id, rev)
);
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
    primary key (change, path)
);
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
    at_ms bigint not null
);
create index if not exists prov_edges_dst on prov_edges (dst);
create index if not exists prov_edges_src on prov_edges (src);

revoke all on prov_changes, prov_entries, prov_edges from public;

-- Provenance is never changed: what was recorded stays as recorded.
create or replace function spawn_prov_unchanged() returns trigger
language plpgsql as $$
begin
    raise exception 'provenance is append-only: % on % refused', lower(tg_op), tg_table_name
        using errcode = '42501';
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

-- A recorded change as `spawn_prov_record_change` compares it: the change's
-- columns but its id, its entries by path (without `change`) and its edges
-- in a fixed order (without `id` and `src`).
create or replace function spawn_prov_canonical(p_id bigint) returns jsonb
language sql stable as $$
    select jsonb_build_object(
        'change', (select to_jsonb(c) - 'id' from prov_changes c where c.id = p_id),
        'entries', (select coalesce(jsonb_agg(to_jsonb(n) - 'change' order by n.path), '[]'::jsonb)
                      from prov_entries n where n.change = p_id),
        'edges', (select coalesce(jsonb_agg(to_jsonb(e) - 'id' - 'src'
                                            order by e.kind, e.dst, e.at_ms, e.detail::text),
                                  '[]'::jsonb)
                    from prov_edges e where e.src = p_id))
$$;

-- Record one change (owner only), atomically: its `prov_changes` row from
-- `p_change` (an object of its columns but `id`; `attributed` defaults to
-- host), its `prov_entries` from `p_entries` (an array of objects of their
-- columns but `change`; `class` defaults to content) and its `prov_edges`
-- from `p_edges` (null or an array of objects of `kind`, `dst`, `detail`
-- (default {}) and `at_ms` (default the change's); `src` is the change).
-- Returns the change's id.
--
-- Idempotent: recording a `(change_id, rev)` already recorded with exactly
-- the same change, entries and edges returns the recorded id and writes
-- nothing; with anything different it is refused (23505, "recorded already
-- with different content") and nothing is written. An unknown key, a value
-- of the wrong type, a missing required column, a check's violation, a
-- path twice and an origin that names no change are refused likewise.
create or replace function spawn_prov_record_change(p_change jsonb, p_entries jsonb, p_edges jsonb)
returns bigint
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
    if p_edges is not null and jsonb_typeof(p_edges) <> 'null'
       and (jsonb_typeof(p_edges) <> 'array'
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
                                                                         else '[]'::jsonb end) e,
                          jsonb_object_keys(e) k
             where k not in ('kind', 'dst', 'detail', 'at_ms')) u;
    if v_unknown is not null then
        raise exception 'unknown provenance keys: %', v_unknown using errcode = '22023';
    end if;

    perform spawn_lock_migrate_shared();
    v_change := jsonb_populate_record(null::prov_changes, p_change);
    v_change.id := null;
    v_change.attributed := coalesce(v_change.attributed, 'host');
    v_given := jsonb_build_object(
        'change', to_jsonb(v_change) - 'id',
        'entries', (select coalesce(jsonb_agg(to_jsonb(n) - 'change' order by n.path), '[]'::jsonb)
                      from (select null::bigint as change, r.path, r.before, r.after, r.size,
                                   coalesce(r.class, 'content') as class, r.origin
                              from jsonb_populate_recordset(null::prov_entries, p_entries) r) n),
        'edges', '[]'::jsonb);
    -- The edges as given (their order is their ids'), with their defaults.
    select coalesce(jsonb_agg(jsonb_build_object('kind', r.kind, 'dst', r.dst,
                                                 'detail', coalesce(r.detail, '{}'::jsonb),
                                                 'at_ms', coalesce(r.at_ms, v_change.at_ms))
                              order by x.at),
                    '[]'::jsonb)
      into v_edges
      from jsonb_array_elements(case jsonb_typeof(p_edges) when 'array' then p_edges
                                                           else '[]'::jsonb end)
           with ordinality x(edge, at),
           jsonb_populate_record(null::prov_edges, x.edge) r;
    v_given := jsonb_set(v_given, '{edges}',
                         (select coalesce(jsonb_agg(e order by e ->> 'kind', (e ->> 'dst') collate "C",
                                                    (e ->> 'at_ms')::bigint, (e -> 'detail')::text),
                                          '[]'::jsonb)
                            from jsonb_array_elements(v_edges) e));

    insert into prov_changes (change_id, rev, kind, domain, agent_id, execution_id, task_id,
                              preset_id, model_label, transcript_ref, attributed, base, result,
                              boundary, at_ms)
    values (v_change.change_id, v_change.rev, v_change.kind, v_change.domain, v_change.agent_id,
            v_change.execution_id, v_change.task_id, v_change.preset_id, v_change.model_label,
            v_change.transcript_ref, v_change.attributed, v_change.base, v_change.result,
            v_change.boundary, v_change.at_ms)
    on conflict (change_id, rev) do nothing
    returning id into v_id;

    if v_id is null then
        -- Recorded already (by an earlier call, or one that committed while
        -- this one waited on the key): the same content is this one.
        select c.id into v_id from prov_changes c
         where c.change_id = v_change.change_id and c.rev = v_change.rev;
        if spawn_prov_canonical(v_id) is distinct from v_given then
            raise exception 'provenance change (%, %) is recorded already with different content',
                            v_change.change_id, v_change.rev
                using errcode = '23505';
        end if;
        return v_id;
    end if;

    insert into prov_entries (change, path, before, after, size, class, origin)
    select v_id, r.path, r.before, r.after, r.size, r.class, r.origin
      from jsonb_populate_recordset(null::prov_entries, v_given -> 'entries') r;
    insert into prov_edges (kind, src, dst, detail, at_ms)
    select r.kind, v_id, r.dst, r.detail, r.at_ms
      from jsonb_array_elements(v_edges) with ordinality x(edge, at),
           jsonb_populate_record(null::prov_edges, x.edge) r
     order by x.at;
    return v_id;
end $$;
do $$
begin
    execute format('alter function spawn_prov_canonical(bigint) set search_path = %I, pg_temp',
                   current_schema());
    execute format('alter function spawn_prov_record_change(jsonb, jsonb, jsonb) set search_path = %I, pg_temp',
                   current_schema());
    execute 'revoke execute on function spawn_prov_canonical(bigint) from public';
    execute 'revoke execute on function spawn_prov_record_change(jsonb, jsonb, jsonb) from public';
    -- The reader selects every relation (its parity with the rest of the
    -- schema); only the owner records.
    execute format('grant select on prov_changes, prov_entries, prov_edges to %I',
                   spawn_login_role('spawn_reader'));
end
$$;

-- D6 Phase 4 Step 1 (Issue #113 Fine Item 7.2): CAS snapshot ledger, atomic
-- ref CAS (`spawn_refs`), append-only ref history (`spawn_ref_log`), and
-- owner-only SECURITY DEFINER writers.

create or replace function spawn_d6_valid_parents(p_parents text[]) returns boolean
language sql immutable strict set search_path = pg_catalog, pg_temp as $$
    select coalesce(array_ndims(p_parents), 0) <= 1
       and not exists (
           select 1 from unnest(p_parents) as p(v)
            where v is null or v !~ '^sha256:[0-9a-f]{64}$'
       )
$$;
revoke execute on function spawn_d6_valid_parents(text[]) from public;

create table if not exists spawn_snapshots (
    id text collate "C" primary key check (id ~ '^sha256:[0-9a-f]{64}$'),
    git_oid text collate "C" not null unique check (git_oid ~ '^[0-9a-f]{40}$'),
    tree text collate "C" not null check (tree ~ '^sha256:[0-9a-f]{64}$'),
    parents text[] not null default '{}' check (spawn_d6_valid_parents(parents)),
    project text not null check (length(btrim(project)) > 0),
    state text not null default 'live' check (state in ('live', 'collected')),
    created_at_ms bigint not null
);
create index if not exists spawn_snapshots_project_state
    on spawn_snapshots (project, state, created_at_ms);

create table if not exists spawn_refs (
    project text not null check (length(btrim(project)) > 0),
    name text collate "C" not null check (length(btrim(name)) > 0),
    kind text not null check (kind in ('main', 'branch', 'wip', 'tag')),
    snapshot text collate "C" not null references spawn_snapshots (id),
    updated_at_ms bigint not null,
    primary key (project, name)
);
create index if not exists spawn_refs_snapshot on spawn_refs (snapshot);

create table if not exists spawn_ref_log (
    seq bigint generated always as identity primary key,
    project text not null check (length(btrim(project)) > 0),
    name text collate "C" not null check (length(btrim(name)) > 0),
    kind text not null check (kind in ('main', 'branch', 'wip', 'tag')),
    old_snapshot text collate "C" references spawn_snapshots (id),
    new_snapshot text collate "C" not null references spawn_snapshots (id),
    reason text not null default '',
    at_ms bigint not null
);
create index if not exists spawn_ref_log_project_name
    on spawn_ref_log (project, name, seq);

revoke all on spawn_snapshots, spawn_refs, spawn_ref_log from public;

-- PR#399 R3 F2c: explicit defense-in-depth revoke of the three D6 ledger
-- tables from this database's gateway role (`spawn_node_gateway_<db>`,
-- resolved through `spawn_login_role` — no role is literally named
-- `spawn_node_gateway`). The checkpoint path writes these tables only inside
-- the security-definer `spawn_node_gw_checkpoint` function (owner rights);
-- the gateway login itself must never read or write them directly (roles
-- tests assert 42501). Re-runnable: REVOKE on an absent grant is a no-op.
do $$
declare
    v_gw_role text := spawn_login_role('spawn_node_gateway');
begin
    execute format(
        'revoke all on table spawn_snapshots, spawn_refs, spawn_ref_log from %I',
        v_gw_role
    );
end $$;

-- Snapshot rows are immutable except for marking an unreferenced live snapshot
-- as collected (`live` -> `collected`). Deletes and truncates are forbidden.
create or replace function spawn_snapshots_guard() returns trigger
language plpgsql as $$
begin
    if tg_op = 'UPDATE' then
        if old.state = 'live' and new.state = 'collected'
           and new.id = old.id
           and new.git_oid = old.git_oid
           and new.tree = old.tree
           and new.parents is not distinct from old.parents
           and new.project = old.project
           and new.created_at_ms = old.created_at_ms then
            return new;
        end if;
        raise exception 'spawn_snapshots only allows live -> collected state transition'
            using errcode = '42501';
    end if;
    raise exception 'spawn_snapshots forbids %', lower(tg_op)
        using errcode = '42501';
end $$;
revoke execute on function spawn_snapshots_guard() from public;
drop trigger if exists spawn_snapshots_guard_row on spawn_snapshots;
create trigger spawn_snapshots_guard_row
    before update or delete on spawn_snapshots
    for each row execute function spawn_snapshots_guard();
drop trigger if exists spawn_snapshots_guard_truncate on spawn_snapshots;
create trigger spawn_snapshots_guard_truncate
    before truncate on spawn_snapshots
    for each statement execute function spawn_snapshots_guard();

-- `spawn_ref_log` is strictly append-only.
create or replace function spawn_ref_log_unchanged() returns trigger
language plpgsql as $$
begin
    raise exception 'spawn_ref_log is append-only: % refused', lower(tg_op)
        using errcode = '42501';
end $$;
revoke execute on function spawn_ref_log_unchanged() from public;
drop trigger if exists spawn_ref_log_unchanged on spawn_ref_log;
create trigger spawn_ref_log_unchanged
    before update or delete on spawn_ref_log
    for each row execute function spawn_ref_log_unchanged();
drop trigger if exists spawn_ref_log_untruncated on spawn_ref_log;
create trigger spawn_ref_log_untruncated
    before truncate on spawn_ref_log
    for each statement execute function spawn_ref_log_unchanged();

-- Record a snapshot idempotently (owner only) and return the canonical
-- snapshot id callers must reference afterwards (`spawn_ref_cas`,
-- `spawn_ref_land_main`). Returns `p_id` when newly inserted. When a row is
-- already recorded (also by a concurrent writer: `on conflict do nothing`
-- covers both the `id` primary key and `spawn_snapshots_git_oid_key`):
--   * same `id`: returns it when `(git_oid, tree, parents)` match;
--   * same `git_oid`, other `id`: returns the existing (canonical) id when
--     `(tree, parents)` match: the same Git commit content recorded
--     concurrently under another digest.
-- A snapshot is its content: `project` and `created_at_ms` are first-writer
-- metadata (the project whose import recorded it first, by its clock). Two
-- projects that share history (two spellings of one source, a mission and
-- the scratch work it came from) record the same rows, and the second
-- writer gets the canonical id, never a refusal: a row is storage, not a
-- grant (`spawn_ref_land_main` authorizes a landing by its verdict).
-- Anything else raises `23505`.
create or replace function spawn_snapshot_record(
    p_id text,
    p_git_oid text,
    p_tree text,
    p_parents text[],
    p_project text,
    p_created_at_ms bigint
) returns text
language plpgsql security definer as $$
declare
    v_parents text[] := coalesce(p_parents, '{}'::text[]);
    v_inserted text;
    v_existing spawn_snapshots%rowtype;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner records snapshots' using errcode = '42501';
    end if;
    if p_id is null or p_git_oid is null or p_tree is null
       or p_project is null or p_created_at_ms is null then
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
        if v_existing.git_oid = p_git_oid
           and v_existing.tree = p_tree
           and v_existing.parents is not distinct from v_parents then
            return v_existing.id;
        end if;
        raise exception 'snapshot % is recorded already with different content', p_id
            using errcode = '23505';
    end if;

    select * into v_existing from spawn_snapshots where git_oid = p_git_oid;
    if found then
        if v_existing.tree = p_tree
           and v_existing.parents is not distinct from v_parents then
            return v_existing.id;
        end if;
        raise exception 'git_oid % is recorded already as snapshot % with different content',
            p_git_oid, v_existing.id
            using errcode = '23505';
    end if;

    raise exception 'snapshot % conflicts with a row that is not visible', p_id
        using errcode = '23505';
end $$;

-- Compare-and-swap a non-main ref (`branch`, `wip`, `tag`) and append a
-- `spawn_ref_log` entry in the same transaction (owner only). Rejects `main`
-- refs (`42501`), which must advance through `spawn_ref_land_main`.
create or replace function spawn_ref_cas(
    p_project text,
    p_name text,
    p_kind text,
    p_expected text,
    p_new text,
    p_reason text default ''
) returns bigint
language plpgsql security definer as $$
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
        raise exception 'main refs must advance through spawn_ref_land_main'
            using errcode = '42501';
    end if;
    if p_kind is null or p_kind not in ('branch', 'wip', 'tag') then
        raise exception 'invalid ref kind %', p_kind using errcode = '22023';
    end if;
    if p_project is null or length(btrim(p_project)) = 0
       or p_name is null or length(btrim(p_name)) = 0
       or p_new is null then
        raise exception 'project, name and new snapshot must be non-empty'
            using errcode = '22023';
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
        raise exception 'existing main ref (%, %) must advance through spawn_ref_land_main',
                        p_project, p_name
            using errcode = '42501';
    end if;

    v_now := spawn_now_ms();
    if p_expected is null then
        if v_has_existing then
            raise exception 'ref CAS mismatch on (%, %): expected absent, found %',
                            p_project, p_name, v_existing.snapshot
                using errcode = '23P01';
        end if;
        insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
        values (p_project, p_name, p_kind, p_new, v_now);
    else
        if not v_has_existing then
            raise exception 'ref CAS mismatch on (%, %): expected %, ref does not exist',
                            p_project, p_name, p_expected
                using errcode = '23P01';
        end if;
        if v_existing.kind <> p_kind then
            raise exception 'ref kind mismatch on (%, %): existing %, requested %',
                            p_project, p_name, v_existing.kind, p_kind
                using errcode = '22023';
        end if;
        update spawn_refs
           set snapshot = p_new, updated_at_ms = v_now
         where project = p_project
           and name = p_name
           and kind = p_kind
           and kind <> 'main'
           and snapshot = p_expected;
        get diagnostics v_updated = row_count;
        if v_updated <> 1 then
            raise exception 'ref CAS mismatch on (%, %): expected %, found %',
                            p_project, p_name, p_expected, v_existing.snapshot
                using errcode = '23P01';
        end if;
    end if;

    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
    values (p_project, p_name, p_kind, p_expected, p_new, coalesce(p_reason, ''), v_now)
    returning seq into v_seq;
    return v_seq;
end $$;

-- Whether task `p_task_id` is `landing` on an accepted gate verdict bound to
-- project `p_project`: the trusted integrator's `task.gated` record for the
-- task's revision, naming the task's own base and candidate and
-- `project = p_project` (the project whose snapshots the gate judged,
-- written by the integrator that ran it, kept verbatim by the record's
-- mask). The one authorization `spawn_ref_land_main` advances a main by,
-- and what the integrator asks before it moves Git main, so it never pushes
-- a landing whose D6 advance this would refuse (#363). An acceptance
-- recorded before verdicts named their project binds none.
create or replace function spawn_task_landing_bound(p_project text, p_task_id bigint)
returns boolean
language sql stable security definer as $$
    select exists (
        select 1
          from mission_tasks t
          join spawn_events e
            on e.session_id = 'session_control'
           and e.event_name = 'control.recorded'
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
         where t.id = p_task_id
           and t.state = 'landing'
           and t.base is not null
           and t.candidate is not null
           and x.r ->> 'type' = 'task.gated'
           and x.r ->> 'id' = p_task_id::text
           and x.r ->> 'verdict' = 'accepted'
           and x.r ->> 'base' = t.base
           and x.r ->> 'candidate' = t.candidate
           and x.r ->> 'project' = p_project
           and (x.r ->> 'revision' is null
                or (x.r ->> 'revision')::integer = t.revisions)
           and (not exists (select 1 from coord_contracts cc where cc.task = p_task_id)
                or (coalesce(trim(x.r ->> 'verifier'), '') <> ''
                    and coalesce(trim(x.r ->> 'verifier_digest'), '') <> ''
                    and coalesce(trim(x.r ->> 'handoff_digest'), '') <> ''
                    and coalesce(trim(x.r ->> 'handoff_commit'), '') <> ''
                    and coalesce(trim(x.r ->> 'attestation_signature'), '') <> ''))
    )
$$;

-- Advance or bootstrap a `kind = 'main'` ref (owner only). Initial bootstrap
-- accepts `p_expected_base is null and p_task_id is null` only when no ref
-- exists yet; any advancement from `p_expected_base` requires a `landing`
-- task whose candidate is `p_new_snapshot`'s commit and whose accepted
-- verdict binds it to `p_project` (`spawn_task_landing_bound`), and a new
-- main that descends from both the ref's snapshot and the task's base.
create or replace function spawn_ref_land_main(
    p_project text,
    p_name text,
    p_expected_base text,
    p_new_snapshot text,
    p_task_id bigint,
    p_reason text default 'land'
) returns bigint
language plpgsql security definer as $$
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
    if p_project is null or length(btrim(p_project)) = 0
       or p_name is null or length(btrim(p_name)) = 0
       or p_new_snapshot is null then
        raise exception 'project, name and new snapshot must be non-empty'
            using errcode = '22023';
    end if;

    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957360);

    select * into v_new_snap from spawn_snapshots where id = p_new_snapshot;
    if not found then
        raise exception 'new snapshot % does not exist', p_new_snapshot using errcode = '23503';
    end if;
    if v_new_snap.state <> 'live' then
        raise exception 'new snapshot % is %, not live', p_new_snapshot, v_new_snap.state
            using errcode = '55000';
    end if;

    select * into v_existing
      from spawn_refs
     where project = p_project and name = p_name
       for update;
    v_has_existing := found;

    v_now := spawn_now_ms();
    if p_expected_base is null then
        if p_task_id is not null then
            raise exception 'bootstrapping main ref requires null task_id'
                using errcode = '22023';
        end if;
        if v_has_existing then
            raise exception 'main ref (%, %) already exists at %',
                            p_project, p_name, v_existing.snapshot
                using errcode = '23P01';
        end if;
        insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
        values (p_project, p_name, 'main', p_new_snapshot, v_now);
    else
        if p_task_id is null then
            raise exception 'advancing main ref (%, %) requires an accepted task_id',
                            p_project, p_name
                using errcode = '42501';
        end if;
        select * into v_base_snap from spawn_snapshots where id = p_expected_base;
        if not found then
            raise exception 'expected base snapshot % does not exist', p_expected_base
                using errcode = '23503';
        end if;
        if not v_has_existing then
            raise exception 'main ref (%, %) does not exist', p_project, p_name
                using errcode = '23P01';
        end if;
        if v_existing.kind <> 'main' then
            raise exception 'ref (%, %) has kind %, not main',
                            p_project, p_name, v_existing.kind
                using errcode = '42501';
        end if;
        if v_existing.snapshot <> p_expected_base then
            raise exception 'main ref CAS mismatch on (%, %): expected %, found %',
                            p_project, p_name, p_expected_base, v_existing.snapshot
                using errcode = '23P01';
        end if;

        select * into v_task from mission_tasks where id = p_task_id;
        v_has_task := found;

        -- The authorization is the task's accepted verdict, bound to this
        -- project by the trusted integrator that recorded it, for exactly
        -- this candidate. Snapshot rows grant nothing: `spawn_snapshots` is
        -- shared content-addressed storage, and a row's `project` only says
        -- which project recorded it first (another spelling of the same
        -- source may import a landing's candidate before its own landing
        -- does). Mission A's accepted task still never advances mission B's
        -- main: its verdict names A's project.
        if not v_has_task
           or v_task.candidate is distinct from v_new_snap.git_oid
           or not spawn_task_landing_bound(p_project, p_task_id) then
            raise exception 'task % has no accepted gate verdict matching base % and candidate % in project %',
                            p_task_id, coalesce(v_task.base, v_base_snap.git_oid),
                            v_new_snap.git_oid, p_project
                using errcode = '42501';
        end if;

        -- The task's own base is the Git OID the gate judged (which D6's
        -- main may have moved past when the source moved on): its snapshot
        -- row is what the candidate must descend from below.
        select * into v_task_base_snap from spawn_snapshots where git_oid = v_task.base;
        if not found then
            raise exception 'task % base % has no snapshot row', p_task_id, v_task.base
                using errcode = '42501';
        end if;

        -- The new main descends from both the ref's current snapshot and
        -- the task's base: D6 main catching up is a fast-forward, never a
        -- jump to unrelated history. Check depth 0/1 directly before walking the DAG.
        v_reaches := (
            (p_new_snapshot = v_base_snap.id or v_base_snap.id = any(v_new_snap.parents))
            and (p_new_snapshot = v_task_base_snap.id or v_task_base_snap.id = any(v_new_snap.parents))
        );
        if not v_reaches then
            with recursive ancestors(id) as (
                select p_new_snapshot
              union
                select parent
                  from ancestors a
                  join spawn_snapshots s on s.id = a.id
                 cross join lateral unnest(s.parents) as parent
            )
            select coalesce(bool_or(id = v_base_snap.id), false)
                   and coalesce(bool_or(id = v_task_base_snap.id), false)
              into v_reaches
              from ancestors;
        end if;
        if not v_reaches then
            raise exception 'candidate % does not descend from base % (task base %)',
                            p_new_snapshot, p_expected_base, v_task.base
                using errcode = '42501';
        end if;

        update spawn_refs
           set snapshot = p_new_snapshot, updated_at_ms = v_now
         where project = p_project
           and name = p_name
           and kind = 'main'
           and snapshot = p_expected_base;
        get diagnostics v_updated = row_count;
        if v_updated <> 1 then
            raise exception 'main ref CAS mismatch on (%, %)', p_project, p_name
                using errcode = '23P01';
        end if;
    end if;

    insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
    values (p_project, p_name, 'main', p_expected_base, p_new_snapshot,
            coalesce(p_reason, 'land'), v_now)
    returning seq into v_seq;
    return v_seq;
end $$;

-- Retire all live `spawn_refs` rows for a rolled-back project (owner only)
-- and append immutable audit rows to `spawn_ref_log`. Preserves
-- `spawn_snapshots` and `spawn_ref_log` while releasing `spawn_refs` ownership
-- back to Git so a later re-cutover (`--to d6`) can cleanly re-bootstrap
-- `main` and all current Git refs without bypassing `spawn_ref_land_main` gate
-- enforcement.
create or replace function spawn_ref_retire_project(
    p_project text,
    p_reason text default 'rollback'
) returns integer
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
         where project = p_project
         order by name
           for update
    loop
        delete from spawn_refs
         where project = v_row.project
           and name = v_row.name;

        insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
        values (v_row.project, v_row.name, v_row.kind, v_row.snapshot, v_row.snapshot, v_reason, v_now);

        v_count := v_count + 1;
    end loop;

    return v_count;
end $$;

-- Mark unreferenced `live` snapshots as `collected` (owner only). Never
-- collects a snapshot currently referenced by any row in `spawn_refs`.
create or replace function spawn_snapshot_mark_collected(p_ids text[]) returns integer
language plpgsql security definer as $$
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

    update spawn_snapshots s
       set state = 'collected'
     where s.id = any(p_ids)
       and s.state = 'live'
       and not exists (select 1 from spawn_refs r where r.snapshot = s.id);
    get diagnostics v_count = row_count;
    return v_count;
end $$;

do $$
declare
    v_function text;
begin
    foreach v_function in array array[
        'spawn_snapshot_record(text, text, text, text[], text, bigint)',
        'spawn_ref_cas(text, text, text, text, text, text)',
        'spawn_task_landing_bound(text, bigint)',
        'spawn_ref_land_main(text, text, text, text, bigint, text)',
        'spawn_ref_retire_project(text, text)',
        'spawn_snapshot_mark_collected(text[])'
    ] loop
        execute format('alter function %s set search_path = %I, pg_temp',
                       v_function, current_schema());
        execute format('revoke execute on function %s from public', v_function);
    end loop;

    execute format('grant select on spawn_snapshots, spawn_refs, spawn_ref_log to %I, %I',
                   spawn_login_role('spawn_reader'), spawn_login_role('spawn_supervisor'));
end
$$;

-- Wave-AR AR-4C: Global agent persistent queue bus (`auto | steer | queue | interrupt`)
-- and idempotent multi-source agent observation ledger ingestion.
create table if not exists spawn_agent_queue (
    id                  bigint  generated by default as identity primary key,
    terminal_address    text    not null check (length(btrim(terminal_address)) > 0 and octet_length(terminal_address) <= 256),
    agent_id            text    not null check (length(btrim(agent_id)) > 0 and octet_length(agent_id) <= 256),
    session_id          text    not null check (length(btrim(session_id)) > 0 and octet_length(session_id) <= 256),
    principal           text    not null check (length(btrim(principal)) > 0 and octet_length(principal) <= 128),
    idempotency_key     text    not null check (octet_length(idempotency_key) between 1 and 240),
    mode                text    not null check (mode in ('auto', 'steer', 'queue', 'interrupt')),
    body                text    not null check (octet_length(body) <= 8192),
    position            bigint  not null,
    status              text    not null default 'queued'
                        check (status in ('queued', 'delivering', 'delivered', 'cancelled', 'failed')),
    revision            integer not null default 1 check (revision >= 1),
    error               text,
    created_at_ms       bigint  not null,
    updated_at_ms       bigint  not null,
    delivered_at_ms     bigint,
    managed_session_id  text    check (managed_session_id is null or (length(btrim(managed_session_id)) > 0 and octet_length(managed_session_id) <= 256)),
    initial_mode        text    not null check (initial_mode in ('auto', 'steer', 'queue', 'interrupt')),
    initial_body_sha256 text    not null check (initial_body_sha256 ~ '^[0-9a-f]{64}$'),
    claimed_at_ms       bigint,
    lease_ms            bigint  not null default 60000 check (lease_ms between 1000 and 3600000),
    unique (principal, idempotency_key)
);

alter table spawn_agent_queue add column if not exists managed_session_id text;
alter table spawn_agent_queue add column if not exists initial_mode text;
alter table spawn_agent_queue add column if not exists initial_body_sha256 text;
alter table spawn_agent_queue add column if not exists claimed_at_ms bigint;
alter table spawn_agent_queue add column if not exists lease_ms bigint not null default 60000;

update spawn_agent_queue
   set initial_mode = coalesce(initial_mode, mode),
       initial_body_sha256 = coalesce(
           initial_body_sha256,
           encode(sha256(convert_to(body, 'UTF8')), 'hex')
       ),
       claimed_at_ms = case
           when status = 'delivering' and claimed_at_ms is null then updated_at_ms
           else claimed_at_ms
       end
 where initial_mode is null
    or initial_body_sha256 is null
    or (status = 'delivering' and claimed_at_ms is null);

do $$
begin
    if exists (
        select 1
          from information_schema.columns
         where table_schema = current_schema()
           and table_name = 'spawn_agent_queue'
           and column_name = 'initial_mode'
           and is_nullable = 'YES'
    ) then
        alter table spawn_agent_queue alter column initial_mode set not null;
    end if;
    if exists (
        select 1
          from information_schema.columns
         where table_schema = current_schema()
           and table_name = 'spawn_agent_queue'
           and column_name = 'initial_body_sha256'
           and is_nullable = 'YES'
    ) then
        alter table spawn_agent_queue alter column initial_body_sha256 set not null;
    end if;
end
$$;

revoke all on spawn_agent_queue from public;

create index if not exists spawn_agent_queue_open
    on spawn_agent_queue (terminal_address, position, id)
    where status = 'queued';

create index if not exists spawn_agent_queue_delivering
    on spawn_agent_queue (terminal_address, claimed_at_ms, id)
    where status = 'delivering';

create index if not exists spawn_agent_queue_terminal_recent
    on spawn_agent_queue (terminal_address, id desc);

-- Shared helper called under the target queue item's L3 session lock by
-- both `spawn_human_agent_queue` and `spawn_gc_sweep` to transition expired
-- `delivering` leases to `failed` (`'delivery_lease_expired'`) and append the
-- matching redacted `agent.queue_updated` (`action: 'lease_expired'`) event.
create or replace function spawn_agent_queue_expire_leases(
    p_terminal text,
    p_item_id  bigint,
    p_now      bigint
) returns integer
language plpgsql security invoker as $$
declare
    v_expired    spawn_agent_queue%rowtype;
    v_source_key text;
    v_event_kind jsonb;
    v_count      integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if p_terminal is null and p_item_id is null then
        raise exception 'spawn_agent_queue_expire_leases requires terminal or item_id'
            using errcode = '22023';
    end if;

    for v_expired in
        with expired as (
            update spawn_agent_queue q
               set status = 'failed',
                   error = 'delivery_lease_expired',
                   claimed_at_ms = null,
                   updated_at_ms = p_now,
                   revision = q.revision + 1
             where (p_terminal is null or q.terminal_address = p_terminal)
               and (p_item_id is null or q.id = p_item_id)
               and q.status = 'delivering'
               and coalesce(q.claimed_at_ms, q.updated_at_ms) + q.lease_ms <= p_now
            returning *
        )
        select * from expired order by id asc
    loop
        v_source_key := format('ar4c:q:%s:r%s:lease_expired', v_expired.id, v_expired.revision);
        v_event_kind := jsonb_build_object(
            'name', 'agent.queue_updated',
            'detail', jsonb_strip_nulls(jsonb_build_object(
                'terminal_address', v_expired.terminal_address,
                'queue_id', v_expired.id,
                'action', 'lease_expired',
                'mode', v_expired.mode,
                'status', v_expired.status,
                'principal', v_expired.principal,
                'managed_session_id', v_expired.managed_session_id,
                'error', v_expired.error
            ))
        );
        perform spawn_append_trusted(
            v_expired.agent_id,
            v_expired.session_id,
            null,
            'gateway',
            v_source_key,
            v_event_kind
        );
        v_count := v_count + 1;
    end loop;

    return v_count;
end $$;

-- Atomically mutates a terminal's persistent queue and appends a redacted
-- `agent.queue_updated` ledger event under `L0 -> L3(terminal session)` locking.
--
-- Delivery semantics are at-least-once: if a downstream send succeeds just before
-- `complete` fails or times out, or if an operator calls `requeue` while an item
-- is still in-lease `delivering`, the item can be claimed and delivered again.
create or replace function spawn_human_agent_queue(
    p_op text,
    p_terminal text,
    p_payload jsonb
) returns jsonb
language plpgsql security definer as $$
declare
    v_principal text;
    v_now bigint;
    v_agent text;
    v_session text;
    v_slug text;
    v_hash16 text;
    v_preferred_session text;
    v_managed_session text;
    v_id bigint;
    v_before_id bigint;
    v_key text;
    v_mode text;
    v_body text;
    v_body_sha text;
    v_claim_now boolean;
    v_is_live boolean;
    v_lease_ms bigint := 60000;
    v_claim_lease_ms bigint := null;
    v_target_status text;
    v_pos bigint;
    v_row spawn_agent_queue%rowtype;
    v_before_row spawn_agent_queue%rowtype;
    v_audit_action text;
    v_audit_summary text;
    v_source_key text;
    v_event_kind jsonb;
    v_new_order bigint[];
    v_other_id bigint;
    v_item_json jsonb;
    v_items_json jsonb := null;
    v_delivered_flag boolean;
begin
    if spawn_principal() = 'human' then
        v_principal := 'human';
    elsif spawn_mission_caller() = 'owner' then
        v_principal := 'owner';
    else
        raise exception '% may not access global agent queue', session_user
            using errcode = '42501';
    end if;

    if coalesce(p_op, '') not in (
        'enqueue', 'edit', 'reorder', 'promote', 'claim_head', 'requeue', 'complete', 'cancel'
    ) then
        raise exception 'unknown queue operation %', quote_literal(p_op)
            using errcode = '22023';
    end if;
    if coalesce(btrim(p_terminal), '') = ''
       or octet_length(p_terminal) > 256
       or p_terminal ~ '[\x01-\x1f\x7f-\x9f]' then
        raise exception 'invalid terminal address' using errcode = '22023';
    end if;
    if p_payload is null or jsonb_typeof(p_payload) is distinct from 'object' then
        raise exception 'queue payload must be a JSON object' using errcode = '22023';
    end if;

    v_slug := coalesce(
        nullif(lower(regexp_replace(left(p_terminal, 16), '[^A-Za-z0-9_-]', '_', 'g')), ''),
        'term'
    );
    v_hash16 := left(encode(sha256(convert_to(p_terminal, 'UTF8')), 'hex'), 16);
    v_agent := 'agent_term_' || v_slug || '_' || v_hash16;
    v_session := 'session_term_' || v_slug || '_' || v_hash16;

    if p_op in ('enqueue', 'claim_head') then
        if (p_payload -> 'lease_ms') is not null
           and jsonb_typeof(p_payload -> 'lease_ms') <> 'null' then
            if coalesce(p_payload ->> 'lease_ms', '') !~ '^[0-9]+$' then
                raise exception 'lease_ms must be an integer between 1000 and 3600000'
                    using errcode = '22023';
            end if;
            v_lease_ms := (p_payload ->> 'lease_ms')::bigint;
            if v_lease_ms < 1000 or v_lease_ms > 3600000 then
                raise exception 'lease_ms % out of bounds (1000..3600000)', v_lease_ms
                    using errcode = '22023';
            end if;
            if p_op = 'claim_head' then
                v_claim_lease_ms := v_lease_ms;
            end if;
        end if;
    else
        if coalesce(p_payload ->> 'id', '') !~ '^[0-9]+$' then
            raise exception 'queue item id must be a positive integer' using errcode = '22023';
        end if;
        v_id := (p_payload ->> 'id')::bigint;
        if v_id <= 0 then
            raise exception 'queue item id must be positive' using errcode = '22023';
        end if;
    end if;

    if p_op = 'enqueue' then
        v_preferred_session := nullif(p_payload ->> 'preferred_session', '');
        if v_preferred_session is not null
           and v_preferred_session !~ '^session_[A-Za-z0-9_-]+$' then
            raise exception 'invalid preferred_session' using errcode = '22023';
        end if;
        v_key := p_payload ->> 'key';
        v_mode := p_payload ->> 'mode';
        v_body := coalesce(p_payload ->> 'body', '');
        v_claim_now := coalesce((p_payload ->> 'claim_now')::boolean, false);
        v_is_live := coalesce((p_payload ->> 'is_live')::boolean, true);
        if coalesce(v_key, '') = '' or octet_length(v_key) > 240
           or v_key ~ '[\x01-\x1f\x7f-\x9f]' then
            raise exception 'a queue item needs an idempotency key of 1 to 240 bytes, no control character'
                using errcode = '22023';
        end if;
        if coalesce(v_mode, '') not in ('auto', 'steer', 'queue', 'interrupt') then
            raise exception 'invalid queue mode %', quote_literal(v_mode)
                using errcode = '22023';
        end if;
        if v_mode <> 'interrupt'
           and coalesce(btrim(v_body, E' \t\r\n'), '') = '' then
            raise exception 'a queue message needs non-blank text' using errcode = '22023';
        end if;
        if octet_length(v_body) > 8192 then
            raise exception 'a queue message exceeds 8192 bytes' using errcode = '22023';
        end if;
        if v_body ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
            raise exception 'a queue message holds no control character but tab and line ends'
                using errcode = '22023';
        end if;
        v_body_sha := encode(sha256(convert_to(v_body, 'UTF8')), 'hex');
    elsif p_op = 'edit' then
        v_body := coalesce(p_payload ->> 'body', '');
        if coalesce(btrim(v_body, E' \t\r\n'), '') = '' then
            raise exception 'edited message needs non-blank text' using errcode = '22023';
        end if;
        if octet_length(v_body) > 8192 then
            raise exception 'edited message exceeds 8192 bytes' using errcode = '22023';
        end if;
        if v_body ~ '[\x01-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]' then
            raise exception 'edited message holds no control character but tab and line ends'
                using errcode = '22023';
        end if;
    elsif p_op = 'reorder' then
        if (p_payload -> 'before_id') is not null
           and jsonb_typeof(p_payload -> 'before_id') <> 'null' then
            if coalesce(p_payload ->> 'before_id', '') !~ '^[0-9]+$' then
                raise exception 'before_id must be a positive integer' using errcode = '22023';
            end if;
            v_before_id := (p_payload ->> 'before_id')::bigint;
            if v_before_id <= 0 then
                raise exception 'before_id must be positive' using errcode = '22023';
            end if;
        end if;
    elsif p_op = 'complete' then
        v_delivered_flag := (p_payload ->> 'delivered')::boolean;
        if v_delivered_flag is null then
            raise exception 'complete requires delivered boolean' using errcode = '22023';
        end if;
        v_audit_action := nullif(btrim(coalesce(p_payload ->> 'audit_action', '')), '');
        if v_delivered_flag then
            v_target_status := 'delivered';
            v_audit_action := coalesce(v_audit_action, 'delivered');
            if v_audit_action not in ('delivered', 'steered', 'interrupted') then
                raise exception 'invalid complete audit_action for delivered item (expected delivered, steered, or interrupted)'
                    using errcode = '22023';
            end if;
        else
            v_target_status := 'failed';
            v_audit_action := coalesce(v_audit_action, 'failed');
            if v_audit_action not in ('failed', 'lease_expired') then
                raise exception 'invalid complete audit_action for failed item (expected failed or lease_expired)'
                    using errcode = '22023';
            end if;
        end if;
    end if;

    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));
    v_now := spawn_now_ms();

    if p_op = 'enqueue' and v_preferred_session is not null then
        select s.session_id
          into v_managed_session
          from spawn_agent_sessions s
         where s.session_id = v_preferred_session;
    end if;

    if p_op in ('enqueue', 'edit', 'reorder', 'promote', 'claim_head', 'requeue', 'cancel') then
        perform spawn_agent_queue_expire_leases(p_terminal, null, v_now);
    end if;

    if p_op = 'enqueue' then
        select * into v_row
          from spawn_agent_queue q
         where q.principal = v_principal and q.idempotency_key = v_key;
        if found then
            if v_row.terminal_address is distinct from p_terminal
               or v_row.initial_mode is distinct from v_mode
               or v_row.initial_body_sha256 is distinct from v_body_sha then
                raise exception 'idempotency key % was already used for another terminal, mode, or text',
                    quote_literal(v_key) using errcode = '23505';
            end if;
            v_item_json := jsonb_build_object(
                'id', v_row.id,
                'terminal_address', v_row.terminal_address,
                'agent_id', v_row.agent_id,
                'session_id', v_row.session_id,
                'managed_session_id', v_row.managed_session_id,
                'idempotency_key', v_row.idempotency_key,
                'mode', v_row.mode,
                'text', v_row.body,
                'position', v_row.position,
                'status', v_row.status,
                'principal', v_row.principal,
                'revision', v_row.revision,
                'error', v_row.error,
                'created_at_ms', v_row.created_at_ms,
                'updated_at_ms', v_row.updated_at_ms,
                'claimed_at_ms', v_row.claimed_at_ms,
                'lease_ms', v_row.lease_ms,
                'delivered_at_ms', v_row.delivered_at_ms
            );
            return jsonb_build_object('item', v_item_json, 'replayed', true);
        end if;

        if not v_is_live then
            raise exception 'terminal % is not live', p_terminal using errcode = '55000';
        end if;

        if v_mode = 'auto' and v_claim_now and exists (
            select 1 from spawn_agent_queue q
             where q.terminal_address = p_terminal
               and q.status in ('queued', 'delivering')
        ) then
            v_claim_now := false;
        end if;

        select coalesce(max(q.position), 0) + 1024
          into v_pos
          from spawn_agent_queue q
         where q.terminal_address = p_terminal and q.status = 'queued';

        if v_claim_now then
            v_target_status := 'delivering';
            v_audit_action := 'delivering';
        else
            v_target_status := 'queued';
            v_audit_action := 'queued';
        end if;

        insert into spawn_agent_queue (
            terminal_address, agent_id, session_id, managed_session_id,
            principal, idempotency_key, mode, initial_mode, body,
            initial_body_sha256, position, status, revision,
            created_at_ms, updated_at_ms, claimed_at_ms, lease_ms
        )
        values (
            p_terminal, v_agent, v_session, v_managed_session,
            v_principal, v_key, v_mode, v_mode, v_body,
            v_body_sha, v_pos, v_target_status, 1,
            v_now, v_now, case when v_claim_now then v_now else null end, v_lease_ms
        )
        returning * into v_row;
    elsif p_op = 'edit' then
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status <> 'queued' then
            raise exception 'queue item % is %, only queued items may be edited', v_id, v_row.status
                using errcode = '55000';
        end if;
        update spawn_agent_queue q
           set body = v_body,
               updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_id
        returning * into v_row;
        v_audit_action := 'edited';
    elsif p_op = 'reorder' then
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status <> 'queued' then
            raise exception 'queue item % is %, only queued items may be reordered', v_id, v_row.status
                using errcode = '55000';
        end if;
        if v_before_id is not null and v_before_id <> v_id then
            select * into v_before_row
              from spawn_agent_queue q
             where q.id = v_before_id and q.terminal_address = p_terminal
               for update;
            if not found then
                raise exception 'target before_id % not found on terminal %', v_before_id, p_terminal
                    using errcode = 'P0002';
            end if;
            if v_before_row.status <> 'queued' then
                raise exception 'target before_id % is %, not queued', v_before_id, v_before_row.status
                    using errcode = '55000';
            end if;
        end if;

        v_new_order := array[]::bigint[];
        for v_other_id in
            select q.id
              from spawn_agent_queue q
             where q.terminal_address = p_terminal
               and q.status = 'queued'
               and q.id <> v_id
             order by q.position asc, q.id asc
               for update
        loop
            if v_before_id is not null and v_other_id = v_before_id then
                v_new_order := array_append(v_new_order, v_id);
            end if;
            v_new_order := array_append(v_new_order, v_other_id);
        end loop;
        if v_before_id is null or v_before_id = v_id then
            v_new_order := array_append(v_new_order, v_id);
        end if;

        for v_pos in 1..coalesce(cardinality(v_new_order), 0) loop
            update spawn_agent_queue q
               set position = v_pos::bigint * 1024
             where q.id = v_new_order[v_pos];
        end loop;

        update spawn_agent_queue q
           set updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_id
        returning * into v_row;

        select coalesce(
            jsonb_agg(
                jsonb_build_object(
                    'id', q.id,
                    'terminal_address', q.terminal_address,
                    'agent_id', q.agent_id,
                    'session_id', q.session_id,
                    'managed_session_id', q.managed_session_id,
                    'idempotency_key', q.idempotency_key,
                    'mode', q.mode,
                    'text', q.body,
                    'position', q.position,
                    'status', q.status,
                    'principal', q.principal,
                    'revision', q.revision,
                    'error', q.error,
                    'created_at_ms', q.created_at_ms,
                    'updated_at_ms', q.updated_at_ms,
                    'claimed_at_ms', q.claimed_at_ms,
                    'lease_ms', q.lease_ms,
                    'delivered_at_ms', q.delivered_at_ms
                )
                order by q.position asc, q.id asc
            ),
            '[]'::jsonb
        )
          into v_items_json
          from spawn_agent_queue q
         where q.terminal_address = p_terminal
           and q.status = 'queued';
        v_audit_action := 'reordered';
    elsif p_op = 'promote' then
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status <> 'queued' then
            raise exception 'queue item % is %, only queued items may be promoted', v_id, v_row.status
                using errcode = '55000';
        end if;
        if coalesce(btrim(v_row.body, E' \t\r\n'), '') = '' then
            raise exception 'queue item % has blank body and cannot be promoted', v_id
                using errcode = '55000';
        end if;
        update spawn_agent_queue q
           set status = 'delivering',
               mode = 'steer',
               position = 0,
               claimed_at_ms = v_now,
               updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_id
        returning * into v_row;
        v_audit_action := 'promoted';
    elsif p_op = 'claim_head' then
        select * into v_row
          from spawn_agent_queue q
         where q.terminal_address = p_terminal
           and q.status = 'queued'
         order by q.position asc, q.id asc
         limit 1
           for update;
        if not found then
            return jsonb_build_object('item', null);
        end if;
        update spawn_agent_queue q
           set status = 'delivering',
               claimed_at_ms = v_now,
               lease_ms = coalesce(v_claim_lease_ms, q.lease_ms),
               updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_row.id
        returning * into v_row;
        v_audit_action := 'delivering';
    elsif p_op = 'requeue' then
        -- At-least-once delivery: returning an in-lease `delivering` (or `failed`
        -- after an interrupted `complete` write) item to `queued` allows a later
        -- drain/dispatch pass to re-deliver the payload.
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status not in ('delivering', 'failed') then
            raise exception 'queue item % is %, only delivering or failed items may be requeued', v_id, v_row.status
                using errcode = '55000';
        end if;
        update spawn_agent_queue q
           set status = 'queued',
               claimed_at_ms = null,
               error = null,
               updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_id
        returning * into v_row;
        v_audit_action := 'requeued';
    elsif p_op = 'complete' then
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status <> 'delivering' then
            raise exception 'queue item % is %, only delivering items may be completed', v_id, v_row.status
                using errcode = '55000';
        end if;
        if v_target_status = 'delivered' then
            update spawn_agent_queue q
               set status = 'delivered',
                   delivered_at_ms = v_now,
                   claimed_at_ms = null,
                   error = null,
                   updated_at_ms = v_now,
                   revision = q.revision + 1
             where q.id = v_id
            returning * into v_row;
        else
            update spawn_agent_queue q
               set status = 'failed',
                   claimed_at_ms = null,
                   error = nullif(left(coalesce(p_payload ->> 'error', ''), 1024), ''),
                   updated_at_ms = v_now,
                   revision = q.revision + 1
             where q.id = v_id
            returning * into v_row;
        end if;
    elsif p_op = 'cancel' then
        select * into v_row
          from spawn_agent_queue q
         where q.id = v_id and q.terminal_address = p_terminal
           for update;
        if not found then
            raise exception 'queue item % not found on terminal %', v_id, p_terminal
                using errcode = 'P0002';
        end if;
        if v_row.status <> 'queued' then
            raise exception 'queue item % is %, only queued items may be cancelled', v_id, v_row.status
                using errcode = '55000';
        end if;
        update spawn_agent_queue q
           set status = 'cancelled',
               claimed_at_ms = null,
               updated_at_ms = v_now,
               revision = q.revision + 1
         where q.id = v_id
        returning * into v_row;
        v_audit_action := 'cancelled';
    end if;

    v_audit_summary := nullif(left(coalesce(p_payload ->> 'summary', ''), 512), '');
    v_source_key := format('ar4c:q:%s:r%s:%s', v_row.id, v_row.revision, v_audit_action);
    v_event_kind := jsonb_build_object(
        'name', 'agent.queue_updated',
        'detail', jsonb_strip_nulls(jsonb_build_object(
            'terminal_address', v_row.terminal_address,
            'queue_id', v_row.id,
            'action', v_audit_action,
            'mode', v_row.mode,
            'status', v_row.status,
            'principal', v_row.principal,
            'managed_session_id', v_row.managed_session_id,
            'summary', v_audit_summary,
            'error', v_row.error
        ))
    );
    perform spawn_append_trusted(
        v_row.agent_id,
        v_row.session_id,
        null,
        'gateway',
        v_source_key,
        v_event_kind
    );

    v_item_json := jsonb_build_object(
        'id', v_row.id,
        'terminal_address', v_row.terminal_address,
        'agent_id', v_row.agent_id,
        'session_id', v_row.session_id,
        'managed_session_id', v_row.managed_session_id,
        'idempotency_key', v_row.idempotency_key,
        'mode', v_row.mode,
        'text', v_row.body,
        'position', v_row.position,
        'status', v_row.status,
        'principal', v_row.principal,
        'revision', v_row.revision,
        'error', v_row.error,
        'created_at_ms', v_row.created_at_ms,
        'updated_at_ms', v_row.updated_at_ms,
        'claimed_at_ms', v_row.claimed_at_ms,
        'lease_ms', v_row.lease_ms,
        'delivered_at_ms', v_row.delivered_at_ms
    );

    if p_op = 'enqueue' then
        return jsonb_build_object('item', v_item_json, 'replayed', false);
    elsif p_op = 'reorder' then
        return jsonb_build_object('item', v_item_json, 'items', v_items_json);
    else
        return jsonb_build_object('item', v_item_json);
    end if;
end $$;

create or replace function spawn_human_agent_events_ingest(
    p_terminal text,
    p_payload jsonb
) returns jsonb
language plpgsql security definer as $$
declare
    v_agent text;
    v_session text;
    v_slug text;
    v_hash16 text;
    v_preferred_session text;
    v_managed_session text;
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
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not ingest global agent events', session_user
            using errcode = '42501';
    end if;

    if coalesce(btrim(p_terminal), '') = ''
       or octet_length(p_terminal) > 256
       or p_terminal ~ '[\x01-\x1f\x7f-\x9f]' then
        raise exception 'invalid terminal address' using errcode = '22023';
    end if;
    if p_payload is null or jsonb_typeof(p_payload) is distinct from 'object' then
        raise exception 'events ingest payload must be a JSON object' using errcode = '22023';
    end if;

    v_preferred_session := nullif(p_payload ->> 'preferred_session', '');
    if v_preferred_session is not null
       and v_preferred_session !~ '^session_[A-Za-z0-9_-]+$' then
        raise exception 'invalid preferred_session' using errcode = '22023';
    end if;

    v_slug := coalesce(
        nullif(lower(regexp_replace(left(p_terminal, 16), '[^A-Za-z0-9_-]', '_', 'g')), ''),
        'term'
    );
    v_hash16 := left(encode(sha256(convert_to(p_terminal, 'UTF8')), 'hex'), 16);
    v_agent := 'agent_term_' || v_slug || '_' || v_hash16;
    v_session := 'session_term_' || v_slug || '_' || v_hash16;

    v_events := p_payload -> 'events';
    if v_events is null or jsonb_typeof(v_events) is distinct from 'array' then
        raise exception 'events must be a JSON array' using errcode = '22023';
    end if;
    v_received := jsonb_array_length(v_events);
    if v_received > 200 then
        raise exception 'events batch exceeds 200 entries (% received)', v_received
            using errcode = '22023';
    end if;

    for v_ev in select value from jsonb_array_elements(v_events) loop
        if jsonb_typeof(v_ev) is distinct from 'object' then
            raise exception 'each event entry must be a JSON object' using errcode = '22023';
        end if;
        v_key := v_ev ->> 'source_event_id';
        v_kind := v_ev -> 'kind';
        if coalesce(v_key, '') = '' or octet_length(v_key) > 256
           or v_key ~ '[\x01-\x1f\x7f-\x9f]' then
            raise exception 'invalid source_event_id' using errcode = '22023';
        end if;
        if v_kind is null
           or jsonb_typeof(v_kind) is distinct from 'object'
           or coalesce(v_kind ->> 'name', '') <> 'agent.observed'
           or jsonb_typeof(v_kind -> 'detail') is distinct from 'object' then
            raise exception 'only agent.observed EventKind payloads are permitted'
                using errcode = '22023';
        end if;
    end loop;

    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext(v_session));

    if v_preferred_session is not null then
        select s.session_id
          into v_managed_session
          from spawn_agent_sessions s
         where s.session_id = v_preferred_session;
    end if;

    for v_ev in select value from jsonb_array_elements(v_events) loop
        v_detail := (v_ev -> 'kind' -> 'detail') - 'managed_session_id';
        if v_managed_session is not null then
            v_detail := v_detail || jsonb_build_object('managed_session_id', v_managed_session);
        end if;
        v_ev_kind := jsonb_set(v_ev -> 'kind', '{detail}', v_detail, true);

        select a.out_id, a.out_inserted
          into v_ev_id, v_inserted
          from spawn_append_trusted(
              v_agent,
              v_session,
              null,
              'observer',
              v_ev ->> 'source_event_id',
              v_ev_kind
          ) a;
        if v_inserted then
            v_inserted_count := v_inserted_count + 1;
        else
            v_dedup_count := v_dedup_count + 1;
        end if;
        if v_latest_id is null or v_ev_id > v_latest_id then
            v_latest_id := v_ev_id;
        end if;
    end loop;

    return jsonb_build_object(
        'terminal_address', p_terminal,
        'agent_id', v_agent,
        'session_id', v_session,
        'received', v_received,
        'inserted', v_inserted_count,
        'deduplicated', v_dedup_count,
        'latest_event_id', v_latest_id
    );
end $$;

do $$
declare
    v_role text;
begin
    execute format(
        'alter function spawn_agent_queue_expire_leases(text, bigint, bigint) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke execute on function spawn_agent_queue_expire_leases(text, bigint, bigint) from public';
    foreach v_role in array array['spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format(
            'revoke execute on function spawn_agent_queue_expire_leases(text, bigint, bigint) from %I',
            spawn_login_role(v_role)
        );
    end loop;

    execute format(
        'alter function spawn_human_agent_queue(text, text, jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke execute on function spawn_human_agent_queue(text, text, jsonb) from public';
    execute format(
        'grant execute on function spawn_human_agent_queue(text, text, jsonb) to %I',
        spawn_login_role('spawn_human')
    );

    execute format(
        'alter function spawn_human_agent_events_ingest(text, jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke execute on function spawn_human_agent_events_ingest(text, jsonb) from public';
    execute format(
        'grant execute on function spawn_human_agent_events_ingest(text, jsonb) to %I',
        spawn_login_role('spawn_human')
    );

    execute format(
        'grant select on spawn_agent_queue to %I',
        spawn_login_role('spawn_reader')
    );
end
$$;

-- Systemic auto-GC (`GC-1`, issue #263): bounded, idempotent, owner-only
-- database hygiene sweep over stale Bridge shards, expired
-- `spawn_agent_queue` delivery leases (via `spawn_agent_queue_expire_leases`
-- so `agent.queue_updated` / `lease_expired` ledger events stay authoritative),
-- and bounded retention pruning of terminal operational rows in
-- `spawn_agent_queue` and `spawn_remote_jobs`, followed by `spawn_node_sweep()`
-- and a single `host.gc` audit record. `Bridge::end()` exclusively owns ending
-- agent executions; SQL GC never writes `execution.ended` and never deletes
-- rows from append-only/immutable ledgers (`spawn_events`,
-- `spawn_session_state`, `spawn_agent_sessions`, `mission_*`, `spawn_cost_*`,
-- `prov_*`).
create or replace function spawn_gc_sweep(
    p_policy jsonb default '{}'::jsonb
) returns jsonb
language plpgsql security definer as $$
declare
    v_apply                  boolean := false;
    v_queue_retention_ms     bigint  := 1209600000;
    v_jobs_retention_ms      bigint  := 2592000000;
    v_max_row_deletes        integer := 10000;
    v_key                    text;
    v_num                    numeric;
    v_now                    bigint;
    v_db_oid                 oid;
    v_active_bridges         integer := 0;
    v_stale_shards           integer := 0;
    v_expired_queue_leases   integer := 0;
    v_deleted_queue_rows     integer := 0;
    v_deleted_remote_jobs    integer := 0;
    v_step_rows              integer := 0;
    v_node_sweep             jsonb   := null;
    v_audit_event_id         bigint  := null;
    v_last_session           text    := null;
    v_q                      record;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not run spawn_gc_sweep', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();

    if p_policy is null or jsonb_typeof(p_policy) is distinct from 'object' then
        raise exception 'gc policy must be a JSON object' using errcode = '22023';
    end if;

    for v_key in select k from jsonb_object_keys(p_policy) k loop
        if v_key not in (
            'apply', 'queue_retention_ms', 'jobs_retention_ms', 'max_row_deletes'
        ) then
            raise exception 'unknown gc policy key %', quote_literal(v_key)
                using errcode = '22023';
        end if;
    end loop;

    if p_policy ? 'apply' then
        if jsonb_typeof(p_policy -> 'apply') is distinct from 'boolean' then
            raise exception 'gc policy apply must be a boolean' using errcode = '22023';
        end if;
        v_apply := (p_policy ->> 'apply')::boolean;
    end if;

    if p_policy ? 'queue_retention_ms' then
        if jsonb_typeof(p_policy -> 'queue_retention_ms') is distinct from 'number'
           or coalesce(p_policy ->> 'queue_retention_ms', '') !~ '^[0-9]+$' then
            raise exception 'queue_retention_ms must be an integer between 3600000 and 31536000000'
                using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'queue_retention_ms')::numeric;
        if v_num < 3600000 or v_num > 31536000000 then
            raise exception 'queue_retention_ms out of bounds (3600000..=31536000000)'
                using errcode = '22023';
        end if;
        v_queue_retention_ms := v_num::bigint;
    end if;

    if p_policy ? 'jobs_retention_ms' then
        if jsonb_typeof(p_policy -> 'jobs_retention_ms') is distinct from 'number'
           or coalesce(p_policy ->> 'jobs_retention_ms', '') !~ '^[0-9]+$' then
            raise exception 'jobs_retention_ms must be an integer between 3600000 and 31536000000'
                using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'jobs_retention_ms')::numeric;
        if v_num < 3600000 or v_num > 31536000000 then
            raise exception 'jobs_retention_ms out of bounds (3600000..=31536000000)'
                using errcode = '22023';
        end if;
        v_jobs_retention_ms := v_num::bigint;
    end if;

    if p_policy ? 'max_row_deletes' then
        if jsonb_typeof(p_policy -> 'max_row_deletes') is distinct from 'number'
           or coalesce(p_policy ->> 'max_row_deletes', '') !~ '^[0-9]+$' then
            raise exception 'max_row_deletes must be an integer between 1 and 100000'
                using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'max_row_deletes')::numeric;
        if v_num < 1 or v_num > 100000 then
            raise exception 'max_row_deletes out of bounds (1..=100000)'
                using errcode = '22023';
        end if;
        v_max_row_deletes := v_num::integer;
    end if;

    v_now := spawn_now_ms();
    v_db_oid := (select oid from pg_database where datname = current_database());

    if v_apply then
        -- Global L2 lock strictly precedes any L3 session locks below and prevents
        -- concurrent sweeps from interleaving multi-session L3 acquisitions.
        perform pg_advisory_xact_lock(1399957402, 0);

        -- Step A: clean stale Bridge shards (preserving spawn_register_bridge_shard row order).
        perform 1 from spawn_shard_topology t where t.singleton for update;
        delete from spawn_bridge_shards s
         where not exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid
                and l.locktype = 'advisory'
                and l.classid = 1399957338::oid
                and l.objsubid = 2
                and l.granted
                and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key
         );
        get diagnostics v_stale_shards = row_count;

        select count(*)::integer into v_active_bridges
          from spawn_bridge_shards s
         where exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid
                and l.locktype = 'advisory'
                and l.classid = 1399957338::oid
                and l.objsubid = 2
                and l.granted
                and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key
         );

        -- Step E (run before acquiring per-agent L3 session locks so spawn_node_state -> L3
        -- order matches spawn_node_gw_* handlers without cross-table lock inversion).
        v_node_sweep := spawn_node_sweep();

        -- Step C: reclaim expired delivering leases deterministically per session L3 lock
        -- before Step D's SKIP LOCKED deletes so L3 never waits behind table row locks.
        for v_q in
            select q.id, q.session_id
              from spawn_agent_queue q
             where q.status = 'delivering'
               and coalesce(q.claimed_at_ms, q.updated_at_ms) + q.lease_ms <= v_now
             order by q.session_id, q.id
             limit v_max_row_deletes
        loop
            if v_last_session is distinct from v_q.session_id then
                perform pg_advisory_xact_lock(1399957401, hashtext(v_q.session_id));
                v_last_session := v_q.session_id;
            end if;
            v_step_rows := spawn_agent_queue_expire_leases(null, v_q.id, v_now);
            v_expired_queue_leases := v_expired_queue_leases + v_step_rows;
        end loop;

        -- Step D: bounded pruning of terminal operational tables only (run after Step C
        -- so rows failed in Step C keep updated_at_ms = v_now and FOR UPDATE SKIP LOCKED
        -- avoids waiting on concurrent spawn_human_agent_queue row locks).
        with doomed_q as (
            select q.id
              from spawn_agent_queue q
             where q.status in ('delivered', 'cancelled', 'failed')
               and q.updated_at_ms < v_now - v_queue_retention_ms
             order by q.updated_at_ms, q.id
             limit v_max_row_deletes
               for update skip locked
        )
        delete from spawn_agent_queue q
         using doomed_q d
         where q.id = d.id;
        get diagnostics v_deleted_queue_rows = row_count;

        with doomed_j as (
            select j.job_id
              from spawn_remote_jobs j
             where j.state in ('completed', 'fallback_local', 'dead_letter', 'cancelled')
               and coalesce(j.finished_at_ms, j.enqueued_at_ms) < v_now - v_jobs_retention_ms
               -- An agent job completed and not yet judged waits for collection.
               and not (j.kind = 'agent' and j.state = 'completed'
                        and j.result ->> 'lease_epoch' = j.lease_epoch::text)
               -- A dead-lettered agent job its delivered task still waits on
               -- stays until its alert is recorded (agent_jobs' dead letter).
               and not spawn_remote_job_dead_unalerted(j.job_id, j.kind, j.state, j.task_id)
             order by coalesce(j.finished_at_ms, j.enqueued_at_ms), j.job_id
             limit v_max_row_deletes
               for update skip locked
        )
        delete from spawn_remote_jobs j
         using doomed_j d
         where j.job_id = d.job_id;
        get diagnostics v_deleted_remote_jobs = row_count;

        -- Single audit record in control log.
        v_audit_event_id := spawn_host_record(jsonb_build_object(
            'type', 'host.gc',
            'dry_run', false,
            'active_bridges', v_active_bridges,
            'stale_shards', v_stale_shards,
            'expired_queue_leases', v_expired_queue_leases,
            'deleted_queue_rows', v_deleted_queue_rows,
            'deleted_remote_jobs', v_deleted_remote_jobs,
            'node_sweep', v_node_sweep
        ));
    else
        select count(*)::integer into v_stale_shards
          from spawn_bridge_shards s
         where not exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid
                and l.locktype = 'advisory'
                and l.classid = 1399957338::oid
                and l.objsubid = 2
                and l.granted
                and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key
         );

        select count(*)::integer into v_active_bridges
          from spawn_bridge_shards s
         where exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid
                and l.locktype = 'advisory'
                and l.classid = 1399957338::oid
                and l.objsubid = 2
                and l.granted
                and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key
         );

        select count(*)::integer into v_expired_queue_leases
          from (
              select 1
                from spawn_agent_queue q
               where q.status = 'delivering'
                 and coalesce(q.claimed_at_ms, q.updated_at_ms) + q.lease_ms <= v_now
               order by q.session_id, q.id
               limit v_max_row_deletes
          ) cand;

        select count(*)::integer into v_deleted_queue_rows
          from (
              select 1
                from spawn_agent_queue q
               where q.status in ('delivered', 'cancelled', 'failed')
                 and q.updated_at_ms < v_now - v_queue_retention_ms
               order by q.updated_at_ms, q.id
               limit v_max_row_deletes
          ) cand;

        select count(*)::integer into v_deleted_remote_jobs
          from (
              select 1
                from spawn_remote_jobs j
               where j.state in ('completed', 'fallback_local', 'dead_letter', 'cancelled')
                 and coalesce(j.finished_at_ms, j.enqueued_at_ms) < v_now - v_jobs_retention_ms
                 and not (j.kind = 'agent' and j.state = 'completed'
                          and j.result ->> 'lease_epoch' = j.lease_epoch::text)
                 and not spawn_remote_job_dead_unalerted(j.job_id, j.kind, j.state, j.task_id)
               order by coalesce(j.finished_at_ms, j.enqueued_at_ms), j.job_id
               limit v_max_row_deletes
          ) cand;
    end if;

    return jsonb_build_object(
        'dry_run', not v_apply,
        'active_bridges', v_active_bridges,
        'stale_shards', v_stale_shards,
        'expired_queue_leases', v_expired_queue_leases,
        'deleted_queue_rows', v_deleted_queue_rows,
        'deleted_remote_jobs', v_deleted_remote_jobs,
        'node_sweep', v_node_sweep,
        'audit_event_id', v_audit_event_id
    );
end
$$;

do $$
declare
    v_role text;
begin
    execute format(
        'alter function spawn_gc_sweep(jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke execute on function spawn_gc_sweep(jsonb) from public';
    foreach v_role in array array['spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format(
            'revoke execute on function spawn_gc_sweep(jsonb) from %I',
            spawn_login_role(v_role)
        );
    end loop;
end
$$;

-- Persistent per-device bearer / HttpOnly cookie credentials (`sd1.<id>.<secret>`).
-- Only the lowercase hex SHA-256 hash (`token_hash`) is persisted. No login
-- reads or writes the table itself: the reader verifies through
-- `spawn_verify_device_token` and the human login manages through
-- `spawn_human_device_tokens`. The reader's `grant select on all tables`
-- above runs on every apply and would take this table in from the second
-- apply on, so the block that closes this section revokes it from every
-- login again, each time. Both times are written by those two functions,
-- so neither column has a default.
create table if not exists spawn_device_tokens (
    id              text   primary key,
    label           text   not null,
    role            text   not null check (role in ('operator', 'viewer')),
    token_hash      text   not null unique,
    user_agent      text,
    created_at_ms   bigint not null,
    last_seen_at_ms bigint not null,
    revoked_at_ms   bigint
);

revoke all on spawn_device_tokens from public;

create index if not exists spawn_device_tokens_active
    on spawn_device_tokens (created_at_ms desc, id)
    where revoked_at_ms is null;

-- The device a token hash names, or null when no active device has it.
-- SECURITY DEFINER, because its callers hold nothing on the table: it is the
-- reader's only way to the one row whose hash it already presents, and it
-- returns no hash. It is also the one write the reader's login reaches:
-- `last_seen_at_ms`, which Device Management shows so an owner can tell a
-- device in use from a forgotten one. That write is made at most once a
-- minute for a device (a request a second would otherwise rewrite the row a
-- second), sets that one column of that one row and nothing a caller
-- chooses, and is skipped on a read-only server (a standby), where the
-- token still verifies. The minute is part of the UPDATE itself, so of
-- several verifications racing for one stale row only the first writes: the
-- others wait for its row lock, find the row fresh and write nothing.
-- Like every writer it takes the shared migration lock first, so a schema
-- apply never runs under it.
create or replace function spawn_verify_device_token(
    p_token_hash text
) returns jsonb
language plpgsql security definer as $$
declare
    v_row spawn_device_tokens%rowtype;
    v_now bigint;
begin
    if spawn_principal() is distinct from 'spawn_reader'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not verify device tokens', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();

    if p_token_hash is null or p_token_hash !~ '^[0-9a-f]{64}$' then
        return null;
    end if;

    select *
      into v_row
      from spawn_device_tokens
     where token_hash = p_token_hash
       and revoked_at_ms is null;
    if not found then
        return null;
    end if;

    v_now := spawn_now_ms();
    if v_now - v_row.last_seen_at_ms >= 60000 then
        begin
            update spawn_device_tokens
               set last_seen_at_ms = v_now
             where id = v_row.id
               and revoked_at_ms is null
               and last_seen_at_ms <= v_now - 60000;
            if found then
                v_row.last_seen_at_ms := v_now;
            end if;
        exception
            when read_only_sql_transaction then
                null;
        end;
    end if;

    return jsonb_build_object(
        'id', v_row.id,
        'label', v_row.label,
        'role', v_row.role,
        'user_agent', v_row.user_agent,
        'created_at_ms', v_row.created_at_ms,
        'last_seen_at_ms', v_row.last_seen_at_ms,
        'revoked_at_ms', v_row.revoked_at_ms
    );
end $$;

create or replace function spawn_human_device_tokens(
    p_op text,
    p_payload jsonb
) returns jsonb
language plpgsql security definer as $$
declare
    v_row spawn_device_tokens%rowtype;
    v_payload jsonb := coalesce(p_payload, '{}'::jsonb);
    v_id text;
    v_label text;
    v_role text;
    v_hash text;
    v_ua text;
    v_include_revoked boolean;
    v_now bigint;
    v_list jsonb;
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not manage device tokens', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();

    if coalesce(p_op, '') not in ('create', 'list', 'touch_ua', 'rename', 'revoke') then
        raise exception 'unknown device token operation %', quote_literal(p_op)
            using errcode = '22023';
    end if;

    if p_op = 'list' then
        v_include_revoked := coalesce((v_payload ->> 'include_revoked')::boolean, false);
        select coalesce(
            jsonb_agg(
                jsonb_build_object(
                    'id', d.id,
                    'label', d.label,
                    'role', d.role,
                    'user_agent', d.user_agent,
                    'created_at_ms', d.created_at_ms,
                    'last_seen_at_ms', d.last_seen_at_ms,
                    'revoked_at_ms', d.revoked_at_ms
                )
                order by d.created_at_ms desc, d.id desc
            ),
            '[]'::jsonb
        )
          into v_list
          from (
              select *
                from spawn_device_tokens
               where v_include_revoked or revoked_at_ms is null
               order by created_at_ms desc, id desc
               limit 200
          ) d;
        return jsonb_build_object('devices', v_list);
    end if;

    v_id := nullif(btrim(coalesce(v_payload ->> 'id', '')), '');
    if v_id is null or v_id !~ '^dev_[0-9a-f]{16}$' then
        raise exception 'invalid device id' using errcode = '22023';
    end if;

    if p_op in ('create', 'touch_ua') then
        v_ua := nullif(
            left(
                btrim(regexp_replace(coalesce(v_payload ->> 'user_agent', ''), '[\x00-\x1f\x7f]', ' ', 'g')),
                256
            ),
            ''
        );
    end if;

    if p_op in ('create', 'rename') then
        v_label := btrim(coalesce(v_payload ->> 'label', ''));
        if char_length(v_label) < 1 or char_length(v_label) > 80
           or v_label ~ '[\x00-\x1f\x7f]' then
            raise exception 'device label must be 1..=80 characters without control characters'
                using errcode = '22023';
        end if;
    end if;

    v_now := spawn_now_ms();

    if p_op = 'create' then
        v_role := coalesce(v_payload ->> 'role', 'operator');
        if v_role not in ('operator', 'viewer') then
            raise exception 'invalid device role' using errcode = '22023';
        end if;
        v_hash := v_payload ->> 'token_hash';
        if v_hash is null or v_hash !~ '^[0-9a-f]{64}$' then
            raise exception 'invalid device token hash' using errcode = '22023';
        end if;
        insert into spawn_device_tokens (
            id, label, role, token_hash, user_agent, created_at_ms, last_seen_at_ms, revoked_at_ms
        ) values (
            v_id, v_label, v_role, v_hash, v_ua, v_now, v_now, null
        )
        returning * into v_row;
    elsif p_op = 'touch_ua' then
        update spawn_device_tokens
           set user_agent = coalesce(v_ua, user_agent),
               last_seen_at_ms = v_now
         where id = v_id
           and revoked_at_ms is null
        returning * into v_row;
        if not found then
            raise exception 'active device % not found', quote_literal(v_id)
                using errcode = 'P0002';
        end if;
    elsif p_op = 'rename' then
        update spawn_device_tokens
           set label = v_label
         where id = v_id
           and revoked_at_ms is null
        returning * into v_row;
        if not found then
            raise exception 'active device % not found', quote_literal(v_id)
                using errcode = 'P0002';
        end if;
    elsif p_op = 'revoke' then
        update spawn_device_tokens
           set revoked_at_ms = coalesce(revoked_at_ms, v_now)
         where id = v_id
        returning * into v_row;
        if not found then
            raise exception 'device % not found', quote_literal(v_id)
                using errcode = 'P0002';
        end if;
    end if;

    return jsonb_build_object(
        'device',
        jsonb_build_object(
            'id', v_row.id,
            'label', v_row.label,
            'role', v_row.role,
            'user_agent', v_row.user_agent,
            'created_at_ms', v_row.created_at_ms,
            'last_seen_at_ms', v_row.last_seen_at_ms,
            'revoked_at_ms', v_row.revoked_at_ms
        )
    );
end $$;

do $$
declare
    v_login text;
begin
    execute format(
        'alter function spawn_verify_device_token(text) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke all on function spawn_verify_device_token(text) from public';
    -- Every apply, by name: an earlier shape of this section granted EXECUTE
    -- to the human login, `create or replace` keeps a function's grants, and
    -- `revoke ... from public` does not take back a grant made to a login.
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on function spawn_verify_device_token(text) from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format(
        'grant execute on function spawn_verify_device_token(text) to %I',
        spawn_login_role('spawn_reader')
    );

    execute format(
        'alter function spawn_human_device_tokens(text, jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke all on function spawn_human_device_tokens(text, jsonb) from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on function spawn_human_device_tokens(text, jsonb) from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format(
        'grant execute on function spawn_human_device_tokens(text, jsonb) to %I',
        spawn_login_role('spawn_human')
    );

    -- Every apply: `revoke ... from public` does not take back a grant made
    -- to a login by name, and the reader's is made again above each time.
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on table spawn_device_tokens from %I',
                       spawn_login_role(v_login));
    end loop;
end
$$;

-- ============================================================================
-- Follow-up ledger (issue #417, epic #426): the Wake-on-Record dispatch's
-- one-shot reminders. This whole section is ONE contiguous tail block so it
-- lifts out as a single migration under #380; the only earlier edits are the
-- three `follow_up.*` branches inside `spawn_control_apply` and the
-- `delete from spawn_follow_ups` in `spawn_control_refold`.
--
-- The table is the 1:1 SQL isomorphism of `spawn_core::follow_up::Resolution`:
-- an open row has no close markers; a told row carries the positive command
-- that delivered it; a cancelled row carries only its close time. The
-- `(session_id, key)` unique key is the idempotency identity of a reminder.
-- The id is assigned by `spawn_follow_ups_id_seq` inside the writer and
-- carried in the `follow_up.set` record, exactly as `mission.added` carries
-- its sequence id, so live apply and `spawn_control_refold` insert the same
-- primary key.
-- ============================================================================

create sequence if not exists spawn_follow_ups_id_seq;

create table if not exists spawn_follow_ups (
    id              bigint primary key check (id > 0),
    session_id      text   not null,
    -- The blank test trims exactly the 25 Unicode White_Space code points
    -- Rust's `char::is_whitespace` reports (U+0020 is the literal leading
    -- space; every other point is an explicit `\uXXXX` escape). Never write
    -- `\v` here: PostgreSQL E-strings decode `\v` as the literal letter `v`,
    -- not U+000B. The `[[:cntrl:]]` regex rejects C0/DEL controls outright,
    -- so a restricted login writing the table directly cannot smuggle a
    -- control character past the blank test.
    key             text   not null check (
                        octet_length(key) between 1 and 240
                    and btrim(key, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') <> ''
                    and key !~ '[[:cntrl:]]'),
    due_ms          bigint not null,
    note            text   not null check (
                        octet_length(note) between 1 and 1024
                    and btrim(note, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') <> ''
                    and note !~ '[[:cntrl:]]'),
    set_by          text   not null,
    set_at_ms       bigint not null,
    status          text   not null default 'open'
                           check (status in ('open', 'told', 'cancelled')),
    closed_at_ms    bigint,
    told_command_id bigint,
    unique (session_id, key),
    check (
        (status = 'open'      and closed_at_ms is null     and told_command_id is null)
     or (status = 'told'      and closed_at_ms is not null and told_command_id is not null and told_command_id > 0)
     or (status = 'cancelled' and closed_at_ms is not null and told_command_id is null)
    )
);

-- The dispatcher's wake scan reads only open rows, in due order; the partial
-- index keeps the closed history out of the hot path.
create index if not exists spawn_follow_ups_open on spawn_follow_ups (due_ms, id)
    where status = 'open';

revoke all on spawn_follow_ups from public;

-- Set (or idempotently re-return) a follow-up reminder. The owner (the
-- human CLI / controller) may set one for any `session_<body>`; the
-- supervisor login may set only its own `session_supervisor` reminder.
-- The domain windows mirror `spawn_core::follow_up` (60 seconds .. 90
-- days, keys up to 240 bytes, notes up to 1024 bytes), with R2 parity
-- and ordering rules:
--     * the blank test trims the same 25 Unicode White_Space code points as
--     Rust `char::is_whitespace` (the btrim trim-set literal in the two
--     checks below; identical to the table CHECK set). Every non-space
--     point is an explicit backslash-uXXXX escape; never write backslash-v
--     in an E-string (PostgreSQL decodes it as literal `v`);
--   * the supervisor scope and NULL-due rejections run BEFORE the
--     idempotency SELECT, so a restricted login cannot probe another
--     session's (session, key) identity;
--   * the idempotency lookup runs BEFORE the lead window so an aged
--     repeat of an identical row still returns its id;
--   * the lower lead bound is 55000 ms rather than 60000: the Rust request
--     is validated against the caller's clock a few milliseconds before
--     this function reads `spawn_now_ms()`, so an exact When::In(60_000)
--     must survive the validation-to-commit transit grace. The upper bound
--     stays exactly 7776000000 ms (90 days).
create or replace function spawn_follow_up_set(
    p_session text, p_key text, p_due_ms bigint, p_note text
) returns bigint language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_now bigint;
    v_id bigint;
    v_existing_id bigint;
    v_existing_due bigint;
    v_existing_note text;
    v_existing_status text;
    v_open_count bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not set follow-ups', session_user using errcode = '42501';
    end if;
    -- Scope first: the supervisor may touch only its own session, and this
    -- check precedes every lookup so no cross-session key can be probed.
    if v_caller = 'spawn_supervisor' and p_session <> 'session_supervisor' then
        raise exception 'the supervisor may set follow-ups only for session_supervisor'
            using errcode = '42501';
    end if;
    if p_due_ms is null then
        raise exception 'follow-up due time must be a non-null epoch millisecond'
            using errcode = '22023';
    end if;
    if p_session is null
       or octet_length(p_session) not between 1 and 256
       or p_session !~ '^session_[A-Za-z0-9_-]+$' then
        raise exception 'follow-up session id must be session_ followed by 1..256 url-safe bytes'
            using errcode = '22023';
    end if;
    if p_key is null
       or octet_length(p_key) not between 1 and 240
       or btrim(p_key, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') = ''
       or p_key ~ '[[:cntrl:]]' then
        raise exception 'follow-up key must be 1..240 non-blank bytes without control characters'
            using errcode = '22023';
    end if;
    if p_note is null
       or octet_length(p_note) not between 1 and 1024
       or btrim(p_note, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') = ''
       or p_note ~ '[[:cntrl:]]' then
        raise exception 'follow-up note must be 1..1024 non-blank bytes without control characters'
            using errcode = '22023';
    end if;

    -- Idempotency identity before the lead window. The same (session, key)
    -- with the same due and note is the same reminder and returns its id
    -- without a new record or event, even if its lead has aged past the
    -- transit-grace lower bound. A cancelled key is a permanent 23505
    -- refusal; any other field mismatch is also 23505.
    select id, due_ms, note, status
      into v_existing_id, v_existing_due, v_existing_note, v_existing_status
      from spawn_follow_ups
     where session_id = p_session and key = p_key;
    if v_existing_id is not null then
        if v_existing_status in ('open', 'told')
           and v_existing_due = p_due_ms and v_existing_note = p_note then
            return v_existing_id;
        end if;
        if v_existing_status = 'cancelled' then
            raise exception 'a follow-up with the same session and key was already cancelled'
                using errcode = '23505';
        end if;
        raise exception 'a follow-up with the same session and key already exists with different fields'
            using errcode = '23505';
    end if;

    v_now := spawn_now_ms();
    -- Numeric arithmetic so an extreme bigint argument cannot overflow the
    -- subtraction before the window check rejects it. The lower bound is
    -- 55000 ms (the 60 s contract minus the 5 s validation-to-commit
    -- transit grace); the upper bound is the exact 90-day maximum.
    if (p_due_ms::numeric - v_now::numeric) not between 55000 and 7776000000 then
        raise exception 'follow-up due time must be within 55000..7776000000 ms ahead of the database clock (60 s minimum with a 5 s validation-to-commit grace)'
            using errcode = '22023';
    end if;

    -- One session holds at most 32 open reminders; closing one frees a slot.
    select count(*) into v_open_count
      from spawn_follow_ups
     where session_id = p_session and status = 'open';
    if v_open_count >= 32 then
        raise exception 'a session may hold at most 32 open follow-ups'
            using errcode = '23514';
    end if;

    v_id := nextval('spawn_follow_ups_id_seq');
    perform spawn_control_record(jsonb_build_object(
        'type', 'follow_up.set',
        'id', v_id,
        'session_id', p_session,
        'key', p_key,
        'due_ms', p_due_ms,
        'note', p_note,
        'set_by', spawn_task_cancel_by()));
    return v_id;
end $$;

-- Cancel an open reminder. The owner may cancel any row; the supervisor only
-- rows of its own `session_supervisor`. Repeating a cancel on an already
-- cancelled row is a no-op; closing a told row is refused.
create or replace function spawn_follow_up_cancel(p_id bigint)
returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_session text;
    v_status text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not cancel follow-ups', session_user using errcode = '42501';
    end if;
    select session_id, status into v_session, v_status
      from spawn_follow_ups
     where id = p_id;
    if v_session is null then
        raise exception 'follow-up % does not exist', p_id using errcode = 'P0002';
    end if;
    if v_caller = 'spawn_supervisor' and v_session <> 'session_supervisor' then
        raise exception 'the supervisor may cancel only session_supervisor follow-ups'
            using errcode = '42501';
    end if;
    if v_status = 'cancelled' then
        return;
    end if;
    if v_status = 'told' then
        raise exception 'a told follow-up cannot be cancelled' using errcode = '23514';
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'follow_up.cancelled',
        'id', p_id,
        'by', spawn_task_cancel_by()));
end $$;

-- Mark a reminder told by the command that delivered it. Owner only (the
-- dispatcher/controller reports delivery). Repeating the same command is a
-- no-op; a different command on a told row, or any tell on a cancelled row,
-- is refused so the resolution stays monotone.
create or replace function spawn_follow_up_told(p_id bigint, p_command_id bigint)
returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_status text;
    v_existing_command bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is distinct from 'owner' then
        raise exception 'only the owner may mark a follow-up told' using errcode = '42501';
    end if;
    if p_command_id is null or p_command_id <= 0 then
        raise exception 'follow-up command id must be a positive bigint'
            using errcode = '22023';
    end if;
    select status, told_command_id into v_status, v_existing_command
      from spawn_follow_ups
     where id = p_id;
    if v_status is null then
        raise exception 'follow-up % does not exist', p_id using errcode = 'P0002';
    end if;
    if v_status = 'told' then
        if v_existing_command = p_command_id then
            return;
        end if;
        raise exception 'follow-up is already told with a different command'
            using errcode = '23505';
    end if;
    if v_status = 'cancelled' then
        raise exception 'a cancelled follow-up cannot be told' using errcode = '23514';
    end if;
    perform spawn_control_record(jsonb_build_object(
        'type', 'follow_up.told',
        'id', p_id,
        'command_id', p_command_id));
end $$;

-- Every apply: pin each definer function's search path (a caller's temp
-- schema must not shadow these tables/functions), take back the default
-- PUBLIC EXECUTE and every login grant, then re-issue exactly the grants
-- the least-privilege matrix allows. `create or replace` keeps a function's
-- ACLs, so the revokes are what make a tightened earlier shape converge.
do $$
declare
    v_sig text;
    v_login text;
begin
    foreach v_sig in array array[
        'spawn_follow_up_set(text,text,bigint,text)',
        'spawn_follow_up_cancel(bigint)',
        'spawn_follow_up_told(bigint,bigint)']
    loop
        execute format(
            'alter function %s set search_path = %I, pg_temp',
            v_sig, current_schema()
        );
        execute format('revoke all on function %s from public', v_sig);
        foreach v_login in array array[
            'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway']
        loop
            execute format('revoke all on function %s from %I',
                           v_sig, spawn_login_role(v_login));
        end loop;
    end loop;

    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway']
    loop
        execute format('revoke all on table spawn_follow_ups from %I',
                       spawn_login_role(v_login));
    end loop;

    -- Reader and supervisor read the ledger (the dispatcher's wake scan and
    -- the supervisor's board); human and node gateway get no table grant.
    execute format('grant select on table spawn_follow_ups to %I, %I',
                   spawn_login_role('spawn_reader'),
                   spawn_login_role('spawn_supervisor'));
    -- The supervisor writes only its own session's reminders through set and
    -- cancel; the told transition is the owner dispatcher's alone.
    execute format(
        'grant execute on function spawn_follow_up_set(text,text,bigint,text) to %I',
        spawn_login_role('spawn_supervisor'));
    execute format(
        'grant execute on function spawn_follow_up_cancel(bigint) to %I',
        spawn_login_role('spawn_supervisor'));
end
$$;
