-- Terminal-event Web Push outbox: one delivery per enabled subscription per
-- terminal/decision event, with a stable dedupe key for repeated observations.
-- Serve writes through the definer function `spawn_human_push_events`.

create table if not exists spawn_push_deliveries (
    id              bigint generated always as identity primary key,
    event_id        bigint not null,
    dedupe_key      text not null,
    subscription_id bigint not null references spawn_push_subscriptions(id) on delete cascade,
    payload         jsonb not null,
    status          text not null default 'pending'
                    check (status in ('pending','sending','sent','failed','gone')),
    attempts        integer not null default 0,
    created_at_ms   bigint not null,
    updated_at_ms   bigint not null,
    unique (event_id, subscription_id),
    unique (dedupe_key, subscription_id)
);
create index if not exists spawn_push_deliveries_pending
    on spawn_push_deliveries (id) where status = 'pending';
revoke all on spawn_push_deliveries from public;

create or replace function spawn_human_push_events(p_op text, p_payload jsonb) returns jsonb
language plpgsql security definer as $$
declare
    v_now       bigint := spawn_now_ms();
    v_payload   jsonb := coalesce(p_payload, '{}'::jsonb);
    v_event_id  bigint;
    v_event_name text;
    v_count     integer;
    v_claimed   jsonb;
    v_id        bigint;
    v_outcome   text;
    v_limit     integer := greatest(1, least(100, coalesce((v_payload ->> 'limit')::integer, 20)));
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not manage push deliveries', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    if coalesce(p_op, '') not in ('enqueue', 'claim', 'mark', 'requeue') then
        raise exception 'unknown push event operation %', quote_literal(p_op) using errcode = '22023';
    end if;

    if p_op = 'enqueue' then
        v_event_id := (v_payload ->> 'event_id')::bigint;
        v_event_name := left(coalesce(v_payload ->> 'event_name', ''), 120);
        insert into spawn_push_deliveries
            (event_id, dedupe_key, subscription_id, payload, created_at_ms, updated_at_ms)
        select v_event_id,
               left(coalesce(v_payload ->> 'dedupe_key', 'evt:' || v_event_id::text), 200),
               s.id, coalesce(v_payload -> 'payload', '{}'::jsonb), v_now, v_now
          from spawn_push_subscriptions s
          join spawn_push_settings g on g.owner = s.owner and g.enabled
        on conflict (dedupe_key, subscription_id) do nothing;
        get diagnostics v_count = row_count;
        return jsonb_build_object('enqueued', v_count, 'event_name', v_event_name);
    end if;

    if p_op = 'claim' then
        update spawn_push_deliveries
           set status = 'pending', updated_at_ms = v_now
         where status = 'sending' and updated_at_ms < v_now - 120000;
        with claimed as (
            update spawn_push_deliveries d
               set status = 'sending', attempts = attempts + 1, updated_at_ms = v_now
              from (
                  select d.id
                    from spawn_push_deliveries d
                    join spawn_push_subscriptions s on s.id = d.subscription_id
                    join spawn_push_settings g on g.owner = s.owner and g.enabled
                   where d.status = 'pending'
                   order by d.id limit v_limit for update of d skip locked
              ) c
             where d.id = c.id
            returning d.id, d.event_id, d.payload, d.attempts, d.subscription_id
        )
        select coalesce(jsonb_agg(jsonb_build_object(
            'id', c.id, 'event_id', c.event_id, 'payload', c.payload, 'attempts', c.attempts,
            'endpoint', s.endpoint, 'p256dh', s.p256dh, 'auth', s.auth)), '[]'::jsonb)
          into v_claimed
          from claimed c
          join spawn_push_subscriptions s on s.id = c.subscription_id;
        return v_claimed;
    end if;

    if p_op = 'mark' then
        v_id := (v_payload ->> 'id')::bigint;
        v_outcome := coalesce(v_payload ->> 'outcome', '');
        if v_outcome not in ('sent', 'failed', 'gone') then
            raise exception 'invalid push outcome %', quote_literal(v_outcome) using errcode = '22023';
        end if;
        update spawn_push_deliveries
           set status = v_outcome, updated_at_ms = v_now
         where id = v_id;
        if v_outcome = 'gone' then
            delete from spawn_push_subscriptions
             where id = (select subscription_id from spawn_push_deliveries where id = v_id);
        end if;
        return jsonb_build_object('ok', true);
    end if;

    if p_op = 'requeue' then
        v_id := (v_payload ->> 'id')::bigint;
        update spawn_push_deliveries
           set status = 'pending', updated_at_ms = v_now
         where id = v_id and status = 'sending';
        return jsonb_build_object('ok', true);
    end if;

    return jsonb_build_object('ok', false);
end $$;
revoke execute on function spawn_human_push_events(text, jsonb) from public;

do $$
declare
    v_human text := spawn_login_role('spawn_human');
    v_reader text := spawn_login_role('spawn_reader');
    v_schema text := current_schema();
begin
    execute format('alter function spawn_human_push_events(text, jsonb) set search_path = %I, pg_temp', v_schema);
    execute format('grant execute on function spawn_human_push_events(text, jsonb) to %I', v_human);
    execute format('revoke all on spawn_push_deliveries from %I', v_reader);
end $$;
