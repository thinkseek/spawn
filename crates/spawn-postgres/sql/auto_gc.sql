-- Bounded retention/rollup for historical `state = 'notice'` rows in `spawn_alerts`.
-- Open and cleared actionable alerts are never touched; the newest `source_main_synced`
-- and `source_main_advanced` row per `(kind, subject)` is kept as a durable baseline anchor.
create or replace function spawn_prune_alert_notices(
    p_apply boolean default false,
    p_retention_ms bigint default 1209600000,
    p_max_notices integer default 10000,
    p_max_deletes integer default 10000
) returns jsonb
language plpgsql security definer as $$
declare
    v_now               bigint;
    v_cutoff_ms         bigint;
    v_pruned_notices    integer := 0;
    v_remaining_notices integer := 0;
    v_preserved_anchors integer := 0;
    v_total_notices     integer := 0;
    v_pruned_by_kind    jsonb   := '{}'::jsonb;
begin
    if spawn_mission_caller() is distinct from 'owner' then
        raise exception '% may not run spawn_prune_alert_notices', session_user using errcode = '42501';
    end if;
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    if p_apply is null then
        raise exception 'p_apply must be a boolean' using errcode = '22023';
    end if;
    if p_retention_ms is null or p_retention_ms < 3600000 or p_retention_ms > 31536000000 then
        raise exception 'notice retention_ms out of bounds (3600000..=31536000000)' using errcode = '22023';
    end if;
    if p_max_notices is null or p_max_notices < 1 or p_max_notices > 100000 then
        raise exception 'max_notices out of bounds (1..=100000)' using errcode = '22023';
    end if;
    if p_max_deletes is null or p_max_deletes < 1 or p_max_deletes > 100000 then
        raise exception 'max_deletes out of bounds (1..=100000)' using errcode = '22023';
    end if;
    v_now := spawn_now_ms();
    v_cutoff_ms := v_now - p_retention_ms;
    if p_apply then
        perform pg_advisory_xact_lock(1399957402, 0);
        with anchors as (
            select distinct on (a.kind, a.subject) a.key
              from spawn_alerts a
             where a.state = 'notice' and a.notice
               and a.kind in ('source_main_synced', 'source_main_advanced')
             order by a.kind, a.subject, a.fired_at_ms desc, a.fired_event_id desc, a.key desc
        ),
        ranked as (
            select a.key, a.fired_at_ms, a.fired_event_id,
                   row_number() over (order by a.fired_at_ms desc, a.fired_event_id desc, a.key desc) as rn
              from spawn_alerts a
             where a.state = 'notice' and a.notice
               and not exists (select 1 from anchors x where x.key = a.key)
        ),
        doomed as (
            select a.key
              from spawn_alerts a
              join ranked r on r.key = a.key
             where a.state = 'notice' and a.notice
               and (r.fired_at_ms < v_cutoff_ms or r.rn > p_max_notices)
             order by a.fired_at_ms asc, a.fired_event_id asc, a.key asc
             limit p_max_deletes
               for update skip locked
        ),
        deleted as (
            delete from spawn_alerts a using doomed d
             where a.key = d.key and a.state = 'notice' and a.notice
            returning a.kind
        ),
        by_kind as (
            select kind, count(*)::integer as cnt
              from deleted
             group by kind
        )
        select coalesce((select sum(cnt)::integer from by_kind), 0),
               coalesce((select jsonb_object_agg(kind, cnt) from by_kind), '{}'::jsonb)
          into v_pruned_notices, v_pruned_by_kind;
    else
        with anchors as (
            select distinct on (a.kind, a.subject) a.key
              from spawn_alerts a
             where a.state = 'notice' and a.notice
               and a.kind in ('source_main_synced', 'source_main_advanced')
             order by a.kind, a.subject, a.fired_at_ms desc, a.fired_event_id desc, a.key desc
        ),
        ranked as (
            select a.key, a.kind, a.fired_at_ms, a.fired_event_id,
                   row_number() over (order by a.fired_at_ms desc, a.fired_event_id desc, a.key desc) as rn
              from spawn_alerts a
             where a.state = 'notice' and a.notice
               and not exists (select 1 from anchors x where x.key = a.key)
        ),
        doomed as (
            select r.kind
              from ranked r
             where r.fired_at_ms < v_cutoff_ms or r.rn > p_max_notices
             order by r.fired_at_ms asc, r.fired_event_id asc, r.key asc
             limit p_max_deletes
        ),
        by_kind as (
            select kind, count(*)::integer as cnt
              from doomed
             group by kind
        )
        select coalesce((select sum(cnt)::integer from by_kind), 0),
               coalesce((select jsonb_object_agg(kind, cnt) from by_kind), '{}'::jsonb)
          into v_pruned_notices, v_pruned_by_kind;
    end if;
    select count(*)::integer into v_total_notices
      from spawn_alerts a
     where a.state = 'notice' and a.notice;
    select count(*)::integer into v_preserved_anchors
      from (
          select distinct on (a.kind, a.subject) a.key
            from spawn_alerts a
           where a.state = 'notice' and a.notice
             and a.kind in ('source_main_synced', 'source_main_advanced')
           order by a.kind, a.subject, a.fired_at_ms desc, a.fired_event_id desc, a.key desc
      ) anc;
    v_remaining_notices := case when p_apply then v_total_notices else greatest(v_total_notices - v_pruned_notices, 0) end;
    return jsonb_build_object(
        'dry_run', not p_apply,
        'pruned_notices', v_pruned_notices,
        'remaining_notices', v_remaining_notices,
        'preserved_anchors', v_preserved_anchors,
        'cutoff_ms', v_cutoff_ms,
        'max_notices', p_max_notices,
        'max_deletes', p_max_deletes,
        'pruned_by_kind', v_pruned_by_kind
    );
end
$$;

-- Systemic auto-GC (`GC-1`, issue #263).
create or replace function spawn_gc_sweep(p_policy jsonb default '{}'::jsonb) returns jsonb
language plpgsql security definer as $$
declare
    v_apply                  boolean := false;
    v_queue_retention_ms     bigint  := 1209600000;
    v_jobs_retention_ms      bigint  := 2592000000;
    v_notice_retention_ms    bigint  := 1209600000;
    v_max_notice_rows        integer := 10000;
    v_max_row_deletes        integer := 10000;
    v_telemetry_retention_ms bigint  := 1209600000;
    v_key                    text;
    v_num                    numeric;
    v_now                    bigint;
    v_db_oid                 oid;
    v_active_bridges         integer := 0;
    v_stale_shards           integer := 0;
    v_expired_queue_leases   integer := 0;
    v_deleted_queue_rows     integer := 0;
    v_deleted_remote_jobs    integer := 0;
    v_deleted_notice_rows    integer := 0;
    v_deleted_telemetry_rows integer := 0;
    v_step_rows              integer := 0;
    v_node_sweep             jsonb   := null;
    v_notice_sweep           jsonb   := null;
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
        if v_key not in ('apply', 'queue_retention_ms', 'jobs_retention_ms', 'notice_retention_ms', 'max_notice_rows', 'max_row_deletes', 'telemetry_event_retention_ms') then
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
    if p_policy ? 'notice_retention_ms' then
        if jsonb_typeof(p_policy -> 'notice_retention_ms') is distinct from 'number'
           or coalesce(p_policy ->> 'notice_retention_ms', '') !~ '^[0-9]+$' then
            raise exception 'notice_retention_ms must be an integer between 3600000 and 31536000000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'notice_retention_ms')::numeric;
        if v_num < 3600000 or v_num > 31536000000 then
            raise exception 'notice_retention_ms out of bounds (3600000..=31536000000)' using errcode = '22023';
        end if;
        v_notice_retention_ms := v_num::bigint;
    end if;
    if p_policy ? 'max_notice_rows' then
        if jsonb_typeof(p_policy -> 'max_notice_rows') is distinct from 'number'
           or coalesce(p_policy ->> 'max_notice_rows', '') !~ '^[0-9]+$' then
            raise exception 'max_notice_rows must be an integer between 1 and 100000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'max_notice_rows')::numeric;
        if v_num < 1 or v_num > 100000 then
            raise exception 'max_notice_rows out of bounds (1..=100000)' using errcode = '22023';
        end if;
        v_max_notice_rows := v_num::integer;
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
    if p_policy ? 'telemetry_event_retention_ms' then
        if jsonb_typeof(p_policy -> 'telemetry_event_retention_ms') is distinct from 'number'
           or coalesce(p_policy ->> 'telemetry_event_retention_ms', '') !~ '^[0-9]+$' then
            raise exception 'telemetry_event_retention_ms must be 0 or an integer between 3600000 and 31536000000' using errcode = '22023';
        end if;
        v_num := (p_policy ->> 'telemetry_event_retention_ms')::numeric;
        if v_num <> 0 and (v_num < 3600000 or v_num > 31536000000) then
            raise exception 'telemetry_event_retention_ms out of bounds (0 or 3600000..=31536000000)' using errcode = '22023';
        end if;
        v_telemetry_retention_ms := v_num::bigint;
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
        v_notice_sweep := spawn_prune_alert_notices(true, v_notice_retention_ms, v_max_notice_rows, v_max_row_deletes);
        v_deleted_notice_rows := coalesce((v_notice_sweep ->> 'pruned_notices')::integer, 0);
        -- Step F: bounded pruning of old ephemeral non-control telemetry events only.
        if v_telemetry_retention_ms > 0 then
            with doomed_e as (
                select e.id
                  from spawn_events e
                 where e.session_id <> 'session_control'
                   and e.event_name in ('agent.observed', 'observation.recorded', 'screen.observed', 'tool.started', 'tool.completed')
                   and e.recorded_at_ms < v_now - v_telemetry_retention_ms
                 order by e.id
                 limit least(v_max_row_deletes, 5000))
            delete from spawn_events e using doomed_e d
             where e.id = d.id and e.session_id <> 'session_control';
            get diagnostics v_deleted_telemetry_rows = row_count;
        end if;
        -- Single audit record in control log.
        v_audit_event_id := spawn_host_record(jsonb_build_object('type', 'host.gc', 'dry_run', false,
            'active_bridges', v_active_bridges, 'stale_shards', v_stale_shards, 'expired_queue_leases', v_expired_queue_leases,
            'deleted_queue_rows', v_deleted_queue_rows, 'deleted_remote_jobs', v_deleted_remote_jobs,
            'deleted_notice_rows', v_deleted_notice_rows, 'deleted_telemetry_event_rows', v_deleted_telemetry_rows,
            'node_sweep', v_node_sweep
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
        v_notice_sweep := spawn_prune_alert_notices(false, v_notice_retention_ms, v_max_notice_rows, v_max_row_deletes);
        v_deleted_notice_rows := coalesce((v_notice_sweep ->> 'pruned_notices')::integer, 0);
        if v_telemetry_retention_ms > 0 then
            select count(*)::integer into v_deleted_telemetry_rows
              from (
                  select 1
                    from spawn_events e
                   where e.session_id <> 'session_control'
                     and e.event_name in ('agent.observed', 'observation.recorded', 'screen.observed', 'tool.started', 'tool.completed')
                     and e.recorded_at_ms < v_now - v_telemetry_retention_ms
                   order by e.id
                   limit least(v_max_row_deletes, 5000)) cand;
        end if;
    end if;
    return jsonb_build_object('dry_run', not v_apply, 'active_bridges', v_active_bridges, 'stale_shards', v_stale_shards,
        'expired_queue_leases', v_expired_queue_leases, 'deleted_queue_rows', v_deleted_queue_rows,
        'deleted_remote_jobs', v_deleted_remote_jobs, 'deleted_notice_rows', v_deleted_notice_rows,
        'deleted_telemetry_event_rows', v_deleted_telemetry_rows,
        'node_sweep', v_node_sweep, 'audit_event_id', v_audit_event_id);
end
$$;
