-- Mobile browser Web Push (zero-credential standard Web Push; RFC 8291).
-- PR1: owner opt-in, persisted subscriptions and the server-generated VAPID
-- key pair. The delivery outbox/event fan-out lands in a later layer.
-- Roles never get direct table DML: serve writes through the definer
-- function `spawn_human_push`, and readers get public status through
-- `spawn_push_status`. The VAPID private key is never readable by spawn_reader.

create table if not exists spawn_push_subscriptions (
    id              bigint generated always as identity primary key,
    owner           text not null,
    endpoint        text not null unique,
    p256dh          text not null,
    auth            text not null,
    created_at_ms   bigint not null,
    updated_at_ms   bigint not null
);
revoke all on spawn_push_subscriptions from public;

create table if not exists spawn_push_settings (
    owner           text primary key,
    enabled         boolean not null default false,
    updated_at_ms   bigint not null
);
revoke all on spawn_push_settings from public;

create table if not exists spawn_push_vapid (
    id              smallint primary key default 1 check (id = 1),
    public_key      text not null,
    private_pkcs8   text not null,
    created_at_ms   bigint not null
);
revoke all on spawn_push_vapid from public;

-- Public, non-secret status for the authenticated owner.
create or replace function spawn_push_status(p_owner text) returns jsonb
language plpgsql security definer as $$
declare
    v_owner text := left(btrim(coalesce(p_owner, '')), 128);
    v_out jsonb;
begin
    if v_owner = '' then
        raise exception 'push owner required' using errcode = '22023';
    end if;
    if spawn_principal() not in ('spawn_reader', 'human', 'spawn_supervisor')
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not read push status', session_user using errcode = '42501';
    end if;
    select jsonb_build_object(
        'enabled', coalesce((select enabled from spawn_push_settings where owner = v_owner), false),
        'vapid_public_key', (select public_key from spawn_push_vapid where id = 1),
        'subscriptions', (select count(*) from spawn_push_subscriptions where owner = v_owner)
    ) into v_out;
    return v_out;
end $$;
revoke execute on function spawn_push_status(text) from public;

-- Owner-scoped human writes: opt-in, subscription lifecycle, VAPID key.
create or replace function spawn_human_push(p_op text, p_payload jsonb) returns jsonb
language plpgsql security definer as $$
declare
    v_now       bigint := spawn_now_ms();
    v_payload   jsonb := coalesce(p_payload, '{}'::jsonb);
    v_owner     text := left(btrim(coalesce(v_payload ->> 'owner', '')), 128);
    v_endpoint  text;
    v_p256dh    text;
    v_auth      text;
    v_enabled   boolean;
    v_id        bigint;
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not manage push', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    if coalesce(p_op, '') not in (
        'set_enabled', 'register', 'unregister', 'vapid_put', 'vapid_get') then
        raise exception 'unknown push operation %', quote_literal(p_op) using errcode = '22023';
    end if;
    if p_op in ('set_enabled', 'register', 'unregister') and v_owner = '' then
        raise exception 'push owner required' using errcode = '22023';
    end if;

    if p_op = 'set_enabled' then
        v_enabled := coalesce((v_payload ->> 'enabled')::boolean, false);
        insert into spawn_push_settings (owner, enabled, updated_at_ms)
        values (v_owner, v_enabled, v_now)
        on conflict (owner) do update
            set enabled = excluded.enabled, updated_at_ms = excluded.updated_at_ms;
        return jsonb_build_object('enabled', v_enabled);
    end if;

    if p_op = 'register' then
        v_endpoint := btrim(coalesce(v_payload ->> 'endpoint', ''));
        v_p256dh := btrim(coalesce(v_payload -> 'keys' ->> 'p256dh', ''));
        v_auth := btrim(coalesce(v_payload -> 'keys' ->> 'auth', ''));
        if v_endpoint !~ '^https://[^[:space:]]+$' or char_length(v_endpoint) > 2048 then
            raise exception 'invalid push endpoint' using errcode = '22023';
        end if;
        if v_p256dh !~ '^[A-Za-z0-9_-]{86,88}$' then
            raise exception 'invalid push p256dh key' using errcode = '22023';
        end if;
        if v_auth !~ '^[A-Za-z0-9_-]{21,23}$' then
            raise exception 'invalid push auth secret' using errcode = '22023';
        end if;
        insert into spawn_push_subscriptions
            (owner, endpoint, p256dh, auth, created_at_ms, updated_at_ms)
        values (v_owner, v_endpoint, v_p256dh, v_auth, v_now, v_now)
        on conflict (endpoint) do update
            set owner = excluded.owner,
                p256dh = excluded.p256dh,
                auth = excluded.auth,
                updated_at_ms = excluded.updated_at_ms
        returning id into v_id;
        return jsonb_build_object('id', v_id);
    end if;

    if p_op = 'unregister' then
        v_endpoint := btrim(coalesce(v_payload ->> 'endpoint', ''));
        delete from spawn_push_subscriptions
         where owner = v_owner and endpoint = v_endpoint;
        return jsonb_build_object('deleted', found);
    end if;

    if p_op = 'vapid_put' then
        insert into spawn_push_vapid (id, public_key, private_pkcs8, created_at_ms)
        values (1, v_payload ->> 'public_key', v_payload ->> 'private_pkcs8', v_now)
        on conflict (id) do update
            set public_key = excluded.public_key,
                private_pkcs8 = excluded.private_pkcs8;
        return jsonb_build_object('ok', true);
    end if;

    if p_op = 'vapid_get' then
        return coalesce((
            select jsonb_build_object('public_key', public_key, 'private_pkcs8', private_pkcs8)
              from spawn_push_vapid where id = 1
        ), '{}'::jsonb);
    end if;

    return jsonb_build_object('ok', false);
end $$;
revoke execute on function spawn_human_push(text, jsonb) from public;

do $$
declare
    v_human text := spawn_login_role('spawn_human');
    v_reader text := spawn_login_role('spawn_reader');
    v_schema text := current_schema();
begin
    execute format('alter function spawn_human_push(text, jsonb) set search_path = %I, pg_temp', v_schema);
    execute format('alter function spawn_push_status(text) set search_path = %I, pg_temp', v_schema);
    execute format('grant execute on function spawn_human_push(text, jsonb) to %I', v_human);
    execute format('grant execute on function spawn_push_status(text) to %I', v_reader);
    execute format('revoke all on spawn_push_subscriptions, spawn_push_settings, '
        || 'spawn_push_vapid from %I', v_reader);
end $$;
