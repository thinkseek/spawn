-- Server-authoritative ops alert resolution (`POST /api/alerts/resolve` and `spawn alert resolve`).
-- Transitions open `spawn_alerts` rows (and any older open duplicates sharing the same kind+subject
-- that `/api/home` collapsed behind them) to `state = 'cleared'` through canonical `alert.cleared`
-- control records, callable by `spawn_human`, `spawn_supervisor`, and the schema owner.
create or replace function spawn_alert_resolve(p_keys jsonb, p_note text default null)
returns jsonb
language plpgsql security definer as $$
declare
    v_actor text := coalesce(
        spawn_mission_caller(),
        case when spawn_principal() = 'human' then 'human' end
    );
    v_note text := nullif(btrim(coalesce(p_note, '')), '');
    v_elem jsonb;
    v_key text;
    v_seen text[] := array[]::text[];
    v_row spawn_alerts%rowtype;
    v_open spawn_alerts%rowtype;
    v_cleared text[] := array[]::text[];
    v_already text[] := array[]::text[];
    v_not_found text[] := array[]::text[];
begin
    if v_actor is null then
        raise exception '% may not resolve alerts', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957402, 0);
    if jsonb_typeof(p_keys) is distinct from 'array'
       or jsonb_array_length(p_keys) not between 1 and 50 then
        raise exception 'alert resolve takes 1 to 50 keys' using errcode = '22023';
    end if;
    if v_note is not null and length(v_note) > 500 then
        raise exception 'alert resolve note exceeds 500 characters' using errcode = '22023';
    end if;
    for v_elem in select value from jsonb_array_elements(p_keys) loop
        if jsonb_typeof(v_elem) is distinct from 'string' then
            raise exception 'bad alert key %', v_elem using errcode = '22023';
        end if;
        v_key := v_elem #>> '{}';
        if coalesce(length(btrim(v_key)), 0) not between 1 and 512 then
            raise exception 'bad alert key %', v_elem using errcode = '22023';
        end if;
        if v_key = any(v_seen) then
            continue;
        end if;
        v_seen := array_append(v_seen, v_key);
        select * into v_row from spawn_alerts where key = v_key;
        if not found then
            v_not_found := array_append(v_not_found, v_key);
        elsif v_row.notice or v_row.state <> 'open' then
            if not (v_key = any(v_cleared)) then
                v_already := array_append(v_already, v_key);
            end if;
        else
            for v_open in
                select * from spawn_alerts
                 where state = 'open'
                   and not notice
                   and (
                       key = v_row.key
                       or (kind = v_row.kind
                           and subject = v_row.subject
                           and fired_at_ms <= v_row.fired_at_ms)
                   )
                 order by fired_at_ms, key
            loop
                if not (v_open.key = any(v_cleared)) then
                    perform spawn_control_record(jsonb_build_object(
                        'type', 'alert.cleared',
                        'key', v_open.key,
                        'kind', v_open.kind,
                        'subject', v_open.subject,
                        'evidence', jsonb_build_object(
                            'source', 'alert_resolve',
                            'resolved_by', v_actor
                        ) || case when v_note is not null
                                  then jsonb_build_object('note', v_note)
                                  else '{}'::jsonb end
                    ));
                    v_cleared := array_append(v_cleared, v_open.key);
                end if;
            end loop;
        end if;
    end loop;
    return jsonb_build_object(
        'cleared', to_jsonb(v_cleared),
        'already_cleared', to_jsonb(v_already),
        'not_found', to_jsonb(v_not_found)
    );
end $$;

do $$
declare
    v_login text;
begin
    execute format(
        'alter function spawn_alert_resolve(jsonb, text) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke all on function spawn_alert_resolve(jsonb, text) from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on function spawn_alert_resolve(jsonb, text) from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format('grant execute on function spawn_alert_resolve(jsonb, text) to %I',
                   spawn_login_role('spawn_human'));
    execute format('grant execute on function spawn_alert_resolve(jsonb, text) to %I',
                   spawn_login_role('spawn_supervisor'));
end
$$;
