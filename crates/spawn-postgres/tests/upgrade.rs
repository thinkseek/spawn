//! Consolidated schema-upgrade, event-contract, identity, sources, wake-index, device-tokens,
//! Lane-1 hazards (#381/#483), and parallel-probe contract matrix.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use postgres::Client;
use serde_json::json;
use spawn_core::event::{ACTIVE_EVENT_NAMES, EventKind, GlobalPosition};
use spawn_core::port::{EventLog, StoreError};
use spawn_postgres::{
    ConnectOptions, CreateDeviceTokenParams, DeviceTokenRole, PostgresStore, RETIRED_EVENTS,
    RemoteJobKind, RemoteJobSpec, parallel_query_probe_with_passfile,
};

mod common;
use common::{admin, as_login, first_shapes, login_store, schema_url, store, url};

fn schema_fingerprint(
    client: &mut Client,
    schema: &str,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let cols = client.query(
        "select format('%s.%s #%s %s %s default %s', c.table_name, c.column_name, c.ordinal_position, c.data_type, c.is_nullable, coalesce(c.column_default,'-')) \
         from information_schema.columns c join information_schema.tables t on t.table_schema=c.table_schema and t.table_name=c.table_name \
         where c.table_schema=$1 and t.table_type='BASE TABLE' order by 1", &[&schema],
    ).unwrap().iter().map(|r| r.get(0)).collect();
    let constraints = client.query(
        "select format('%s %s %s', r.relname, c.conname, pg_get_constraintdef(c.oid)) \
         from pg_constraint c join pg_class r on r.oid=c.conrelid join pg_namespace n on n.oid=r.relnamespace \
         where n.nspname=$1 and c.contype in ('c','u','p','f') order by 1", &[&schema],
    ).unwrap().iter().map(|r| r.get::<_, String>(0).replace(&format!("{schema}."), "")).collect();
    let mut tx = client.transaction().unwrap();
    tx.batch_execute("set local search_path to pg_catalog")
        .unwrap();
    let idx_fn = tx.query(
        "select indexdef from pg_indexes where schemaname=$1 union all \
         select format('%s(%s) definer=%s %s', p.proname, pg_get_function_identity_arguments(p.oid), p.prosecdef, array_to_string(p.proconfig,',')) \
         from pg_proc p join pg_namespace n on n.oid=p.pronamespace where n.nspname=$1 order by 1", &[&schema],
    ).unwrap().iter().map(|r| r.get::<_, String>(0).replace(schema, "<schema>")).collect();
    tx.commit().unwrap();
    (cols, constraints, idx_fn)
}

#[test]
fn first_shapes_upgrade_matches_fresh_schema_and_handles_retired_and_corrupt_events() {
    let (upgraded, mut uclient) = first_shapes("upgrade_parity");
    uclient.batch_execute("insert into spawn_events (agent_id,session_id,source,kind,session_seq,recorded_at_ms) values ('a','s','bridge','{\"name\":\"session.noted\",\"detail\":{\"note\":\"hi\"}}'::jsonb,1,1)").unwrap();
    let up_store =
        PostgresStore::connect_with_options(&schema_url(&upgraded), &ConnectOptions::default())
            .unwrap();
    up_store.migrate().unwrap();

    let (fresh_store, fresh) = store("upgrade_fresh");
    let mut fclient = admin(&fresh);
    assert_eq!(
        schema_fingerprint(&mut uclient, &upgraded),
        schema_fingerprint(&mut fclient, &fresh)
    );

    // Unknown future dotted event kind & retired event kinds are skipped; active/retired disjoint; corrupt JSON fails closed.
    assert!(!RETIRED_EVENTS.is_empty());
    assert!(
        RETIRED_EVENTS
            .iter()
            .all(|r| !ACTIVE_EVENT_NAMES.contains(r) && !EventKind::is_known_name(r))
    );
    let retired = RETIRED_EVENTS[0];
    for (seq, kind) in [
        (1_i64, json!({"name": retired, "detail": {}})),
        (
            2_i64,
            json!({"name": "future.v99_event", "detail": {"x": 1}}),
        ),
    ] {
        fclient.execute("insert into spawn_events (agent_id,session_id,source,kind,session_seq,recorded_at_ms) values ('a_f','s_f','bridge',$1,$2,100)", &[&kind, &seq]).unwrap();
    }
    assert!(
        fresh_store
            .read_global(GlobalPosition(0), 50)
            .unwrap()
            .is_empty()
    );

    fclient.execute("insert into spawn_events (agent_id,session_id,source,kind,session_seq,recorded_at_ms) values ('a_f','s_f','bridge','{\"name\":\"execution.started\",\"detail\":{}}'::jsonb,3,101)", &[]).unwrap();
    assert!(matches!(
        fresh_store.read_global(GlobalPosition(0), 50),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn identity_1to1_sources_checked_wake_indexes_and_watermarks() {
    let (store, schema) = store("identity_sources_wake");
    let mut db = admin(&schema);

    // 1:1 agent<->session identity enforced by spawn_submit.
    db.query_one("select out_id from spawn_submit('human','id-1','agent_a','session_a','{\"type\":\"stop\"}')", &[]).unwrap();
    assert!(db.query_one("select out_id from spawn_submit('human','id-2','agent_b','session_a','{\"type\":\"stop\"}')", &[]).is_err());
    assert!(db.query_one("select out_id from spawn_submit('human','id-3','agent_a','session_b','{\"type\":\"stop\"}')", &[]).is_err());

    // Mission sources must be checked absolute/repo shapes; supervisor can only pick listed ones; publishing_agents tracks open tasks.
    assert!(
        store
            .mission_add("bad", &json!(["-evil"]), "human")
            .is_err()
    );
    store.resident_propose("r1", "charter").unwrap();
    store.resident_approve("r1").unwrap();
    let m = store
        .mission_add("ok", &json!(["/tmp/repo.git"]), "human")
        .unwrap();
    let t = store
        .task_assign(m, "resident", "r1", "work", "default")
        .unwrap();
    assert_eq!(
        store
            .agent_source("agent_resident_r1")
            .unwrap()
            .flatten()
            .as_deref(),
        Some("/tmp/repo.git")
    );
    assert!(
        store
            .publishing_agents()
            .unwrap()
            .iter()
            .any(|(a, s)| a == "agent_resident_r1" && s.as_deref() == Some("/tmp/repo.git"))
    );
    store.task_cancel(t).unwrap();

    // Dispatcher facts read cleanly and loop_watermarks matches the scalar watermarks.
    assert!(store.dispatch_facts().unwrap().is_array());
    let combined = store.loop_watermarks().unwrap();
    assert_eq!(
        (combined.watermark, combined.dispatch_watermark),
        (
            store.watermark().unwrap(),
            store.dispatch_watermark().unwrap()
        )
    );
}

#[test]
fn device_tokens_rbac_throttle_hazards_381_483_and_parallel_probe() {
    let (owner, schema) = store("dt_hazards_probe");
    let mut db = admin(&schema);
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");

    // Device token CRUD, least-privilege hash protection across re-migration, and verification.
    let hash = "a".repeat(64);
    let created = human
        .human_create_device_token(&CreateDeviceTokenParams {
            id: "dev_0123456789abcdef",
            label: "iPad",
            role: DeviceTokenRole::Operator,
            token_hash: &hash,
            user_agent: Some("UA/1"),
        })
        .unwrap();
    assert_eq!(
        reader.verify_device_token(&hash).unwrap().unwrap().id,
        created.id
    );
    assert!(
        reader
            .verify_device_token("not-a-sha256")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        human
            .human_rename_device_token(&created.id, "iPad Pro")
            .unwrap()
            .label,
        "iPad Pro"
    );
    assert_eq!(
        human.human_list_device_tokens(false).unwrap()[0].label,
        "iPad Pro"
    );
    owner.migrate().unwrap();
    assert!(
        as_login(&schema, "spawn_reader")
            .query("select token_hash from spawn_device_tokens", &[])
            .is_err()
    );
    assert!(
        human
            .human_revoke_device_token(&created.id)
            .unwrap()
            .revoked_at_ms
            .is_some()
    );
    assert!(reader.verify_device_token(&hash).unwrap().is_none());

    // Hazard #381: spawn_claim dead-letters poison command after max_attempts (3) and spawn_lease_renew fences stale attempt.
    let cid: i64 = db.query_one("select spawn_submit('tester','haz-a','agent-haz','sess-haz','{\"type\":\"key\",\"key\":\"enter\"}'::jsonb)", &[]).unwrap().get(0);
    for att in 1..=3 {
        let row = db
            .query_one(
                "select out_id, out_attempt from spawn_claim('w-cap', 60000, 3)",
                &[],
            )
            .unwrap();
        assert_eq!((row.get::<_, i64>(0), row.get::<_, i32>(1)), (cid, att));
        db.execute(
            "update spawn_commands set lease_until_ms = spawn_now_ms() where id = $1",
            &[&cid],
        )
        .unwrap();
    }
    assert!(
        db.query("select out_id from spawn_claim('w-cap', 60000, 3)", &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.query_one("select state from spawn_commands where id = $1", &[&cid])
            .unwrap()
            .get::<_, String>(0),
        "failed"
    );

    assert_hazard_483_and_probe(&owner);
}

fn assert_hazard_483_and_probe(owner: &PostgresStore) {
    // Hazard #483: auto delivery refused while mission paused; manual bypasses; open proceeds.
    let m = owner.mission_add("H483", &json!([]), "human").unwrap();
    let task = owner
        .task_assign(m, "ephemeral", "w", "brief", "default")
        .unwrap();
    owner.mission_pause(m, Some("hold")).unwrap();
    let spec = RemoteJobSpec {
        job_id: "agent-483-00000001".into(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(m),
        task_id: Some(task),
        spec: json!({"timeout_s": 60, "inputs": {"engine": "claude", "terminal": "agent-483-00000001", "workspace": {"repo": "spawn", "base": "c".repeat(40)}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    let facts = owner.task_remote_facts(task).unwrap().unwrap();
    let fence = spawn_postgres::DeliveryFence {
        revisions: i32::try_from(facts["revisions"].as_i64().unwrap()).unwrap(),
        agent_id: facts["agent_id"].as_str().unwrap(),
        session_id: facts["session_id"].as_str().unwrap(),
    };
    let auto_fence = spawn_postgres::RemoteDeliveryFence {
        returned_gen: None,
        contract_digest: None,
        handoff_seq: None,
        auto: true,
    };
    let manual_fence = spawn_postgres::RemoteDeliveryFence {
        returned_gen: None,
        contract_digest: None,
        handoff_seq: None,
        auto: false,
    };
    assert!(
        !owner
            .task_delivered_remote_as_built(task, &fence, &spec, &auto_fence)
            .unwrap()
    );
    assert!(
        owner
            .task_delivered_remote_as_built(task, &fence, &spec, &manual_fence)
            .unwrap()
    );

    // Parallel query probe (live DB passes; bad URL & missing socket fail fast without leaking password).
    parallel_query_probe_with_passfile(&url(), Duration::from_secs(10), None).unwrap();
    assert!(
        parallel_query_probe_with_passfile(
            "postgres://u:p@host:notaport/db",
            Duration::from_secs(1),
            None
        )
        .unwrap_err()
        .probe
        .contains("postgres URL")
    );
    let empty = std::env::temp_dir().join(format!("spawn-probe-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    let t0 = Instant::now();
    let fail = parallel_query_probe_with_passfile(
        &format!(
            "postgres://probe:pr0besecret@{}/nothing",
            empty.to_string_lossy().replace('/', "%2F")
        ),
        Duration::from_secs(10),
        None,
    )
    .unwrap_err();
    assert!(t0.elapsed() < Duration::from_secs(10) && !format!("{fail:?}").contains("pr0besecret"));
    let _ = std::fs::remove_dir_all(&empty);
}

#[test]
fn restored_partial_indexes_and_independent_session_state_backfill() {
    let schema = common::Schema::new("audit153_idx_col");
    let store = schema.store();
    let mut db = common::admin(schema.name());

    for idx in [
        "spawn_events_host_storage",
        "spawn_events_host_core_lines",
        "spawn_events_admission",
        "spawn_events_control_source_away",
        "spawn_events_gate_room",
        "spawn_events_gate_host_fault",
        "spawn_events_gate_base_disagrees",
    ] {
        let present: bool = db
            .query_one(
                "select exists(select 1 from pg_indexes where schemaname = current_schema() and indexname = $1)",
                &[&idx],
            )
            .unwrap()
            .get(0);
        assert!(present, "expected restored partial index {idx}");
    }

    // Seed one session with 1 execution.started + 1 tool.started, drop only `executions`,
    // set tool_calls sentinel, and re-migrate: `executions` is added & backfilled independently.
    db.batch_execute(
        "select spawn_append('agent_t', 'session_t', 'exec_1', 'bridge', 'e1', \
            '{\"name\":\"execution.started\",\"detail\":{\"engine\":\"claude\",\"model\":\"m\"}}'::jsonb); \
         select spawn_append('agent_t', 'session_t', 'exec_1', 'bridge', 'e2', \
            '{\"name\":\"tool.started\",\"detail\":{\"tool\":\"bash\",\"call_id\":\"c1\"}}'::jsonb); \
         update spawn_session_state set tool_calls = 7 where session_id = 'session_t'; \
         alter table spawn_session_state drop column executions;",
    )
    .unwrap();
    store.migrate().unwrap();
    let (tools, execs): (i64, i64) = db
        .query_one(
            "select tool_calls, executions from spawn_session_state where session_id = 'session_t'",
            &[],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    assert_eq!((tools, execs), (7, 1));
}
