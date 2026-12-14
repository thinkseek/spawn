//! Public API PostgreSQL contract matrix: shared core contract, event log &
//! command queue leasing/fencing, gateway & restricted-role RBAC, views &
//! dispatch/liveness facts, XID8 watermark holdback & recovery, shard routing,
//! migration idempotency, and Wave S2A terminal audit isolation.

#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::json;
use spawn_core::bridge::BridgeShard;
use spawn_core::command::{CommandAction, Outcome, Submission};
use spawn_core::contract;
use spawn_core::event::{
    ENGINE, EndCause, EventKind, GlobalPosition, ModelProfile, NewEvent, SessionSeq, Source,
};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, WorkspaceId,
};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::{CommandQueue, EventLog};
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, as_login, schema_url, store, url};

fn agent() -> AgentId {
    AgentId::new("agent_one").unwrap()
}

fn session() -> SessionId {
    SessionId::new("session_one").unwrap()
}

fn tester() -> Principal {
    Principal::new("tester").unwrap()
}

fn start_sub(agent_name: &str, sid: SessionId, key: &str) -> Submission {
    Submission {
        agent_id: AgentId::new(agent_name).unwrap(),
        session_id: sid,
        idempotency_key: IdempotencyKey::new(key).unwrap(),
        action: CommandAction::Start {
            engine: ENGINE.to_string(),
            prompt: "hello".to_string(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        },
    }
}

fn reader_store(schema: &str) -> PostgresStore {
    let reader_url =
        spawn_postgres::role_url_with_passfile(&schema_url(schema), "spawn_reader", None).unwrap();
    PostgresStore::connect_with_options(&reader_url, &spawn_postgres::ConnectOptions::default())
        .unwrap()
}

#[test]
fn postgres_passes_the_shared_contract() {
    let (store, _schema) = store("contract");
    contract::event_log("pg_evt", &store);
    contract::one_execution("pg_one", &store);
    contract::command_queue("pg_cmd", &store, &store);
}

#[test]
fn api_log_queue_lease_projection_and_migrate_contract() {
    let (store, schema) = store("api_core");
    let mut client = admin(&schema);

    // Append idempotency, dense session_seq, global read order, and projection rebuild.
    let ev = |key: &str, kind: EventKind| NewEvent {
        agent_id: agent(),
        session_id: session(),
        execution_id: None,
        source: Source::Observer,
        source_event_id: Some(key.to_string()),
        kind,
    };
    let a1 = store
        .append(ev("k1", EventKind::MessageReceived {}))
        .unwrap();
    let a1_dup = store
        .append(ev("k1", EventKind::MessageReceived {}))
        .unwrap();
    assert!(a1.inserted && !a1_dup.inserted);
    assert_eq!(a1.record.position, a1_dup.record.position);
    let a2 = store
        .append(ev("k2", EventKind::MessageReceived {}))
        .unwrap();
    assert_eq!(
        (a1.record.session_seq, a2.record.session_seq),
        (SessionSeq(1), SessionSeq(2))
    );
    assert!(a2.record.position > a1.record.position);

    // Projection follows log and rebuilds cleanly from spawn_session_fold; double migrate is idempotent.
    store.migrate().unwrap();
    store.migrate().unwrap();

    // Command submission idempotency, one-command-per-session, lease expiry, finish states, worker lock.
    let c1 = store
        .submit(&tester(), &start_sub("agent_one", session(), "sub-1"))
        .unwrap();
    assert_eq!(
        store
            .submit(&tester(), &start_sub("agent_one", session(), "sub-1"))
            .unwrap(),
        c1
    );
    let c2 = store
        .submit(&tester(), &start_sub("agent_one", session(), "sub-2"))
        .unwrap();
    assert_ne!(c1, c2);

    let claimed = store.claim("w1", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(claimed.command_id, c1);
    assert!(
        store.claim("w2", Duration::from_mins(1)).unwrap().is_none(),
        "one command per session"
    );

    // Stale attempt finish is refused; valid attempt finishes cleanly.
    let mut stale = claimed.clone();
    stale.attempt += 1;
    assert!(store.finish(&stale, &Outcome::Succeeded).is_err());
    store.finish(&claimed, &Outcome::Succeeded).unwrap();

    // Expired lease is re-claimed with incremented attempt.
    let c2_claim = store.claim("w1", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(c2_claim.command_id, c2);
    client
        .execute(
            "update spawn_commands set lease_until_ms = spawn_now_ms() - 1 where id = $1",
            &[&c2.0.cast_signed()],
        )
        .unwrap();
    let reclaimed = store.claim("w2", Duration::from_mins(1)).unwrap().unwrap();
    assert_eq!(
        (reclaimed.command_id, reclaimed.attempt),
        (c2, c2_claim.attempt + 1)
    );

    // Worker ownership is non-reentrant across two connections.
    let other = PostgresStore::connect_in_schema_with_options(
        &url(),
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let (_lock, _) = store.recover_worker("worker-a").unwrap();
    assert!(other.recover_worker("worker-a").is_err());
}

fn assert_gateway_and_reader_rbac(
    schema: &spawn_postgres::testing::TestSchema,
    client: &mut postgres::Client,
) {
    let err = client
        .execute(
            "insert into agent_commands (agent_id, session_id, idempotency_key, action)
             values ('agent_one', 'session_one', 'g1', '{\"type\":\"start\"}'::jsonb)",
            &[],
        )
        .unwrap_err();
    assert_eq!(err.code().unwrap().code(), "42501");
    let mut gw = as_login(schema, "spawn_reader");
    assert!(
        gw.execute(
            "select spawn_append('agent_one', 'session_one', null, 'observer', 'r1', '{\"name\":\"message.received\"}'::jsonb)",
            &[],
        )
        .is_err()
    );
    assert!(
        gw.execute(
            "insert into agent_commands (agent_id, session_id, idempotency_key, action)
             values ('agent_one', 'session_one', 'g2', '{\"type\":\"start\"}'::jsonb)",
            &[],
        )
        .is_err()
    );
    assert!(reader_store(schema).fleet_board().unwrap().is_array());
}

#[test]
fn api_views_dispatch_facts_liveness_and_rbac_contract() {
    let (store, schema) = store("api_views_rbac");
    let mut client = admin(&schema);
    assert_gateway_and_reader_rbac(&schema, &mut client);

    // Execution lifecycle -> views + dispatch_facts + liveness_facts (engine, model_label, failures).
    let w_agent = AgentId::new("agent_worker_a").unwrap();
    let w_session = SessionId::new("session_worker_a").unwrap();
    let exec1 = ExecutionId::new("exec_1").unwrap();
    store
        .append(NewEvent {
            agent_id: w_agent.clone(),
            session_id: w_session.clone(),
            execution_id: Some(exec1.clone()),
            source: Source::Bridge,
            source_event_id: Some("s1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/ws").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();
    let mut obs = Observation::basic(
        SemanticState::Waiting,
        None,
        SessionSeq(1),
        Confidence::new(0.95).unwrap(),
        "jev",
    );
    obs.stuck = Some(0.1);
    store
        .append(NewEvent {
            agent_id: w_agent.clone(),
            session_id: w_session.clone(),
            execution_id: Some(exec1.clone()),
            source: Source::Observer,
            source_event_id: Some("o1".into()),
            kind: EventKind::ObservationRecorded { observation: obs },
        })
        .unwrap();
    let (_lock, _) = store.recover_worker("orb").unwrap();
    store
        .record_engine_check("orb", std::slice::from_ref(&exec1))
        .unwrap();

    let facts = store.dispatch_facts().unwrap();
    let row = facts
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == "session_worker_a")
        .unwrap();
    assert_eq!(row["live"], true);
    assert_eq!(row["execution_id"], "exec_1");
    assert_eq!(row["observation"]["state"], "WAITING");

    // End execution quickly -> liveness_facts records young death when resumed by reviver.
    store
        .append(NewEvent {
            agent_id: w_agent,
            session_id: w_session.clone(),
            execution_id: Some(exec1),
            source: Source::Bridge,
            source_event_id: Some("e1".into()),
            kind: EventKind::ExecutionEnded {
                cause: EndCause::Lost,
                exit_code: None,
                signal: None,
                evidence: None,
            },
        })
        .unwrap();
    let liveness = store.liveness_facts(&w_session, "spawn-dispatch").unwrap();
    assert_eq!(liveness.engine.as_deref(), Some(ENGINE));
    assert!(store.attention_triage().unwrap().marks.is_empty());
}

#[test]
fn api_watermark_xid8_sharding_and_cluster_identity_contract() {
    let (store, schema) = store("api_wm_shard");
    let baseline = store
        .read_global(GlobalPosition(0), 100)
        .unwrap()
        .last()
        .map_or(GlobalPosition(0), |r| r.position);

    // XID8 fail-closed hold-back: higher-ID commit held behind uncommitted lower XID, then both visible.
    let (mut c_a, mut c_b) = (admin(&schema), admin(&schema));
    let mut tx_a = c_a.transaction().unwrap();
    let id_a: i64 = tx_a
        .query_one(
            "select out_id from spawn_append('agent_a', 'session_a', null, 'observer', 'ka', '{\"name\":\"message.received\"}'::jsonb)",
            &[],
        )
        .unwrap()
        .get(0);
    let id_b: i64 = c_b
        .query_one(
            "select out_id from spawn_append('agent_b', 'session_b', null, 'observer', 'kb', '{\"name\":\"message.received\"}'::jsonb)",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(id_b > id_a);
    assert!(
        store.read_global(baseline, 100).unwrap().is_empty(),
        "held back behind open lower XID"
    );
    tx_a.commit().unwrap();
    let got: Vec<i64> = store
        .read_global(baseline, 100)
        .unwrap()
        .into_iter()
        .map(|r| i64::try_from(r.position.0).unwrap())
        .collect();
    assert_eq!(got, vec![id_a, id_b]);

    // Sharded claiming partitions sessions cleanly across 2 shards with zero duplicates.
    let mut expected = BTreeSet::new();
    for i in 0..8_u32 {
        let sid = SessionId::new(format!("session_sh_{i:02}")).unwrap();
        let cid = store
            .submit(
                &tester(),
                &start_sub(&format!("agent_sh_{i:02}"), sid, &format!("sh-{i}")),
            )
            .unwrap();
        expected.insert(cid);
    }
    let mut claimed = BTreeSet::new();
    for idx in 0..2_u16 {
        let shard = BridgeShard::partition(idx, 2).unwrap();
        while let Some(c) = store
            .claim_for_shard(&format!("w-{idx}"), Duration::from_mins(1), shard)
            .unwrap()
        {
            assert!(shard.owns_session(&c.session_id));
            assert!(claimed.insert(c.command_id));
        }
    }
    assert_eq!(claimed, expected);

    // Cluster identity succeeds for valid URL and fails for unreachable server.
    let id = spawn_postgres::cluster_identity_with_passfile(&url(), None).unwrap();
    assert!(!id.is_empty());
    assert!(
        spawn_postgres::cluster_identity_with_passfile(
            "postgres://nobody:x@%2Fnonexistent%2Fdir/db",
            None
        )
        .is_err()
    );
}

#[test]
fn terminal_audit_is_log_only_until_a_managed_execution_starts() {
    let (store, schema) = store("term_audit");
    let mut client = admin(&schema);
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_term_n252', 'session_term_n252', 'exec_job',
            'observer', 'audit-obs', '{"name":"agent.observed","detail":{}}');
           select spawn_append_trusted('agent_term_n252', 'session_term_n252', null,
            'gateway', 'audit-queue', '{"name":"agent.queue_updated","detail":{"action":"enqueued"}}');
           select spawn_session_fold('session_term_n252');"#,
        )
        .expect("append observed/queue_updated and refold the audit stream");
    let counts = client
        .query_one(
            "select (select count(*) from spawn_events where session_id = 'session_term_n252'),
                (select count(*) from spawn_session_state)",
            &[],
        )
        .unwrap();
    assert_eq!((counts.get::<_, i64>(0), counts.get::<_, i64>(1)), (2, 0));
    client
        .batch_execute(
            "insert into spawn_session_state(session_id, agent_id, last_session_seq, last_event_id,
            last_event_at_ms, event_count) values ('session_term_n252','agent_term_n252',2,2,1,2)",
        )
        .expect("pre-upgrade ghost");
    store.migrate().expect("upgrade");
    assert_eq!(
        client
            .query_one("select count(*) from agent_status", &[])
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    assert_eq!(store.fleet_board().unwrap(), json!([]));
    assert_eq!(store.fleet_json().unwrap(), json!([]));
    assert_eq!(store.fleet_health().unwrap()["agents_total"], 0);
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_term_n252', 'session_term_n252', 'exec_real',
            'bridge', 'start', '{"name":"execution.started","detail":{"engine":"codex"}}');"#,
        )
        .expect("managed start");
    let execution = ExecutionId::new("exec_real").unwrap();
    let (_lock, _) = store.recover_worker("orb").unwrap();
    store.record_engine_check("orb", &[execution]).unwrap();
    let board = reader_store(&schema).fleet_board().unwrap();
    let row = &board[0];
    assert_eq!(row["activity"]["event_count"], 3);
    assert_eq!(row["watched"], true);
    assert_eq!(row["authority"]["driver"], "herdr_local");
    assert_eq!(row["authority"]["node_id"], "orb");
    let vouch: spawn_core::authority::ExecutionVouch =
        serde_json::from_value(row["vouch"].clone()).unwrap();
    assert!(vouch.authority.holder.is_valid());
}
