-- Systemic auto-GC (`GC-1`, issue #263).
create or replace function spawn_gc_sweep(p_policy jsonb default '{}'::jsonb) returns jsonb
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
        raise exception '% may not run spawn_gc_sweep', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    if p_policy is null or jsonb_typeof(p_policy) is distinct from 'object' then
        raise exception 'gc policy must be a JSON object' using errcode = '22023';
    end if;
    for v_key in select k from jsonb_object_keys(p_policy) k loop
        if v_key not in ('apply', 'queue_retention_ms', 'jobs_retention_ms', 'max_row_deletes') then
            raise exception 'unknown gc policy key %', quote_literal(v_key) using errcode = '22023';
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
            raise exception 'queue_retention_ms must be an integer between 3600000 and 31536000000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'queue_retention_ms')::numeric;
        if v_num < 3600000 or v_num > 31536000000 then
            raise exception 'queue_retention_ms out of bounds (3600000..=31536000000)' using errcode = '22023';
        end if;
        v_queue_retention_ms := v_num::bigint;
    end if;
    if p_policy ? 'jobs_retention_ms' then
        if jsonb_typeof(p_policy -> 'jobs_retention_ms') is distinct from 'number'
           or coalesce(p_policy ->> 'jobs_retention_ms', '') !~ '^[0-9]+$' then
            raise exception 'jobs_retention_ms must be an integer between 3600000 and 31536000000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'jobs_retention_ms')::numeric;
        if v_num < 3600000 or v_num > 31536000000 then
            raise exception 'jobs_retention_ms out of bounds (3600000..=31536000000)' using errcode = '22023';
        end if;
        v_jobs_retention_ms := v_num::bigint;
    end if;
    if p_policy ? 'max_row_deletes' then
        if jsonb_typeof(p_policy -> 'max_row_deletes') is distinct from 'number'
           or coalesce(p_policy ->> 'max_row_deletes', '') !~ '^[0-9]+$' then
            raise exception 'max_row_deletes must be an integer between 1 and 100000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'max_row_deletes')::numeric;
        if v_num < 1 or v_num > 100000 then
            raise exception 'max_row_deletes out of bounds (1..=100000)' using errcode = '22023';
        end if;
        v_max_row_deletes := v_num::integer;
    end if;
    v_now := spawn_now_ms();
    v_db_oid := (select oid from pg_database where datname = current_database());
    if v_apply then
        -- Global L2 lock strictly precedes any L3 session locks below and prevents concurrent sweeps from interleaving multi-session L3.
        perform pg_advisory_xact_lock(1399957402, 0);
        -- Step A: clean stale Bridge shards (preserving spawn_register_bridge_shard row order).
        perform 1 from spawn_shard_topology t where t.singleton for update;
        delete from spawn_bridge_shards s
         where not exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                and l.granted and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key);
        get diagnostics v_stale_shards = row_count;
        select count(*)::integer into v_active_bridges
          from spawn_bridge_shards s
         where exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                and l.granted and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key);
        -- Step E.
        v_node_sweep := spawn_node_sweep();
        -- Step C: reclaim expired delivering leases deterministically per session L3 lock before Step D's SKIP LOCKED deletes so L3.
        for v_q in
            select q.id, q.session_id
              from spawn_agent_queue q
             where q.status = 'delivering' and coalesce(q.claimed_at_ms, q.updated_at_ms) + q.lease_ms <= v_now
             order by hashtext(q.session_id), q.session_id, q.id limit v_max_row_deletes
        loop
            if v_last_session is distinct from v_q.session_id then
                perform pg_advisory_xact_lock(1399957401, hashtext(v_q.session_id));
                v_last_session := v_q.session_id;
            end if;
            v_step_rows := spawn_agent_queue_expire_leases(null, v_q.id, v_now);
            v_expired_queue_leases := v_expired_queue_leases + v_step_rows;
        end loop;
        -- Step D: bounded pruning of terminal operational tables only.
        with doomed_q as (
            select q.id
              from spawn_agent_queue q
             where q.status in ('delivered', 'cancelled', 'failed') and q.updated_at_ms < v_now - v_queue_retention_ms
             order by q.updated_at_ms, q.id limit v_max_row_deletes
               for update skip locked)
        delete from spawn_agent_queue q using doomed_q d
         where q.id = d.id;
        get diagnostics v_deleted_queue_rows = row_count;
        with doomed_j as (
            select j.job_id
              from spawn_remote_jobs j
             where j.state in ('completed', 'fallback_local', 'dead_letter', 'cancelled')
               and coalesce(j.finished_at_ms, j.enqueued_at_ms) < v_now - v_jobs_retention_ms
               -- An agent job completed and not yet judged waits for collection.
               and not (j.kind = 'agent' and j.state = 'completed' and j.result ->> 'lease_epoch' = j.lease_epoch::text)
               and not spawn_remote_job_dead_unalerted(j.job_id, j.kind, j.state, j.task_id)
               and not (j.task_id is not null and exists (select 1 from mission_tasks t where t.id = j.task_id and t.state not in ('landed', 'cancelled')) and exists (select 1 from spawn_remote_checkpoints c where c.job_id = j.job_id))
             order by coalesce(j.finished_at_ms, j.enqueued_at_ms), j.job_id limit v_max_row_deletes
               for update skip locked),
        deleted_j as (delete from spawn_remote_jobs j using doomed_j d where j.job_id = d.job_id returning j.job_id),
        deleted_r as (delete from spawn_refs r using deleted_j d where r.kind = 'wip' and r.name = 'remote-ckpt/' || d.job_id returning r.project, r.name, r.kind, r.snapshot),
        logged_r as (insert into spawn_ref_log (project, name, kind, old_snapshot, new_snapshot, reason, at_ms) select project, name, kind, snapshot, snapshot, 'gc.remote_ckpt_pruned', v_now from deleted_r)
        select count(*)::integer into v_deleted_remote_jobs from deleted_j;
        -- Single audit record in control log.
        v_audit_event_id := spawn_host_record(jsonb_build_object('type', 'host.gc', 'dry_run', false,
            'active_bridges', v_active_bridges, 'stale_shards', v_stale_shards, 'expired_queue_leases', v_expired_queue_leases,
            'deleted_queue_rows', v_deleted_queue_rows, 'deleted_remote_jobs', v_deleted_remote_jobs, 'node_sweep', v_node_sweep
        ));
    else
        select count(*)::integer into v_stale_shards
          from spawn_bridge_shards s
         where not exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                and l.granted and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key);
        select count(*)::integer into v_active_bridges
          from spawn_bridge_shards s
         where exists (
             select 1
               from pg_locks l
              where l.database = v_db_oid and l.locktype = 'advisory' and l.classid = 1399957338::oid and l.objsubid = 2
                and l.granted and (l.objid::bigint - case when l.objid::bigint >= 2147483648
                                            then 4294967296 else 0 end)::integer = s.lock_key);
        select count(*)::integer into v_expired_queue_leases
          from (
              select 1
                from spawn_agent_queue q
               where q.status = 'delivering' and coalesce(q.claimed_at_ms, q.updated_at_ms) + q.lease_ms <= v_now
               order by q.session_id, q.id limit v_max_row_deletes) cand;
        select count(*)::integer into v_deleted_queue_rows
          from (
              select 1
                from spawn_agent_queue q
               where q.status in ('delivered', 'cancelled', 'failed') and q.updated_at_ms < v_now - v_queue_retention_ms
               order by q.updated_at_ms, q.id limit v_max_row_deletes) cand;
        select count(*)::integer into v_deleted_remote_jobs
          from (
              select 1
                from spawn_remote_jobs j
               where j.state in ('completed', 'fallback_local', 'dead_letter', 'cancelled')
                 and coalesce(j.finished_at_ms, j.enqueued_at_ms) < v_now - v_jobs_retention_ms
                 and not (j.kind = 'agent' and j.state = 'completed' and j.result ->> 'lease_epoch' = j.lease_epoch::text)
                 and not spawn_remote_job_dead_unalerted(j.job_id, j.kind, j.state, j.task_id)
                 and not (j.task_id is not null and exists (select 1 from mission_tasks t where t.id = j.task_id and t.state not in ('landed', 'cancelled')) and exists (select 1 from spawn_remote_checkpoints c where c.job_id = j.job_id))
               order by coalesce(j.finished_at_ms, j.enqueued_at_ms), j.job_id limit v_max_row_deletes) cand;
    end if;
    return jsonb_build_object('dry_run', not v_apply, 'active_bridges', v_active_bridges, 'stale_shards', v_stale_shards,
        'expired_queue_leases', v_expired_queue_leases, 'deleted_queue_rows', v_deleted_queue_rows,
        'deleted_remote_jobs', v_deleted_remote_jobs, 'node_sweep', v_node_sweep, 'audit_event_id', v_audit_event_id);
end
$$;
