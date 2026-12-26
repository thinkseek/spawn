-- Persistent per-device bearer / HttpOnly cookie credentials (`sd1.<id>.<secret>`).
create table if not exists spawn_device_tokens (
    id              text   primary key,
    label           text   not null,
    role            text   not null check (role in ('operator', 'viewer')),
    token_hash      text   not null unique,
    user_agent      text,
    created_at_ms   bigint not null,
    last_seen_at_ms bigint not null,
    revoked_at_ms   bigint);
revoke all on spawn_device_tokens from public;
create index if not exists spawn_device_tokens_active on spawn_device_tokens (created_at_ms desc, id)
    where revoked_at_ms is null;

-- The device a token hash names, or null when no active device has it.
create or replace function spawn_verify_device_token(p_token_hash text) returns jsonb language plpgsql security definer as $$
declare
    v_row spawn_device_tokens%rowtype;
    v_now bigint;
begin
    if spawn_principal() is distinct from 'spawn_reader' and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not verify device tokens', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    if p_token_hash is null or p_token_hash !~ '^[0-9a-f]{64}$' then
        return null;
    end if;
    select * into v_row
      from spawn_device_tokens
     where token_hash = p_token_hash and revoked_at_ms is null;
    if not found then
        return null;
    end if;
    v_now := spawn_now_ms();
    if v_now - v_row.last_seen_at_ms >= 60000 then
        begin
            update spawn_device_tokens set last_seen_at_ms = v_now
             where id = v_row.id and revoked_at_ms is null and last_seen_at_ms <= v_now - 60000;
            if found then
                v_row.last_seen_at_ms := v_now;
            end if;
        exception
            when read_only_sql_transaction then
                null;
        end;
    end if;
    return jsonb_build_object('id', v_row.id, 'label', v_row.label, 'role', v_row.role, 'user_agent', v_row.user_agent,
        'created_at_ms', v_row.created_at_ms, 'last_seen_at_ms', v_row.last_seen_at_ms, 'revoked_at_ms', v_row.revoked_at_ms);
end $$;

create or replace function spawn_human_device_tokens(p_op text, p_payload jsonb) returns jsonb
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
    if spawn_principal() is distinct from 'human' and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not manage device tokens', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    if coalesce(p_op, '') not in ('create', 'list', 'touch_ua', 'rename', 'revoke') then
        raise exception 'unknown device token operation %', quote_literal(p_op) using errcode = '22023';
    end if;
    if p_op = 'list' then
        v_include_revoked := coalesce((v_payload ->> 'include_revoked')::boolean, false);
        select coalesce(jsonb_agg(jsonb_build_object('id', d.id, 'label', d.label, 'role', d.role, 'user_agent', d.user_agent,
                    'created_at_ms', d.created_at_ms, 'last_seen_at_ms', d.last_seen_at_ms, 'revoked_at_ms', d.revoked_at_ms)
                order by d.created_at_ms desc, d.id desc), '[]'::jsonb) into v_list
          from (
              select *
                from spawn_device_tokens
               where v_include_revoked or revoked_at_ms is null order by created_at_ms desc, id desc limit 200) d;
        return jsonb_build_object('devices', v_list);
    end if;
    v_id := nullif(btrim(coalesce(v_payload ->> 'id', '')), '');
    if v_id is null or v_id !~ '^dev_[0-9a-f]{16}$' then
        raise exception 'invalid device id' using errcode = '22023';
    end if;
    if p_op in ('create', 'touch_ua') then
        v_ua := nullif(left(btrim(regexp_replace(coalesce(v_payload ->> 'user_agent', ''), '[\x00-\x1f\x7f]', ' ', 'g')), 256),
            '');
    end if;
    if p_op in ('create', 'rename') then
        v_label := btrim(coalesce(v_payload ->> 'label', ''));
        if char_length(v_label) < 1 or char_length(v_label) > 80 or v_label ~ '[\x00-\x1f\x7f]' then
            raise exception 'device label must be 1..=80 characters without control characters' using errcode = '22023';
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
        insert into spawn_device_tokens (id, label, role, token_hash, user_agent, created_at_ms, last_seen_at_ms, revoked_at_ms
        ) values (v_id, v_label, v_role, v_hash, v_ua, v_now, v_now, null)
        returning * into v_row;
    elsif p_op = 'touch_ua' then
        update spawn_device_tokens set user_agent = coalesce(v_ua, user_agent), last_seen_at_ms = v_now
         where id = v_id and revoked_at_ms is null
        returning * into v_row;
        if not found then
            raise exception 'active device % not found', quote_literal(v_id) using errcode = 'P0002';
        end if;
    elsif p_op = 'rename' then
        update spawn_device_tokens set label = v_label
         where id = v_id and revoked_at_ms is null
        returning * into v_row;
        if not found then
            raise exception 'active device % not found', quote_literal(v_id) using errcode = 'P0002';
        end if;
    elsif p_op = 'revoke' then
        update spawn_device_tokens set revoked_at_ms = coalesce(revoked_at_ms, v_now)
         where id = v_id
        returning * into v_row;
        if not found then
            raise exception 'device % not found', quote_literal(v_id) using errcode = 'P0002';
        end if;
    end if;
    return jsonb_build_object('device', jsonb_build_object('id', v_row.id, 'label', v_row.label, 'role', v_row.role,
            'user_agent', v_row.user_agent, 'created_at_ms', v_row.created_at_ms, 'last_seen_at_ms', v_row.last_seen_at_ms,
            'revoked_at_ms', v_row.revoked_at_ms));
end $$;
