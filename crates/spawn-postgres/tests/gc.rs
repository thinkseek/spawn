//! Consolidated GC, backup, fold-snapshots, and verifiable-checkpoints contract matrix (#379, #736):
//! `spawn_gc_sweep` RBAC/dry-run/immutable-ledger preservation, owner-only `spawn_backup_record` &
//! drill reads, per-session cold-start `fold_snapshots` parity/heal/concurrency, and verifiable
//! checkpoints (`task_checkpoint_view`, `task_sync_board`, `handoff_auth_facts`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use postgres::error::SqlState;
use serde_json::json;
use spawn_core::bridge::{Bridge, BridgeConfig};
use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::memory::MemoryStore;
use spawn_core::node_proto::handoff::{RecoverableScope, UnsyncedRisk};
use spawn_core::port::{EventLog, FoldSnapshotRow, SessionFoldSnapshotStore};
use spawn_core::time::SystemClock;
use spawn_postgres::{
    ConnectOptions, GcPolicy, PostgresStore, RemoteJobKind, RemoteJobSpec, role_url_with_passfile,
};

mod common;
use common::{LOGIN_BASES, admin, as_login, login, schema_url, store};

fn login_store(schema: &str, base: &str) -> PostgresStore {
    let url = role_url_with_passfile(&schema_url(schema), base, None).unwrap();
    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap()
}

#[test]
fn gc_sweep_rbac_dry_run_bounds_and_immutable_ledgers() {
    let (store, schema) = store("gc_sweep_matrix");
    let mut db = admin(&schema);

    for base in LOGIN_BASES {
        let role = login(&schema, base);
        assert!(
            !db.query_one(
                "select has_function_privilege($1::text,'spawn_gc_sweep(jsonb)','execute')",
                &[&role]
            )
            .unwrap()
            .get::<_, bool>(0)
        );
        assert_eq!(
            as_login(&schema, base)
                .query_one("select spawn_gc_sweep('{}'::jsonb)", &[])
                .unwrap_err()
                .code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE)
        );
    }
    assert!(
        db.query_one(
            "select spawn_gc_sweep($1)",
            &[&json!({"max_row_deletes": -1})]
        )
        .is_err()
    );

    let old_ms: i64 = db
        .query_one("select spawn_now_ms() - 1728000000::bigint", &[])
        .unwrap()
        .get(0);
    let sha = "a".repeat(64);
    db.execute("insert into spawn_agent_queue (terminal_address,agent_id,session_id,principal,idempotency_key,mode,body,position,status,created_at_ms,updated_at_ms,initial_mode,initial_body_sha256,claimed_at_ms,lease_ms) values ('n1/t1','agent_term_gc','session_term_gc','human','k-gc','queue','hi',1024,'delivered',$1,$1,'queue',$2,null,60000)", &[&old_ms, &sha]).unwrap();
    let ev_before: i64 = db
        .query_one("select count(*) from spawn_events", &[])
        .unwrap()
        .get(0);

    let dry = store
        .gc_sweep(&GcPolicy {
            apply: false,
            ..GcPolicy::default()
        })
        .unwrap();
    assert!(dry.dry_run && dry.deleted_queue_rows == 1);
    assert_eq!(
        db.query_one("select count(*) from spawn_agent_queue", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );

    let live = store
        .gc_sweep(&GcPolicy {
            apply: true,
            ..GcPolicy::default()
        })
        .unwrap();
    assert!(!live.dry_run && live.deleted_queue_rows == 1);
    assert_eq!(
        db.query_one("select count(*) from spawn_agent_queue", &[])
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    assert!(
        db.query_one("select count(*) from spawn_events", &[])
            .unwrap()
            .get::<_, i64>(0)
            >= ev_before
    );
    assert_eq!(
        db.query_one(
            "select count(*) from spawn_events where event_name = 'execution.ended'",
            &[]
        )
        .unwrap()
        .get::<_, i64>(0),
        0
    );
}

#[test]
fn backup_records_schema_validation_drill_reads_and_owner_rbac() {
    let (store, schema) = store("backup_matrix");
    let mut db = admin(&schema);
    let dump_rec = json!({"type": "backup.dumped", "keys": ["pg/h/1.dump.gpg"], "tiers": ["hourly"], "skipped": [],
        "sha256": "a".repeat(64), "bytes": 1000, "stored_bytes": 1024, "events": 10, "max_event_id": 10,
        "held_bytes": 0, "written_bytes": 1024, "alert_bytes": 8_000_000_000u64, "limit_bytes": 10_000_000_000u64,
        "over_alert": false, "dump_ms": 10, "upload_ms": 20});
    store.backup_record(&dump_rec).unwrap();
    store.backup_record(&json!({"type": "backup.stored", "area": "transcripts", "host": "spawn", "account": "ckl",
        "manifest": "transcripts/manifests/spawn/ckl/20261113.json.gpg", "files": 2, "unchanged": 0, "grown": 1,
        "whole": 1, "segments_written": 2, "segments_found": 0, "bytes_written": 714, "sealed_with": "k1"})).unwrap();
    let drill_ok = store.backup_record(&json!({"type": "backup.drilled.transcripts", "ok": true, "reason": "",
        "bundle": "bundles/spawn/full/20261113.tar.zst.gpg", "bundle_event_id": 41, "mismatches": 0, "duration_ms": 1234})).unwrap();
    store.backup_record(&json!({"type": "backup.drilled.transcripts", "ok": false, "reason": "checksum",
        "bundle": "bundles/spawn/full/20261114.tar.zst.gpg", "bundle_event_id": 42, "mismatches": 1, "duration_ms": 999})).unwrap();
    assert!(
        store
            .backup_record(&json!({"type": "backup.unknown"}))
            .is_err()
    );

    assert!(
        store
            .newest_passed_record("backup.drilled.transcripts")
            .unwrap()
            .is_some_and(|ms| ms > 0)
    );
    let _ = drill_ok;
    assert!(
        store
            .drill_of_type("backup.drilled.transcripts")
            .unwrap()
            .is_some()
    );
    db.batch_execute("select spawn_control_refold()").unwrap();

    let sup = login_store(&schema, "spawn_supervisor");
    assert!(sup.backup_record(&dump_rec).is_err());
}

#[test]
fn fold_snapshots_parity_corrupt_heal_and_concurrent_max_watermark() {
    let (store_val, schema) = store("fold_snap_matrix");
    let store = Arc::new(store_val);
    let mut db = admin(&schema);
    let (agent, sess, exec) = (
        AgentId::new("agent_379_pg").unwrap(),
        SessionId::new("session_379_pg").unwrap(),
        ExecutionId::new("exec_379_pg_1").unwrap(),
    );

    store
        .append(NewEvent {
            agent_id: agent,
            session_id: sess.clone(),
            execution_id: Some(exec),
            source: Source::Bridge,
            source_event_id: Some("start-1".into()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.into(),
                workspace: WorkspaceId::new("local:/tmp/ws").unwrap(),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .unwrap();

    let mk_bridge = |with_snap: bool| {
        let host = Arc::new(MemoryStore::new("f379", Arc::new(SystemClock)));
        let mut cfg = BridgeConfig::new("f379");
        cfg.recover_worker_leases = false;
        let b = Bridge::new(store.clone(), store.clone(), host.clone(), host, cfg);
        if with_snap {
            b.with_fold_snapshot_store(store.clone())
        } else {
            b
        }
    };
    let mut full = mk_bridge(false);
    full.recover().unwrap();
    let fp = full.fold_fingerprint();
    let mut snap_b = mk_bridge(true);
    snap_b.recover().unwrap();
    assert_eq!(snap_b.fold_fingerprint(), fp);

    // Corrupt / version-mismatched snapshot falls back and heals on next recover.
    db.execute(
        "update spawn_session_fold_snapshots set fold_version = 999 where session_id = $1",
        &[&sess.as_str()],
    )
    .unwrap();
    let mut healed = mk_bridge(true);
    healed.recover().unwrap();
    assert_eq!(healed.fold_fingerprint(), fp);
    assert_eq!(
        db.query_one(
            "select fold_version from spawn_session_fold_snapshots where session_id = $1",
            &[&sess.as_str()]
        )
        .unwrap()
        .get::<_, i32>(0),
        1
    );

    // Equal watermark only replaced on format change; concurrent upserts keep max watermark.
    let threads: Vec<_> = (1..=8_u64)
        .map(|i| {
            let s = schema.store();
            let sid = sess.as_str().to_string();
            thread::spawn(move || {
                s.upsert_fold_snapshot(&FoldSnapshotRow {
                    session_id: sid,
                    fold_version: 1,
                    last_event_id: i * 10,
                    payload: b"p".to_vec(),
                })
                .unwrap();
            })
        })
        .collect();
    for h in threads {
        h.join().unwrap();
    }
    assert_eq!(
        db.query_one(
            "select last_event_id from spawn_session_fold_snapshots where session_id = $1",
            &[&sess.as_str()]
        )
        .unwrap()
        .get::<_, i64>(0),
        80
    );
}

#[test]
fn verifiable_checkpoints_unconfirmed_risk_board_and_auth_facts() {
    let (owner, schema) = store("vc_736_matrix");
    let reader = login_store(&schema, "spawn_reader");
    let m = owner
        .mission_add("VC", &json!(["/tmp/spawn.git"]), "human")
        .unwrap();
    let task = owner
        .task_assign(m, "ephemeral", "w_vc", "vc brief", "default")
        .unwrap();
    let job_id = "agent-736-unconf-0001";
    let base = "c".repeat(40);
    owner.remote_job_enqueue(&RemoteJobSpec {
        job_id: job_id.into(), kind: RemoteJobKind::Agent, cell_id: None, priority: None, judging_id: None,
        mission_id: Some(m), task_id: Some(task),
        spec: json!({"timeout_s": 14_400, "inputs": {"engine": "claude", "terminal": job_id, "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(), cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some(base), max_attempts: None, queue_wait_ms: None, attended_on: None, required_labels: Vec::new(),
    }).unwrap();
    let mut db = admin(&schema);
    let now_ms: i64 = db.query_one("select spawn_now_ms()", &[]).unwrap().get(0);
    db.execute("update spawn_remote_jobs set state='dead_letter', lease_epoch=1, finished_at_ms=enqueued_at_ms+1000 where job_id=$1", &[&job_id]).unwrap();

    let view = reader
        .task_checkpoint_view(task, now_ms + 3_600_000)
        .unwrap()
        .unwrap();
    assert_eq!(
        (view.sync.last_sync_at_ms, view.sync.unsynced_risk),
        (None, UnsyncedRisk::Unrecoverable {})
    );
    assert!(matches!(
        view.sync.recoverable_scope,
        RecoverableScope::BaseCommitOnly {
            unconfirmed_edits_lost: true,
            ..
        }
    ));
    assert_eq!(
        reader.task_sync_board(&[task], now_ms + 3_600_000).unwrap()[&task].checkpoint_count,
        0
    );
    let auth = reader
        .handoff_auth_facts(task, job_id, None, "codex")
        .unwrap()
        .unwrap();
    assert_eq!(
        (auth.job_cell_id.as_str(), auth.job_project.as_str()),
        ("c0", "spawn")
    );
}
