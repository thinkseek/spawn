-- `search_path` pinning and least-privilege grants across `schema.sql`.
-- The four per-database logins (with salt comments, CONNECT and USAGE) are
-- provisioned in `schema.sql` right after `spawn_login_role()` so that every
-- subsystem part below can grant to them regardless of apply order.
do $$
declare
    v_base text;
    v_tbl  text;
    v_fn   text;
    v_logins text[] := array['spawn_supervisor', 'spawn_reader', 'spawn_human', 'spawn_node_gateway'];
    v_reader text := spawn_login_role('spawn_reader');
    v_sup    text := spawn_login_role('spawn_supervisor');
    v_human  text := spawn_login_role('spawn_human');
    v_gw     text := spawn_login_role('spawn_node_gateway');
begin
    -- 1. Pin search_path on public-callable gateway functions (public keeps EXECUTE).
    foreach v_fn in array array['spawn_gateway_insert()', 'spawn_gateway_submit(text, text, text, jsonb)'] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_fn, current_schema());
    end loop;

    -- 2. Pin search_path and revoke PUBLIC execute on all restricted/definer/private functions.
    foreach v_fn in array array[
        'spawn_lock_migrate_shared()', 'spawn_claim_core(text, bigint, integer, integer, integer)',
        'spawn_claim_shard(text, bigint, integer, integer, integer)',
        'spawn_append(text, text, text, text, text, jsonb)', 'spawn_append_trusted(text, text, text, text, text, jsonb)',
        'spawn_commit_map_load(jsonb)', 'spawn_watched(text, text)', 'spawn_task_may_reassign(bigint)',
        'spawn_task_may_continue(text, text, boolean, text)', 'spawn_task_may_move(bigint, text)',
        'spawn_task_record_cancelled(bigint[])', 'spawn_task_cancel_by()',
        'spawn_human_input(text, text, text)', 'spawn_human_key(text, text, text)',
        'spawn_human_master_message(text, text, text)', 'spawn_human_task(text, text, text, text)',
        'spawn_human_resume(bigint, bigint, text)', 'spawn_human_pause(bigint, text, text)',
        'spawn_agent_queue_expire_leases(text, bigint, bigint)', 'spawn_agent_queue_item_json(spawn_agent_queue)',
        'spawn_human_agent_queue(text, text, jsonb)', 'spawn_human_agent_events_ingest(text, jsonb)',
        'spawn_prune_alert_notices(boolean, bigint, integer, integer)',
        'spawn_gc_sweep(jsonb)', 'spawn_verify_device_token(text)', 'spawn_human_device_tokens(text, jsonb)',
        'spawn_follow_up_set(text, text, bigint, text)', 'spawn_follow_up_cancel(bigint)',
        'spawn_follow_up_told(bigint, bigint)', 'spawn_prov_canonical(bigint)',
        'spawn_prov_record_change(jsonb, jsonb, jsonb)',
        'spawn_snapshot_record(text, text, text, text[], text, bigint)',
        'spawn_ref_cas(text, text, text, text, text, text)', 'spawn_task_landing_bound(text, bigint)',
        'spawn_ref_land_main(text, text, text, text, bigint, text)', 'spawn_ref_retire_project(text, text)',
        'spawn_snapshot_mark_collected(text[])',
        'spawn_notify_child(bigint,text)', 'spawn_child_finished()', 'spawn_node_event(text, text, jsonb, text)',
        'spawn_node_events(jsonb)', 'spawn_node_fence(text, text, text[], text[], text[], text, boolean)',
        'spawn_node_strand_attended(text)', 'spawn_node_gw_err(text, bigint, text)',
        'spawn_node_gw_auth_boot(text, text, bigint, boolean, boolean, boolean)',
        'spawn_node_tc_healthy(jsonb, text, text)', 'spawn_node_gw_runtime(text, text, jsonb)',
        'spawn_node_gw_enroll(bytea, bytea, text, text, jsonb)', 'spawn_node_gw_beat(text, text, bigint, jsonb)',
        'spawn_node_gw_spec(text, text, text, jsonb)', 'spawn_node_gw_result(text, text, bigint, jsonb)',
        'spawn_node_gw_result_preflight(text, text, bigint, text)',
        'spawn_node_gw_agent_events(text, text, text, jsonb)',
        'spawn_node_gw_cas_auth(text, text, text, bigint, boolean)',
        'spawn_node_gw_checkpoint(text, text, text, bigint, jsonb)',
        'spawn_node_gw_raw_session_segment(text, text, jsonb)',
        'spawn_node_gw_usage(text, text, jsonb, jsonb)',
        'spawn_node_set_failover_policy(bigint, bigint, bigint)', 'spawn_node_set_release(text, text, jsonb)',
        'spawn_node_clear_release()', 'spawn_node_set_gate_toolchain(text, jsonb)', 'spawn_node_clear_gate_toolchain()',
        'spawn_node_platform(jsonb)', 'spawn_build_sha_same(text, text)', 'spawn_node_sweep()',
        'spawn_node_enroll_token(text, text, bytea, bigint)', 'spawn_node_admin(text, text)',
        'spawn_remote_job_enqueue(jsonb)', 'spawn_remote_job_take_local(text, bigint)',
        'spawn_remote_job_fault(text, bigint, text, boolean, text)', 'spawn_remote_job_valid(text, bigint)',
        'spawn_node_beat_valid(jsonb)', 'spawn_node_fits(jsonb, jsonb)', 'spawn_node_avail(jsonb)',
        'spawn_node_ready(jsonb)', 'spawn_node_effective_holds(jsonb)',
        'spawn_node_place(text, jsonb, jsonb, text[], bigint, spawn_remote_jobs)',
        'spawn_node_admits(text, jsonb, spawn_remote_jobs)',
        'spawn_queue_blocker_eligible(spawn_node_state, spawn_remote_jobs)',
        'spawn_remote_agent_job_problem(jsonb)', 'spawn_node_target_ok(text)',
        'spawn_remote_job_latest_checkpoint(text)', 'spawn_remote_job_recover(text, text, text, jsonb)',
        'spawn_remote_queue_blockers()', 'spawn_node_auto_undegrade(bigint)',
        'spawn_mission_add(text, jsonb, text)', 'spawn_mission_close(bigint, text, text)',
        'spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb, text, text, text)',
        'spawn_task_review(bigint, boolean, text, integer, text, text, text)', 'spawn_task_cancel(bigint)',
        'spawn_task_abort_landing(bigint, text)', 'spawn_task_reissue(bigint, jsonb)',
        'spawn_task_restart(bigint, text)', 'spawn_task_reassign(bigint, text)',
        'spawn_task_restart_as(bigint, text, text, text)', 'spawn_task_reassign_as(bigint, text, text, text)',
        'spawn_resident_propose(text, text, text)', 'spawn_resident_retire(text)', 'spawn_resident_approve(text)',
        'spawn_task_steal(bigint, text, text, text)', 'spawn_cancel_notice_untold(text)',
        'spawn_task_delivered(bigint, bigint)',
        'spawn_task_delivered_remote(bigint, integer, text, text, jsonb, bigint, text, bigint, boolean)',
        'spawn_task_local_delivery_claimed(bigint)',
        'spawn_task_delivery_submit(bigint, text, text, text, text, jsonb, bigint)',
        'spawn_agent_remote_return_gen(text)', 'spawn_agent_handoff_gen(text)', 'spawn_task_remote_job(bigint)',
        'spawn_task_is_remote_delivery(bigint)', 'spawn_session_local_submit(text, text, text, text, jsonb)',
        'spawn_remote_job_dead_unalerted(text, text, text, bigint)',
        'spawn_task_reported_remote(bigint, text, text, text, jsonb, text)',
        'spawn_task_remote_report_refused(bigint, text, text, integer, boolean, text)', 'spawn_task_report_lock(bigint)',
        'spawn_task_remote_return_current(bigint, text, bigint)',
        'spawn_task_remote_return_reserve(bigint, text, bigint, text, text, text, bigint)',
        'spawn_task_remote_return_held(bigint, text, bigint, text, text)',
        'spawn_task_remote_return_release(bigint, text, bigint, text)',
        'spawn_task_remote_return_uncertain(bigint, text, bigint, text)',
        'spawn_task_remote_return_settled(bigint, text, bigint, text)', 'spawn_task_remote_return_reservation(bigint)',
        'spawn_task_report_record(bigint, text, text, jsonb, text, text)', 'spawn_task_reported(bigint, text)',
        'spawn_task_reported(bigint, text, text, jsonb, text)', 'spawn_task_contract(text)',
        'spawn_task_contract_as(text)',
        'spawn_decision_record(text)', 'spawn_task_drifted(jsonb)',
        'spawn_task_report_unfinished(bigint, text, jsonb, text, bigint)',
        'spawn_task_report_unfinished_recorded(bigint, text)', 'spawn_task_fork_failed(bigint, bigint, text, text)',
        'spawn_control_apply(jsonb, bigint, bigint)', 'spawn_control_record(jsonb)',
        'spawn_control_record_keyed(jsonb, text)', 'spawn_control_refold()',
        'spawn_mission_configure(bigint, text, text, jsonb, jsonb, text[])', 'spawn_mission_reconfigure(bigint, jsonb)',
        'spawn_settings_merge(jsonb, jsonb, text)', 'spawn_valid_node_labels(text[])',
        'spawn_mission_resume(bigint)', 'spawn_mission_pause(bigint, text)', 'spawn_integrator_record(jsonb)',
        'spawn_source_moved(text, text, text)', 'spawn_host_record(jsonb)', 'spawn_node_record(jsonb)',
        'spawn_alert_record(jsonb)', 'spawn_backup_record(jsonb)', 'spawn_deploy_record(jsonb)',
        'spawn_verification_record(jsonb)', 'spawn_objective_retire(jsonb)',
        'spawn_cost_usd(jsonb, bigint, bigint, bigint, bigint)', 'spawn_cost_catalog(jsonb)',
        'spawn_cost_price_lookup(jsonb, text)', 'spawn_cost_backfill_unpriced(jsonb)',
        'spawn_cost_proxy_usage_ingest(text, jsonb, jsonb)',
        'spawn_objective_assign(bigint, integer, text, text, bigint, text, integer, text, jsonb)',
        'spawn_task_stages(bigint)', 'spawn_landing_hold_body(bigint)', 'spawn_landing_hold(bigint)', 'spawn_landing_release()',
        'spawn_source_holdable(text)', 'spawn_source_hold_lock(text)', 'spawn_source_hold(text, text, integer, text)',
        'spawn_source_release(text)', 'spawn_source_push_request(text, text, text, boolean, boolean, text)',
        'spawn_source_push_hold()', 'spawn_task_reroute(bigint, text, integer, integer)',
        'spawn_task_degrade(bigint, text, text, bigint, text)', 'spawn_grading_apply(jsonb, bigint, bigint)',
        'spawn_grading_record(jsonb)', 'spawn_grading_cool(text, bigint, text)', 'spawn_grading_refold()',
        'spawn_mission_auto_resume_signals(bigint, bigint)'] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_fn, current_schema());
        execute format('revoke execute on function %s from public', v_fn);
    end loop;
    execute 'revoke execute on function spawn_commit_now(text), spawn_commit_now_rows(text) from public';

    -- 3. Strip prior per-login function grants that earlier schema shapes may have left behind.
    foreach v_fn in array array[
        'spawn_append(text, text, text, text, text, jsonb)',
        'spawn_prune_alert_notices(boolean, bigint, integer, integer)',
        'spawn_agent_queue_expire_leases(text, bigint, bigint)', 'spawn_gc_sweep(jsonb)',
        'spawn_verify_device_token(text)', 'spawn_human_device_tokens(text, jsonb)',
        'spawn_follow_up_set(text, text, bigint, text)', 'spawn_follow_up_cancel(bigint)',
        'spawn_follow_up_told(bigint, bigint)'] loop
        foreach v_base in array v_logins loop
            execute format('revoke all on function %s from %I', v_fn, spawn_login_role(v_base));
        end loop;
    end loop;

    -- 4. Exact per-login EXECUTE allowlists.
    foreach v_fn in array array[
        'spawn_human_input(text, text, text)', 'spawn_human_key(text, text, text)',
        'spawn_human_master_message(text, text, text)', 'spawn_human_task(text, text, text, text)',
        'spawn_human_resume(bigint, bigint, text)', 'spawn_human_pause(bigint, text, text)',
        'spawn_human_agent_queue(text, text, jsonb)', 'spawn_human_agent_events_ingest(text, jsonb)',
        'spawn_human_device_tokens(text, jsonb)'] loop
        execute format('grant execute on function %s to %I', v_fn, v_human);
    end loop;
    foreach v_fn in array array[
        'spawn_commit_now(text)', 'spawn_commit_now_rows(text)', 'spawn_node_latest(text, text, bigint)',
        'spawn_messages_marked_from()',
        'spawn_command_message(bigint, text, jsonb, text, boolean, bigint, bigint, bigint, bigint, bigint)',
        'spawn_watched(text, text)', 'spawn_task_may_reassign(bigint)', 'spawn_task_stages(bigint)',
        'spawn_task_remote_job(bigint)', 'spawn_task_is_remote_delivery(bigint)',
        'spawn_coord_held_digests(bigint, integer)', 'spawn_coord_valid_digests(bigint, integer, text, jsonb)',
        'spawn_coord_shared_extension(jsonb, jsonb)', 'spawn_coord_task_open(bigint)',
        'spawn_record_id(text)', 'spawn_verify_device_token(text)'] loop
        execute format('grant execute on function %s to %I', v_fn, v_reader);
    end loop;
    foreach v_fn in array array[
        'spawn_commit_now(text)', 'spawn_commit_now_rows(text)', 'spawn_mission_add(text, jsonb, text)',
        'spawn_mission_close(bigint, text, text)',
        -- BUNDLE_HEAD/HANDOFF_PAGE fold via the latest_handoffs CTE calls this
        -- open-task predicate; the supervisor's contract write folds first.
        'spawn_coord_task_open(bigint)',
        'spawn_task_assign(bigint, text, text, text, text, boolean, boolean, integer, text, jsonb, text, text, text)',
        'spawn_task_review(bigint, boolean, text, integer, text, text, text)', 'spawn_task_cancel(bigint)',
        'spawn_task_restart(bigint, text)', 'spawn_task_reassign(bigint, text)',
        'spawn_resident_propose(text, text, text)', 'spawn_resident_retire(text)', 'spawn_task_stages(bigint)',
        'spawn_objective_retire(jsonb)', 'spawn_task_reroute(bigint, text, integer, integer)',
        'spawn_task_degrade(bigint, text, text, bigint, text)', 'spawn_grading_cool(text, bigint, text)',
        'spawn_task_contract(text)', 'spawn_decision_record(text)',
        'spawn_follow_up_set(text, text, bigint, text)', 'spawn_follow_up_cancel(bigint)'] loop
        execute format('grant execute on function %s to %I', v_fn, v_sup);
    end loop;
    foreach v_fn in array array[
        'spawn_node_gw_runtime(text, text, jsonb)', 'spawn_node_gw_enroll(bytea, bytea, text, text, jsonb)',
        'spawn_node_gw_beat(text, text, bigint, jsonb)', 'spawn_node_gw_spec(text, text, text, jsonb)',
        'spawn_node_gw_result(text, text, bigint, jsonb)', 'spawn_node_gw_result_preflight(text, text, bigint, text)',
        'spawn_node_gw_agent_events(text, text, text, jsonb)',
        'spawn_node_gw_cas_auth(text, text, text, bigint, boolean)',
        'spawn_node_gw_checkpoint(text, text, text, bigint, jsonb)',
        'spawn_node_gw_raw_session_segment(text, text, jsonb)',
        'spawn_node_gw_usage(text, text, jsonb, jsonb)'] loop
        execute format('grant execute on function %s to %I', v_fn, v_gw);
    end loop;

    -- 5. Table grants & hidden-table revokes.
    revoke all on spawn_node_state, spawn_remote_jobs, spawn_remote_checkpoints,
        spawn_node_failover_policy, spawn_node_release, spawn_node_gate_toolchain from public;
    execute format('revoke all on spawn_node_state, spawn_remote_jobs, spawn_remote_checkpoints, '
                   'spawn_node_failover_policy, spawn_node_release, spawn_node_gate_toolchain, '
                   'spawn_raw_session_segments, spawn_snapshots, spawn_refs, spawn_ref_log, '
                   'spawn_node_usage_buckets from %I', v_gw);
    execute format('grant select on all tables in schema %I to %I', current_schema(), v_reader);
    foreach v_base in array v_logins loop
        execute format('revoke all on table spawn_remote_return_locks, spawn_device_tokens, '
                       'spawn_follow_ups, spawn_session_fold_snapshots from %I', spawn_login_role(v_base));
    end loop;
    -- push.sql/push_events.sql create these tables and revoke reader access
    -- themselves. They sort after this file in the Rust include order but before
    -- it in alphabetical glob order, where the bulk grant above would run after
    -- their revoke. Re-assert the deny for tables already present; absent tables
    -- are handled by their own part later (a no-op on a fresh Rust-order apply).
    foreach v_tbl in array array[
        'spawn_push_subscriptions', 'spawn_push_settings', 'spawn_push_vapid',
        'spawn_push_deliveries'] loop
        if to_regclass(format('%I.%I', current_schema(), v_tbl)) is not null then
            execute format('revoke all on table %I from %I', v_tbl, v_reader);
        end if;
    end loop;
    execute format('grant select on spawn_follow_ups to %I', v_reader);
    execute format('grant select on mission_missions, mission_residents, mission_tasks, mission_task_stage_facts, '
                   'mission_source_holds, mission_source_reds, mission_source_red_probes, '
                   'spawn_alerts, mission_retired_objectives, grading_presets, '
                   'coord_contracts, coord_chain_bundles, coord_splits, coord_leases, coord_decisions, '
                   'spawn_alert_scores, spawn_decisions, spawn_interventions, spawn_outcomes, '
                   'spawn_escalations, spawn_human_intents, spawn_commit_map, '
                   'spawn_snapshots, spawn_refs, spawn_ref_log, spawn_follow_ups, '
                   'spawn_remote_jobs, spawn_node_state to %I', v_sup);
    foreach v_base in array array['spawn_events'] loop
        execute format('grant select on %I to %I', v_base, v_sup);
    end loop;
end
$$;
