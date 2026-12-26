-- #620: the owner's triage of Home's attention items (`/api/home` `action_required` keys),
-- server-authoritative so every page and every caller sees the same state.
-- The table lives with the function that depends on its `%rowtype`, so the part
-- applies in any order the sql/ files are concatenated (alphabetical glob order
-- puts this file before follow_ups.sql).
create table if not exists spawn_attention_triage (
    target   text   primary key check (length(target) between 1 and 512),
    state    text   not null check (state in ('settled', 'snoozed')),
    at_ms    bigint not null,
    until_ms bigint,
    check ((state = 'snoozed') = (until_ms is not null)));
revoke all on spawn_attention_triage from public;

-- Apply one batch of `[{target, to: {kind: active|settled|snoozed, for_ms}}]`
-- in one transaction and answer `{now_ms, undo}`: `undo` the batch that puts
-- every target back as it was (a snooze by what was left of it), so an undo
-- is the same call again and as idempotent as any other.
create or replace function spawn_human_attention_triage(p_set jsonb)
returns jsonb
language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_entry jsonb;
    v_target text;
    v_kind text;
    v_for bigint;
    v_old spawn_attention_triage%rowtype;
    v_undo jsonb := '[]'::jsonb;
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not triage attention items', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    if jsonb_typeof(p_set) is distinct from 'array' then
        raise exception 'a triage is an array of {target, to}' using errcode = '22023';
    end if;
    for v_entry in select value from jsonb_array_elements(p_set) loop
        v_target := v_entry ->> 'target';
        v_kind := v_entry -> 'to' ->> 'kind';
        if coalesce(length(v_target), 0) not between 1 and 512
           or v_kind is null or v_kind not in ('active', 'settled', 'snoozed') then
            raise exception 'bad triage entry %', v_entry using errcode = '22023';
        end if;
        select * into v_old from spawn_attention_triage where target = v_target for update;
        v_undo := v_undo || jsonb_build_object('target', v_target, 'to',
            case
                when v_old.state = 'settled' then jsonb_build_object('kind', 'settled')
                when v_old.state = 'snoozed' and v_old.until_ms > v_now then
                    jsonb_build_object('kind', 'snoozed', 'for_ms', v_old.until_ms - v_now)
                else jsonb_build_object('kind', 'active')
            end);
        if v_kind = 'active' then
            delete from spawn_attention_triage where target = v_target;
        else
            v_for := case when v_kind = 'snoozed' then (v_entry -> 'to' ->> 'for_ms')::bigint end;
            if v_kind = 'snoozed' and (v_for is null or v_for not between 1 and 2592000000) then
                raise exception 'a snooze lasts 1 ms to 30 days, not %', v_entry -> 'to' -> 'for_ms'
                    using errcode = '22023';
            end if;
            insert into spawn_attention_triage (target, state, at_ms, until_ms)
            values (v_target, v_kind, v_now, v_now + v_for)
            on conflict (target) do update
               set state = excluded.state, at_ms = excluded.at_ms, until_ms = excluded.until_ms;
        end if;
    end loop;
    return jsonb_build_object('now_ms', v_now, 'undo', v_undo);
end $$;

do $$
declare
    v_login text;
begin
    execute format(
        'alter function spawn_human_attention_triage(jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke all on function spawn_human_attention_triage(jsonb) from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on function spawn_human_attention_triage(jsonb) from %I',
                       spawn_login_role(v_login));
        execute format('revoke all on table spawn_attention_triage from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format('grant execute on function spawn_human_attention_triage(jsonb) to %I',
                   spawn_login_role('spawn_human'));
    execute format('grant select on table spawn_attention_triage to %I',
                   spawn_login_role('spawn_reader'));
end
$$;
