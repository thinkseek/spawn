-- Model attestation, cross-source deduplication, and sanitized bill
-- reconciliation (Issue #733). Executed inside PostgresStore::migrate_once
-- right after schema.sql under the same exclusive L0 migration lock
-- (NS_SCHEMA_MIGRATE).

alter table spawn_cost_messages
    add column if not exists usage_source text not null default 'claude',
    add column if not exists requested_model text,
    add column if not exists attested_model text,
    add column if not exists attestation_kind text,
    add column if not exists attestation_ref text,
    add column if not exists first_event_id bigint not null default 0;

do $$ begin
    if exists (select 1 from pg_constraint where conrelid = 'spawn_cost_messages'::regclass
                  and conname = 'spawn_cost_messages_pkey'
                  and pg_get_constraintdef(oid) = 'PRIMARY KEY (message_id)') then
        alter table spawn_cost_messages drop constraint spawn_cost_messages_pkey,
            add constraint spawn_cost_messages_pkey primary key (usage_source, message_id);
    end if;
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_cost_messages'::regclass
                      and conname = 'spawn_cost_messages_attestation_kind_check') then
        alter table spawn_cost_messages add constraint spawn_cost_messages_attestation_kind_check
            check (attestation_kind is null or attestation_kind in ('receipt', 'signature', 'bill'));
    end if;
    if not exists (select 1 from pg_constraint where conrelid = 'spawn_cost_messages'::regclass
                      and conname = 'spawn_cost_messages_attestation_pair_check') then
        alter table spawn_cost_messages add constraint spawn_cost_messages_attestation_pair_check
            check ((attested_model is null) = (attestation_kind is null));
    end if;
end $$;

-- True when requested, reported, or attested models conflict (#733): trim and
-- lowercase, strip effort tiers and 6-8 digit date suffixes, resolve explicit
-- closed request aliases (`gemini-pro-orchestrator-neon` -> `gemini-4-neon`),
-- and allow Antigravity orchestrator requests (`gemini-pro-orchestrator*`) to
-- route sub-turns across the closed Gemini 4 companion family while still
-- enforcing reported==attested parity and rejecting cross-vendor/direct swaps.
-- Single source of truth for mismatch detection; never infers a vendor.
create or replace function spawn_cost_model_mismatch(p_req text, p_rep text, p_att text)
returns boolean language sql immutable as $$
    select case
        when (p_req is null and p_att is null)
          or (p_rep is null and p_att is null)
          or (p_req is null and p_rep is null)
          or (p_req = p_rep and (p_att is null or p_att = p_rep))
          or (p_req is null and p_rep = p_att)
        then false
        else (
            with norm as (
                select
                    u.ord,
                    s.c as raw_c,
                    case s.c
                        when 'gemini-pro-orchestrator-neon' then 'gemini-4-neon'
                        when 'gemini-pro-orchestrator' then 'gemini-4-carbon'
                        when 'gemini-pro-orchestrator-argon' then 'gemini-4-argon'
                        else s.c
                    end as canonical
                from unnest(array[p_req, p_rep, p_att]) with ordinality as u(raw, ord)
                cross join lateral (
                    select nullif(
                        regexp_replace(
                            regexp_replace(
                                regexp_replace(
                                    lower(btrim(
                                        regexp_replace(coalesce(u.raw, ''), '^\s+|\s+$', '', 'g'),
                                        E' \t\r\n\x0b\x0c' || chr(160) || chr(12288)
                                    )),
                                    '-(low|medium|high|xhigh|max)$', ''
                                ),
                                '-[0-9]{6,8}$', ''
                            ),
                            '-(low|medium|high|xhigh|max)$', ''
                        ),
                        ''
                    ) as c
                ) s
                where s.c is not null
            )
            select case
                when exists (
                    select 1 from norm
                    where ord = 1
                      and raw_c in (
                          'gemini-pro-orchestrator-neon',
                          'gemini-pro-orchestrator',
                          'gemini-pro-orchestrator-argon'
                      )
                ) then
                    exists (
                        select 1 from norm
                        where ord > 1
                          and canonical not in (
                              'gemini-4-neon',
                              'gemini-4-carbon',
                              'gemini-4-hydrogen',
                              'gemini-4-argon'
                          )
                    )
                    or (select count(distinct canonical) > 1 from norm where ord > 1)
                else
                    (select count(distinct canonical) > 1 from norm)
            end
        )
    end
$$;

create or replace function spawn_cost_task_conflict(p_task bigint)
returns boolean language sql stable security definer as $$
    select exists (select 1 from spawn_cost_messages c
        where c.task_id = p_task and spawn_cost_model_mismatch(c.requested_model, c.model, c.attested_model))
$$;

-- One selection for the idle check and the locked re-read after competing writers.
drop function if exists spawn_cost_changes(bigint);
create or replace function spawn_cost_changes(v_since bigint)
returns table(usage_source text, message_id text, execution_id text, agent_id text,
              session_id text, model text, at_ms bigint, i bigint, o bigint, w bigint,
              r bigint, event_id bigint, event_at_ms bigint) language sql stable as $$
    with raw as (
        select e.id, e.recorded_at_ms, e.agent_id, e.session_id, e.execution_id,
               coalesce(nullif(btrim(x.d ->> 'usage_source'), ''), nullif(btrim(x.d ->> 'source'), ''),
                        nullif(btrim(e.source), ''), 'claude') as usage_source,
               x.d ->> 'message_id' as message_id, x.d ->> 'model' as model,
               case when x.d ->> 'at_ms' ~ '^-?[0-9]{1,19}$' then case when (x.d ->> 'at_ms')::numeric between -9223372036854775808 and 9223372036854775807 then (x.d ->> 'at_ms')::bigint end end as at_ms,
               case when x.d ->> 'input_tokens' ~ '^[0-9]{1,19}$' then case when (x.d ->> 'input_tokens')::numeric <= 9223372036854775807 then (x.d ->> 'input_tokens')::bigint end end as i,
               case when x.d ->> 'output_tokens' ~ '^[0-9]{1,19}$' then case when (x.d ->> 'output_tokens')::numeric <= 9223372036854775807 then (x.d ->> 'output_tokens')::bigint end end as o,
               case when x.d ->> 'cache_write_tokens' ~ '^[0-9]{1,19}$' then case when (x.d ->> 'cache_write_tokens')::numeric <= 9223372036854775807 then (x.d ->> 'cache_write_tokens')::bigint end end as w,
               case when x.d ->> 'cache_read_tokens' ~ '^[0-9]{1,19}$' then case when (x.d ->> 'cache_read_tokens')::numeric <= 9223372036854775807 then (x.d ->> 'cache_read_tokens')::bigint end end as r
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' as d offset 0) x
         where e.event_name = 'model.usage' and e.recorded_at_ms >= v_since
           and e.execution_id is not null and nullif(x.d ->> 'message_id', '') is not null
    ), fresh as (
        select * from raw where nullif(model, '') is not null and at_ms is not null
           and i is not null and o is not null and w is not null and r is not null
    ), messages as (
        select b.usage_source, b.message_id, f.execution_id, f.agent_id, f.session_id,
               t.model, t.at_ms, b.i, b.o, b.w, b.r, g.event_id, g.event_at_ms
          from (select distinct on (usage_source, message_id) usage_source, message_id, i, o, w, r
                  from fresh order by usage_source, message_id, i::numeric + o::numeric + w::numeric + r::numeric desc nulls last, id) b
          join (select distinct on (usage_source, message_id) usage_source, message_id, execution_id, agent_id, session_id
                  from fresh order by usage_source, message_id, id) f using (usage_source, message_id)
          join (select distinct on (usage_source, message_id) usage_source, message_id, model, at_ms
                  from fresh order by usage_source, message_id, at_ms, id) t using (usage_source, message_id)
          join (select usage_source, message_id, max(id) as event_id, max(recorded_at_ms) as event_at_ms
                  from fresh group by usage_source, message_id) g using (usage_source, message_id)
    )
    select m.* from messages m
      left join spawn_cost_messages c on c.usage_source = m.usage_source and c.message_id = m.message_id
     where c.message_id is null
        or m.i::numeric + m.o::numeric + m.w::numeric + m.r::numeric
           > c.input_tokens::numeric + c.output_tokens::numeric + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric
        or m.at_ms < c.at_ms
$$;

create or replace function spawn_cost_record(p_prices jsonb)
returns integer language plpgsql security definer as $$
declare v_since bigint; v_count integer;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not record costs', session_user using errcode = '42501';
    end if;
    if jsonb_typeof(p_prices) is distinct from 'object' then
        raise exception 'the prices are a JSON object, not %', p_prices;
    end if;
    perform spawn_lock_migrate_shared();
    select coalesce(max(event_at_ms), 0) - 600000 into v_since from spawn_cost_messages;
    if not exists (select 1 from spawn_cost_changes(v_since)) then return 0; end if;
    perform pg_advisory_xact_lock(1399957341);
    p_prices := spawn_cost_catalog(p_prices);
    select coalesce(max(event_at_ms), 0) - 600000 into v_since from spawn_cost_messages;
    with placed as (
        select m.*, t.task_id, k.mission_id, spawn_cost_price_lookup(p_prices, m.model) as rates,
               coalesce(
                   (select nullif(btrim(j.spec #>> '{inputs,model}'), '') from spawn_remote_jobs j
                     where left(m.execution_id, 5) = 'exec_' and j.job_id = substr(m.execution_id, 6) and j.kind = 'agent'),
                   (select nullif(btrim(e.kind -> 'detail' -> 'metadata' ->> 'requested_model'), '') from spawn_events e
                     where e.execution_id = m.execution_id and e.event_name = 'agent.observed'
                       and e.kind -> 'detail' ->> 'event_kind' = 'usage_report' order by e.id desc limit 1),
                   (select nullif(btrim(s.kind -> 'detail' -> 'launch' ->> 'model'), '') from spawn_events s
                     where s.session_id = m.session_id and s.event_name = 'execution.started'
                       and s.execution_id = m.execution_id order by s.id desc limit 1)) as requested_model
          from spawn_cost_changes(v_since) m
         cross join lateral (
               select coalesce(
                   (select j.task_id from spawn_remote_jobs j
                     where left(m.execution_id, 5) = 'exec_' and j.job_id = substr(m.execution_id, 6) and j.kind = 'agent'),
                   (select k.id from mission_tasks k where k.agent_id = m.agent_id and k.created_at_ms <= m.at_ms
                     order by k.created_at_ms desc, k.id desc limit 1),
                   (select k.id from mission_tasks k where k.agent_id = m.agent_id
                       and k.created_at_ms <= (select min(s.recorded_at_ms) from spawn_events s
                            where s.session_id = m.session_id and s.event_name = 'execution.started' and s.execution_id = m.execution_id)
                     order by k.created_at_ms desc, k.id desc limit 1)) as task_id) t
          left join mission_tasks k on k.id = t.task_id
    ), upserted as (
    insert into spawn_cost_messages as c
        (usage_source, message_id, execution_id, agent_id, session_id, task_id, mission_id,
         model, at_ms, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens,
         usd, rates, event_id, event_at_ms, recorded_at_ms, requested_model, first_event_id)
    select p.usage_source, p.message_id, p.execution_id, p.agent_id, p.session_id, p.task_id,
           p.mission_id, p.model, p.at_ms, p.i, p.o, p.w, p.r,
           spawn_cost_usd(p.rates, p.i, p.o, p.w, p.r), p.rates, p.event_id, p.event_at_ms,
           spawn_now_ms(), p.requested_model, p.event_id
      from placed p
    on conflict (usage_source, message_id) do update set
        at_ms = least(c.at_ms, excluded.at_ms), event_id = greatest(c.event_id, excluded.event_id),
        event_at_ms = greatest(c.event_at_ms, excluded.event_at_ms),
        requested_model = coalesce(c.requested_model, excluded.requested_model),
        (input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, usd, rates, recorded_at_ms) = (
            select case when g then excluded.input_tokens else c.input_tokens end,
                   case when g then excluded.output_tokens else c.output_tokens end,
                   case when g then excluded.cache_write_tokens else c.cache_write_tokens end,
                   case when g then excluded.cache_read_tokens else c.cache_read_tokens end,
                   case when g then excluded.usd else c.usd end,
                   case when g then excluded.rates else c.rates end,
                   case when g then excluded.recorded_at_ms else c.recorded_at_ms end
              from (select (excluded.input_tokens::numeric + excluded.output_tokens::numeric
                            + excluded.cache_write_tokens::numeric + excluded.cache_read_tokens::numeric
                            > c.input_tokens::numeric + c.output_tokens::numeric
                              + c.cache_write_tokens::numeric + c.cache_read_tokens::numeric) as g) x)
    returning c.usage_source, c.message_id
    ), dropped as (
        delete from spawn_cost_session_messages s
         where exists (select 1 from upserted u where u.usage_source = 'claude' and u.message_id = s.message_id)
        returning 1
    )
    select count(*) into v_count from upserted;
    if v_count > 0 then
        perform pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text from pg_class c where c.oid = 'spawn_cost_messages'::regclass));
    end if;
    return v_count;
end $$;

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
    perform pg_advisory_xact_lock(1399957341);
    p_prices := spawn_cost_catalog(p_prices);
    with given as (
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
        select p.*, t.task_id, k.mission_id, spawn_cost_price_lookup(p_prices, p.model) as rates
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
            (usage_source, message_id, execution_id, agent_id, session_id, task_id, mission_id,
             model, at_ms, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens,
             usd, rates, event_id, event_at_ms, recorded_at_ms, first_event_id)
        select 'claude', t.message_id, t.execution_id, t.agent_id, t.session_id, t.task_id,
               t.mission_id, t.model, t.at_ms, coalesce(t.input, 0), coalesce(t.output, 0),
               coalesce(t.cache_write, 0), coalesce(t.cache_read, 0),
               spawn_cost_usd(t.rates, coalesce(t.input, 0), coalesce(t.output, 0),
                              coalesce(t.cache_write, 0), coalesce(t.cache_read, 0)),
               t.rates, 0, 0, spawn_now_ms(), 0
          from tasked t
        on conflict (usage_source, message_id) do nothing
        returning message_id
    ), dropped as (
        delete from spawn_cost_session_messages s
         where s.message_id in (select message_id from added)
        returning 1
    )
    select (select count(*) from added),
           (select count(*) from given) - (select count(*) from placed)
      into v_counted, v_unplaced;
    if v_counted > 0 then
        perform pg_notify('spawn_cost', (select c.relnamespace::regnamespace::text from pg_class c
                                         where c.oid = 'spawn_cost_messages'::regclass));
    end if;
    return jsonb_build_object('counted', v_counted, 'unplaced', v_unplaced);
end $$;

create or replace function spawn_cost_session_record(p_prices jsonb, p_messages jsonb, p_files jsonb)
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
    if jsonb_typeof(p_messages) is distinct from 'array' then
        raise exception 'the messages are a JSON array, not %', p_messages;
    end if;
    if jsonb_typeof(p_files) is distinct from 'array' then
        raise exception 'the files are a JSON array, not %', p_files;
    end if;
    perform spawn_lock_migrate_shared();
    if jsonb_array_length(p_messages) = 0 and jsonb_array_length(p_files) = 0 then
        return jsonb_build_object('counted', 0, 'changed', 0, 'engine', 0, 'invalid', 0);
    end if;
    perform pg_advisory_xact_lock(1399957341);
    p_prices := spawn_cost_catalog(p_prices);
    with lines as (
        select x.message_id, x.project, x.session_id, x.model, x.at_ms,
               coalesce(x.input, 0) as input, coalesce(x.output, 0) as output,
               coalesce(x.cache_write, 0) as cache_write, coalesce(x.cache_read, 0) as cache_read,
               coalesce(x.input, 0)::numeric + coalesce(x.output, 0)::numeric
                 + coalesce(x.cache_write, 0)::numeric + coalesce(x.cache_read, 0)::numeric as total
          from jsonb_to_recordset(p_messages)
               as x(message_id text, project text, session_id text, model text, at_ms bigint,
                    input bigint, output bigint, cache_write bigint, cache_read bigint)
         where nullif(x.message_id, '') is not null and nullif(x.project, '') is not null
           and nullif(x.session_id, '') is not null and nullif(x.model, '') is not null
           and x.at_ms is not null
    ), given as (
        select t.message_id, t.project, t.session_id, t.model, t.at_ms,
               b.input, b.output, b.cache_write, b.cache_read, b.total
          from (select distinct on (message_id) message_id, project, session_id, model, at_ms
                  from lines order by message_id, at_ms, total desc) t
          join (select distinct on (message_id) message_id, input, output, cache_write,
                       cache_read, total
                  from lines order by message_id, total desc, at_ms) b using (message_id)
    ), engine as (
        select g.message_id from given g
         where exists (select 1 from spawn_cost_messages c
                        where c.usage_source = 'claude' and c.message_id = g.message_id)
    ), yielded as (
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
               spawn_cost_usd(spawn_cost_price_lookup(p_prices, g.model), g.input, g.output,
                              g.cache_write, g.cache_read),
               spawn_cost_price_lookup(p_prices, g.model), spawn_now_ms()
          from given g
         where g.message_id not in (select message_id from engine)
           and g.message_id not in (select message_id from held)
        on conflict (message_id) do nothing
        returning 1
    ), grown as (
        update spawn_cost_session_messages m
           set input_tokens = case when g.total > h.total then g.input else m.input_tokens end,
               output_tokens = case when g.total > h.total then g.output else m.output_tokens end,
               cache_write_tokens = case when g.total > h.total then g.cache_write
                                         else m.cache_write_tokens end,
               cache_read_tokens = case when g.total > h.total then g.cache_read
                                        else m.cache_read_tokens end,
               usd = case when g.total > h.total
                          then spawn_cost_usd(spawn_cost_price_lookup(p_prices, m.model),
                                              g.input, g.output,
                                              g.cache_write, g.cache_read)
                          else m.usd end,
               rates = case when g.total > h.total
                            then spawn_cost_price_lookup(p_prices, m.model) else m.rates end,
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
    select (select count(*) from added), (select count(*) from grown),
           (select count(*) from engine),
           jsonb_array_length(p_messages) - (select count(*) from lines)
      into v_counted, v_changed, v_engine, v_invalid;
    return jsonb_build_object('counted', v_counted, 'changed', v_changed, 'engine', v_engine,
                              'invalid', v_invalid);
end $$;

create or replace function spawn_task_models(p_task bigint)
returns jsonb language sql stable security definer as $$
    select jsonb_build_object(
        'served_model', coalesce(m.attested_model, m.model),
        'reported_model', m.model,
        'requested_model', coalesce(m.requested_model, s.kind -> 'detail' -> 'launch' ->> 'model'),
        'attested_model', m.attested_model,
        'attestation_kind', m.attestation_kind,
        'usage_source', m.usage_source,
        'model_mismatch', spawn_cost_model_mismatch(
            coalesce(m.requested_model, s.kind -> 'detail' -> 'launch' ->> 'model'),
            m.model,
            m.attested_model
        ),
        'launch_engine', s.kind -> 'detail' ->> 'engine',
        'launch_model', s.kind -> 'detail' -> 'launch' ->> 'model')
      from (select 1) one
      left join lateral (
        select c.model, c.requested_model, c.attested_model, c.attestation_kind, c.usage_source
          from spawn_cost_messages c
         where c.task_id = p_task
         order by c.at_ms desc, c.event_id desc limit 1) m on true
      left join lateral (
        select e.kind from spawn_events e
         where e.session_id = (select k.session_id from mission_tasks k where k.id = p_task)
           and e.event_name = 'execution.started'
         order by e.id desc limit 1) s on true
$$;

create or replace function spawn_task_models_bulk(p_tasks bigint[])
returns table (task_id bigint, models jsonb)
language sql stable security definer as $$
    with wanted as materialized (
        select k.id as task_id, k.session_id
          from mission_tasks k
         where k.id = any(p_tasks)
    ), sessions as materialized (
        select distinct session_id from wanted where session_id is not null
    ), latest_start as materialized (
        select s.session_id, e.kind
          from sessions s
          join lateral (
            select e.kind from spawn_events e
             where e.session_id = s.session_id
               and e.event_name = 'execution.started'
             order by e.id desc limit 1
          ) e on true
    ), rows as materialized (
        select w.task_id,
               m.model,
               coalesce(m.requested_model, s.kind -> 'detail' -> 'launch' ->> 'model') as req_model,
               m.attested_model,
               m.attestation_kind,
               m.usage_source,
               s.kind -> 'detail' ->> 'engine' as launch_engine,
               s.kind -> 'detail' -> 'launch' ->> 'model' as launch_model
          from wanted w
          left join lateral (
            select c.model, c.requested_model, c.attested_model,
                   c.attestation_kind, c.usage_source
              from spawn_cost_messages c
             where c.task_id = w.task_id
             order by c.at_ms desc, c.event_id desc limit 1
          ) m on true
          left join latest_start s on s.session_id = w.session_id
    ), distinct_triples as materialized (
        select distinct req_model, model, attested_model from rows
    ), triples as materialized (
        select req_model, model, attested_model,
               spawn_cost_model_mismatch(req_model, model, attested_model) as mismatch
          from distinct_triples
    )
    select r.task_id,
           jsonb_build_object(
               'served_model', coalesce(r.attested_model, r.model),
               'reported_model', r.model,
               'requested_model', r.req_model,
               'attested_model', r.attested_model,
               'attestation_kind', r.attestation_kind,
               'usage_source', r.usage_source,
               'model_mismatch', t.mismatch,
               'launch_engine', r.launch_engine,
               'launch_model', r.launch_model) as models
      from rows r
      join triples t
        on t.req_model is not distinct from r.req_model
       and t.model is not distinct from r.model
       and t.attested_model is not distinct from r.attested_model
$$;

-- Sanitized provider billing documents and FX rates for reconciliation (#733).
create table if not exists spawn_cost_bills (
    source text not null check (source <> ''),
    document_id text not null check (document_id <> ''),
    line_key text not null default '_total' check (line_key <> ''),
    currency text not null check (currency ~ '^[A-Z]{3}$'),
    amount numeric not null,
    fx_rate_to_usd numeric check (fx_rate_to_usd is null or fx_rate_to_usd > 0),
    period_start_ms bigint not null,
    period_end_ms bigint not null check (period_end_ms > period_start_ms),
    ingested_at_ms bigint not null,
    model text,
    usage_source text,
    message_id text,
    execution_id text,
    account text,
    primary key (source, document_id, line_key)
);
create index if not exists spawn_cost_bills_period on spawn_cost_bills (period_start_ms, period_end_ms);
create index if not exists spawn_cost_bills_ingested on spawn_cost_bills (ingested_at_ms);

create table if not exists spawn_cost_fx_rates (
    currency text not null check (currency ~ '^[A-Z]{3}$'),
    effective_ms bigint not null,
    rate_to_usd numeric not null check (rate_to_usd > 0),
    source text not null check (source <> ''),
    ingested_at_ms bigint not null,
    primary key (currency, effective_ms)
);

do $$
declare
    v_fn text;
    v_login text;
begin
    foreach v_fn in array array[
        'spawn_cost_model_mismatch(text, text, text)',
        'spawn_cost_task_conflict(bigint)',
        'spawn_cost_changes(bigint)',
        'spawn_cost_record(jsonb)',
        'spawn_cost_archive_record(jsonb, jsonb)',
        'spawn_cost_session_record(jsonb, jsonb, jsonb)',
        'spawn_task_models(bigint)',
        'spawn_task_models_bulk(bigint[])'
    ] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_fn, current_schema());
        execute format('revoke execute on function %s from public', v_fn);
    end loop;
    execute 'revoke all on table spawn_cost_bills, spawn_cost_fx_rates from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'
    ] loop
        foreach v_fn in array array[
            'spawn_cost_model_mismatch(text, text, text)',
            'spawn_cost_task_conflict(bigint)',
            'spawn_cost_changes(bigint)',
            'spawn_cost_record(jsonb)',
            'spawn_cost_archive_record(jsonb, jsonb)',
            'spawn_cost_session_record(jsonb, jsonb, jsonb)',
            'spawn_task_models(bigint)',
            'spawn_task_models_bulk(bigint[])'
        ] loop
            execute format('revoke all on function %s from %I', v_fn, spawn_login_role(v_login));
        end loop;
        execute format('revoke all on table spawn_cost_bills, spawn_cost_fx_rates from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format(
        'grant execute on function spawn_cost_model_mismatch(text, text, text), '
        'spawn_cost_task_conflict(bigint), spawn_task_models(bigint), '
        'spawn_task_models_bulk(bigint[]) to %I',
        spawn_login_role('spawn_reader')
    );
    execute format(
        'grant execute on function spawn_cost_task_conflict(bigint), '
        'spawn_task_models(bigint), spawn_task_models_bulk(bigint[]) to %I',
        spawn_login_role('spawn_supervisor')
    );
    execute format(
        'grant select on table spawn_cost_bills, spawn_cost_fx_rates to %I',
        spawn_login_role('spawn_reader')
    );
end
$$;
