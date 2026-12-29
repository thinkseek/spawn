-- Verifiable workspace checkpoint history and human fork/rollback/handoff
-- actions (#736). Installed immediately after `schema.sql`.

-- Owner-only ordered list of all confirmed checkpoints for `p_job_id`
-- (newest first) so recovery and restore drills can verify integrity and fall
-- back to the previous valid checkpoint when the latest is damaged.
create or replace function spawn_remote_job_checkpoints(p_job_id text)
returns jsonb language plpgsql security definer as $$
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception 'only the owner reads remote job checkpoints; % may not', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    return coalesce(
        (
            select jsonb_agg(to_jsonb(c) order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc)
              from spawn_remote_checkpoints c
             where c.job_id = p_job_id
        ),
        '[]'::jsonb
    );
end $$;

-- Human / owner idempotent non-destructive checkpoint action (`fork`,
-- `rollback`, or `handoff`) anchored strictly to a confirmed checkpoint of
-- `p_task_id`. Never overwrites existing branches or newer commits.
create or replace function spawn_human_task_checkpoint_action(
    p_task_id bigint,
    p_action jsonb
) returns jsonb language plpgsql security definer as $$
declare
    v_now bigint := spawn_now_ms();
    v_kind text;
    v_job_id text;
    v_turn_seq bigint;
    v_lease_epoch bigint;
    v_idem text;
    v_branch text;
    v_new_job_id text;
    v_target_node_id text;
    v_target_engine text;
    v_target_model text;
    v_event_key text;
    v_existing jsonb;
    v_task mission_tasks%rowtype;
    v_job record;
    v_ckpt record;
    v_snap spawn_snapshots%rowtype;
    v_ref_seq bigint;
    v_skipped_non_live bigint := 0;
    v_fallback_used boolean := false;
    v_skipped_damaged bigint := 0;
    v_inputs jsonb;
    v_rec_spec jsonb;
    v_rec_res jsonb;
    v_result jsonb;
begin
    if spawn_principal() is distinct from 'human'
       and spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not execute checkpoint actions', session_user
            using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    perform pg_advisory_xact_lock(1399957360);

    if p_task_id is null or p_task_id <= 0
       or p_action is null
       or jsonb_typeof(p_action) is distinct from 'object' then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;

    v_kind := p_action ->> 'action';
    v_job_id := p_action ->> 'job_id';
    v_idem := coalesce(nullif(trim(p_action ->> 'idempotency_key'), ''), '');
    if v_kind not in ('fork', 'rollback', 'handoff')
       or coalesce(v_job_id, '') = ''
       or v_idem = ''
       or length(v_idem) > 128 then
        return jsonb_build_object('ok', false, 'error', 'bad_request');
    end if;

    if p_action ? 'turn_seq' and (p_action ->> 'turn_seq') ~ '^[1-9][0-9]*$' then
        v_turn_seq := (p_action ->> 'turn_seq')::bigint;
    end if;
    if p_action ? 'lease_epoch' and (p_action ->> 'lease_epoch') ~ '^[1-9][0-9]*$' then
        v_lease_epoch := (p_action ->> 'lease_epoch')::bigint;
    end if;

    -- Idempotency replay lookup before taking mutations.
    v_event_key := 'checkpoint_action:' || p_task_id::text || ':' || v_idem;
    select e.kind -> 'detail' -> 'record' -> 'result' into v_existing
      from spawn_events e
     where e.session_id = 'session_control'
       and e.event_name = 'node.recorded'
       and e.source_event_id = v_event_key
     order by e.id desc
     limit 1;
    if found and v_existing is not null then
        return v_existing || jsonb_build_object('dedup', true);
    end if;

    select t.* into v_task from mission_tasks t where t.id = p_task_id;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'unknown_task');
    end if;

    select j.* into v_job
      from spawn_remote_jobs j
     where j.job_id = v_job_id
       and j.task_id = p_task_id;
    if not found then
        return jsonb_build_object('ok', false, 'error', 'unknown_job');
    end if;

    if v_turn_seq is null then
        select c.* into v_ckpt
          from spawn_remote_checkpoints c
          join spawn_snapshots s on s.id = c.snapshot_digest and s.state = 'live'
         where c.job_id = v_job_id
           and (v_lease_epoch is null or c.lease_epoch = v_lease_epoch)
         order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc
         limit 1;
        if not found then
            if exists (select 1 from spawn_remote_checkpoints c where c.job_id = v_job_id) then
                return jsonb_build_object('ok', false, 'error', 'snapshot_not_live');
            end if;
            return jsonb_build_object('ok', false, 'error', 'no_checkpoint');
        end if;
        select count(*) into v_skipped_non_live
          from spawn_remote_checkpoints c
          left join spawn_snapshots s on s.id = c.snapshot_digest
         where c.job_id = v_job_id
           and (v_lease_epoch is null or c.lease_epoch = v_lease_epoch)
           and (s.id is null or s.state <> 'live')
           and (c.recorded_at_ms, c.lease_epoch, c.turn_seq)
               > (v_ckpt.recorded_at_ms, v_ckpt.lease_epoch, v_ckpt.turn_seq);
    else
        select c.* into v_ckpt
          from spawn_remote_checkpoints c
         where c.job_id = v_job_id
           and c.turn_seq = v_turn_seq
           and (v_lease_epoch is null or c.lease_epoch = v_lease_epoch)
         order by c.recorded_at_ms desc, c.lease_epoch desc, c.turn_seq desc
         limit 1;
        if not found then
            return jsonb_build_object('ok', false, 'error', 'no_checkpoint');
        end if;
    end if;

    select s.* into v_snap
      from spawn_snapshots s
     where s.id = v_ckpt.snapshot_digest
       and s.state = 'live';
    if not found then
        return jsonb_build_object('ok', false, 'error', 'snapshot_not_live');
    end if;

    -- Fail closed before any branch or recovery mutation when an approved
    -- handoff, at top level or under recovery_spec, is bound to a different
    -- snapshot than this checkpoint.
    if v_kind = 'handoff' then
        if p_action ? 'handoff'
           and (p_action #>> '{handoff,progress,snapshot_digest}') is distinct from v_ckpt.snapshot_digest then
            raise exception 'handoff progress.snapshot_digest % does not match confirmed checkpoint snapshot_digest %',
                coalesce(p_action #>> '{handoff,progress,snapshot_digest}', '<missing>'),
                v_ckpt.snapshot_digest
                using errcode = '22023';
        end if;
        if jsonb_typeof(p_action -> 'recovery_spec') = 'object'
           and (p_action -> 'recovery_spec') ? 'handoff'
           and (p_action #>> '{recovery_spec,handoff,progress,snapshot_digest}') is distinct from v_ckpt.snapshot_digest then
            raise exception 'recovery_spec.handoff progress.snapshot_digest % does not match confirmed checkpoint snapshot_digest %',
                coalesce(p_action #>> '{recovery_spec,handoff,progress,snapshot_digest}', '<missing>'),
                v_ckpt.snapshot_digest
                using errcode = '22023';
        end if;
    end if;

    if p_action ? 'skipped_damaged_count'
       and (p_action ->> 'skipped_damaged_count') ~ '^[0-9]+$' then
        v_skipped_damaged := (p_action ->> 'skipped_damaged_count')::bigint;
    end if;
    v_skipped_damaged := v_skipped_damaged + v_skipped_non_live;
    v_fallback_used := (v_skipped_damaged > 0)
        or coalesce((p_action ->> 'fallback_used')::boolean, false);
    v_target_node_id := nullif(trim(p_action ->> 'target_node_id'), '');
    v_target_engine := nullif(trim(p_action ->> 'target_engine'), '');
    v_target_model := nullif(trim(p_action ->> 'target_model'), '');

    if v_kind = 'handoff' and spawn_mission_caller() = 'owner' then
        v_new_job_id := coalesce(
            nullif(trim(p_action ->> 'new_job_id'), ''),
            'ho' || substr(md5(v_job_id || ':' || v_idem), 1, 14)
        );
        v_inputs := coalesce(v_job.spec -> 'inputs', '{}'::jsonb)
            || coalesce(p_action -> 'recovery_spec' -> 'inputs', '{}'::jsonb);
        if v_target_engine is not null then
            v_inputs := v_inputs || jsonb_build_object('engine', v_target_engine);
        end if;
        if v_target_model is not null then
            v_inputs := v_inputs || jsonb_build_object('model', v_target_model);
        end if;
        v_rec_spec := coalesce(p_action -> 'recovery_spec', '{}'::jsonb)
            || jsonb_build_object(
                'inputs', v_inputs,
                'checkpoint_turn_seq', v_ckpt.turn_seq,
                'checkpoint_lease_epoch', v_ckpt.lease_epoch
            );
        if p_action ? 'handoff' then
            v_rec_spec := v_rec_spec || jsonb_build_object('handoff', p_action -> 'handoff');
        end if;
        v_rec_res := spawn_remote_job_recover(v_job_id, v_new_job_id, v_target_node_id, v_rec_spec);
        if coalesce((v_rec_res ->> 'ok')::boolean, false) is not true then
            return v_rec_res;
        end if;
        v_result := v_rec_res || jsonb_build_object(
            'action', 'handoff',
            'task_id', p_task_id,
            'fallback_used', v_fallback_used,
            'skipped_damaged_count', v_skipped_damaged
        );
    else
        -- Non-destructive branch creation shared across `fork`, `rollback`,
        -- and human-initiated `handoff` (never overwrites existing branches or
        -- newer commits).
        v_branch := coalesce(
            nullif(trim(p_action ->> 'branch'), ''),
            v_kind || '/task-' || p_task_id::text || '-t' || v_ckpt.turn_seq::text || '-' || substr(md5(v_idem), 1, 8)
        );
        if length(v_branch) > 128 or v_branch !~ '^[A-Za-z0-9._/-]+$' or v_branch = 'main' then
            return jsonb_build_object('ok', false, 'error', 'invalid_branch');
        end if;
        if exists (select 1 from spawn_refs r where r.project = v_snap.project and r.name = v_branch) then
            return jsonb_build_object('ok', false, 'error', 'branch_exists');
        end if;
        insert into spawn_refs (project, name, kind, snapshot, updated_at_ms)
        values (v_snap.project, v_branch, 'branch', v_snap.id, v_now);
        insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms)
        values (v_snap.project, v_branch, 'branch', null, v_snap.id, 'checkpoint.' || v_kind, v_now)
        returning seq into v_ref_seq;

        v_result := jsonb_build_object(
            'ok', true,
            'dedup', false,
            'action', v_kind,
            'task_id', p_task_id,
            'job_id', v_job_id,
            'branch', v_branch,
            'project', v_snap.project,
            'snapshot_digest', v_ckpt.snapshot_digest,
            'tree_digest', v_ckpt.tree_digest,
            'turn_seq', v_ckpt.turn_seq,
            'lease_epoch', v_ckpt.lease_epoch,
            'ref_seq', v_ref_seq,
            'fallback_used', v_fallback_used,
            'skipped_damaged_count', v_skipped_damaged
        );
        if v_kind = 'rollback' then
            v_result := v_result || jsonb_build_object('preserved_existing_commits', true);
        end if;
        if v_kind = 'handoff' then
            if v_target_engine is not null then
                v_result := v_result || jsonb_build_object('target_engine', v_target_engine);
            end if;
            if v_target_model is not null then
                v_result := v_result || jsonb_build_object('target_model', v_target_model);
            end if;
            if v_target_node_id is not null then
                v_result := v_result || jsonb_build_object('target_node_id', v_target_node_id);
            end if;
        end if;
    end if;

    perform spawn_node_event(
        'control',
        'checkpoint.action',
        jsonb_build_object(
            'task_id', p_task_id,
            'action', v_kind,
            'job_id', v_job_id,
            'turn_seq', v_ckpt.turn_seq,
            'snapshot_digest', v_ckpt.snapshot_digest,
            'result', v_result
        ) || case when v_kind = 'handoff' and p_action ? 'handoff'
                  then jsonb_build_object('handoff', p_action -> 'handoff')
                  else '{}'::jsonb end,
        v_event_key
    );

    return v_result;
end $$;

do $$
declare
    v_login text;
begin
    execute format(
        'alter function spawn_remote_job_checkpoints(text) set search_path = %I, pg_temp',
        current_schema()
    );
    execute format(
        'alter function spawn_human_task_checkpoint_action(bigint, jsonb) set search_path = %I, pg_temp',
        current_schema()
    );
    execute 'revoke all on function spawn_remote_job_checkpoints(text) from public';
    execute 'revoke all on function spawn_human_task_checkpoint_action(bigint, jsonb) from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on function spawn_remote_job_checkpoints(text) from %I',
                       spawn_login_role(v_login));
        execute format('revoke all on function spawn_human_task_checkpoint_action(bigint, jsonb) from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format('grant execute on function spawn_human_task_checkpoint_action(bigint, jsonb) to %I',
                   spawn_login_role('spawn_human'));
end
$$;
