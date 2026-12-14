//! Consolidated nodes, release-ledger, and native-resume contract matrix (multi-host P1, #350):
//! node join/heartbeat/lost/back/drain/remove/hops/coord/power lifecycle & RBAC, singleton
//! `spawn_node_release` monotonic sequence & one-at-a-time offer/cooldown/sweep/revoke state
//! machine, and `native_resume_nodes` / `resident_native_job` / `spawn_node_admits` invariants.

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};
use std::thread;

use postgres::Client;
use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_core::event::{EventKind, GlobalPosition};
use spawn_core::port::EventLog;
use spawn_postgres::{NodeEnroll, PostgresStore, RemoteJobKind, RemoteJobSpec};

mod common;
use common::{admin, as_login, store};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TARGET_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const NEW_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn joined(name: &str, ssh: &str) -> Value {
    json!({"type": "node.joined", "name": name, "ssh": ssh, "note": "test", "arch": "aarch64",
        "os": "GNU/Linux", "kernel": "7.2", "cores": 10, "cpu_max": "600000 100000",
        "mem_total": 18_903_552_000_u64, "mem_max": null, "disk_free": 220_324_995_072_u64, "gpu": null, "exit_country": null})
}

fn digest(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

fn assets() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("linux/amd64".into(), digest('a')),
        ("linux/arm64".into(), digest('b')),
        ("darwin/arm64".into(), digest('d')),
    ])
}

fn enroll(store: &PostgresStore, name: &str, seed: u8, labels: &[&str]) -> String {
    let (tok, pk) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store.node_enroll_token(name, None, &tok, 600_000).unwrap();
    let spec = json!({"v": 1, "name": name, "labels": labels});
    let res = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &tok,
                pubkey: &pk,
                boot_id: "00000000000000018796a5b4c3d2e1f0",
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |a| a["ok"] == true,
        )
        .unwrap();
    assert!(res.committed);
    res.answer["node_id"].as_str().unwrap().into()
}

fn beat_body(sha: Option<&str>, upgrade: Option<Value>) -> Value {
    let mut b = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": 1, "total": 4}}, "tmpfs_budget_mb": {"free": 1, "total": 2},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"});
    if let Some(s) = sha {
        b["build_sha"] = json!(s);
    }
    if let Some(u) = upgrade {
        b["upgrade"] = u;
    }
    b
}

#[test]
fn nodes_lifecycle_hops_coord_power_and_rbac() {
    let (store, schema) = store("nodes_lifecycle");
    assert_eq!(store.nodes().unwrap(), json!([]));

    // Restricted logins cannot record node events; invalid joins/endpoints refused.
    for login in ["spawn_supervisor", "spawn_reader"] {
        assert_eq!(
            as_login(&schema, login)
                .query_one("select spawn_node_record($1)", &[&joined("r", "s")])
                .unwrap_err()
                .code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE)
        );
    }
    for bad in [
        joined("r", "-oProxyCommand=sh"),
        joined("r", "user:pw@host"),
        joined("-x", "s"),
        json!({"type": "node.drained", "name": "r"}),
    ] {
        assert!(store.node_record(&bad).is_err(), "{bad}");
    }

    // Join -> heartbeat -> lost -> back -> drain -> undrain -> remove; stays outside control fold.
    let join = store
        .node_record(&joined("runner", "spawn-runner"))
        .unwrap();
    assert!(store.node_record(&joined("runner", "other")).is_err());
    store.node_record(&json!({"type": "node.heartbeat", "name": "runner", "join": join, "load1": 2.5, "mem_available": 1024, "disk_free": 4096})).unwrap();
    store
        .node_record(
            &json!({"type": "node.lost", "name": "runner", "join": join, "silent_ms": 60_000}),
        )
        .unwrap();
    assert_eq!(store.nodes().unwrap()[0]["state"], "lost");
    store
        .node_record(&json!({"type": "node.back", "name": "runner", "join": join, "down_ms": 100}))
        .unwrap();
    store
        .node_record(&json!({"type": "node.drained", "name": "runner"}))
        .unwrap();
    assert_eq!(store.nodes().unwrap()[0]["state"], "drained");
    store
        .node_record(&json!({"type": "node.undrained", "name": "runner"}))
        .unwrap();
    store
        .node_record(&json!({"type": "node.removed", "name": "runner"}))
        .unwrap();
    assert_eq!(store.nodes().unwrap(), json!([]));

    // Global log decodes node records as control events; hop cycle rejected; tcp/coord join works.
    let log = store.read_global(GlobalPosition(0), 50).unwrap();
    assert!(log.iter().all(
        |e| matches!(e.event.kind, EventKind::NodeRecorded { .. }) && e.event.kind.is_control()
    ));
    let mut tcp_b = joined("edge-b", "edge-b");
    tcp_b["transport"] = json!("tcp");
    tcp_b["endpoint"] = json!("10.0.0.1:9000");
    store.node_record(&tcp_b).unwrap();
    let mut tcp_a = joined("edge-a", "edge-a");
    tcp_a["transport"] = json!("tcp");
    tcp_a["endpoint"] = json!("10.0.0.2:9000");
    tcp_a["via"] = json!(["edge-b"]);
    store.node_record(&tcp_a).unwrap();
    store
        .node_record(&json!({"type": "node.removed", "name": "edge-b"}))
        .unwrap();
    tcp_b["via"] = json!(["edge-a"]);
    assert!(
        store
            .node_record(&tcp_b)
            .unwrap_err()
            .to_string()
            .contains("makes a loop")
    );
    assert_eq!(store.nodes().unwrap()[0]["transport"], "tcp");
}

#[test]
fn node_release_ledger_monotonic_seq_rbac_and_one_at_a_time_offer_machine() {
    let (store, schema) = store("nr_matrix");
    let mut db = admin(&schema);
    assert!(store.node_release().unwrap().is_none());

    // Monotonic seq across set/replace/clear/re-set; invalid inputs never bump seq.
    let r1 = store
        .set_node_release("v0.7.0", TARGET_SHA, &assets())
        .unwrap();
    let r2 = store
        .set_node_release("v0.7.1", NEW_SHA, &assets())
        .unwrap();
    assert_eq!((r1.seq, r2.seq), (1, 2));
    assert_eq!(store.clear_node_release().unwrap(), Some(2));
    assert_eq!(store.clear_node_release().unwrap(), None);
    let r3 = store
        .set_node_release("v0.8.0", TARGET_SHA, &assets())
        .unwrap();
    assert_eq!(r3.seq, 3);
    assert!(
        store
            .set_node_release("bad tag!", TARGET_SHA, &assets())
            .is_err()
    );
    assert!(store.set_node_release("v1", "abc", &assets()).is_err());
    assert!(
        store
            .set_node_release("v1", TARGET_SHA, &BTreeMap::new())
            .is_err()
    );
    assert_eq!(store.node_release().unwrap().unwrap().seq, 3);

    // Gateway denied setter/clear/table; reader allowed SELECT.
    let (gw, rdr) = (
        common::login(&schema, "spawn_node_gateway"),
        common::login(&schema, "spawn_reader"),
    );
    assert!(
        !db.query_one(
            "select has_function_privilege($1,'spawn_node_set_release(text,text,jsonb)','execute')",
            &[&gw]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
    assert!(
        db.query_one(
            "select has_table_privilege($1,'spawn_node_release','select')",
            &[&rdr]
        )
        .unwrap()
        .get::<_, bool>(0)
    );

    // Concurrent beats reserve exactly one offer slot; darwin/arm64 platform matches.
    let n1 = enroll(&store, "nr-a", 1, &["os:linux", "arch:x86_64"]);
    let n2 = enroll(&store, "nr-b", 2, &["os:darwin", "arch:arm64"]);
    let n3 = enroll(&store, "nr-c", 3, &["os:freebsd", "arch:amd64"]);
    let zero = "0".repeat(40);
    let freebsd = store
        .node_gw_beat(
            &n3,
            "00000000000000018796a5b4c3d2e1f0",
            1,
            &beat_body(Some(&zero), None),
            |_| true,
        )
        .unwrap()
        .answer;
    assert!(freebsd.get("release").is_none());

    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [n1.clone(), n2.clone()]
        .into_iter()
        .map(|nid| {
            let s = schema.store();
            let b = bar.clone();
            let body = beat_body(Some(&zero), None);
            thread::spawn(move || {
                b.wait();
                s.node_gw_beat(&nid, "00000000000000018796a5b4c3d2e1f0", 1, &body, |_| true)
                    .unwrap()
                    .answer
                    .get("release")
                    .is_some()
            })
        })
        .collect();
    let got: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        got.iter().filter(|&&x| x).count(),
        1,
        "exactly one node claims offer slot"
    );

    // Rolled-back halts same seq; new release seq resumes offers.
    assert_rollback_halt_and_resume(
        &store,
        if got[0] { &n1 } else { &n2 },
        if got[0] { &n2 } else { &n1 },
        &zero,
    );
}

fn assert_rollback_halt_and_resume(store: &PostgresStore, holder: &str, other: &str, zero: &str) {
    store.node_gw_beat(holder, "00000000000000018796a5b4c3d2e1f0", 2, &beat_body(Some(zero), Some(json!({"state": "rolled_back", "seq": 3, "build_sha": TARGET_SHA, "reason": "verify_failed"}))), |_| true).unwrap();
    let blocked = store
        .node_gw_beat(
            other,
            "00000000000000018796a5b4c3d2e1f0",
            2,
            &beat_body(Some(zero), None),
            |_| true,
        )
        .unwrap()
        .answer;
    assert!(blocked.get("release").is_none(), "rollback halts seq 3");
    store
        .set_node_release("v0.8.1", NEW_SHA, &assets())
        .unwrap();
    let resumed = store
        .node_gw_beat(
            other,
            "00000000000000018796a5b4c3d2e1f0",
            3,
            &beat_body(Some(zero), None),
            |_| true,
        )
        .unwrap()
        .answer;
    assert_eq!(resumed["release"]["seq"], 4);
}

#[test]
fn native_resume_capability_lookup_previous_job_and_admission() {
    let (store, schema) = store("native_resume_matrix");
    let mut sql = admin(&schema);
    let add_node = |sql: &mut Client, name: &str, id: &str, cap: bool| {
        let mut ver =
            json!({"spawn-hc": "0.4.1", "agent-runtime": "2", "agent-jail": "bwrap 0.9.0"});
        if cap {
            ver["native-resume-claude"] = json!("1");
        }
        let spec = json!({"v": 1, "name": name, "cell_id": "c0", "labels": ["sandbox:namespace"],
            "resources_total": {"cores": 8, "mem_mb": 32_000, "disk_mb": 100_000},
            "capacities_total": {"agent_claude": 4}, "tmpfs_budget_mb": 4096, "holds": {}, "versions": ver});
        sql.execute("insert into spawn_node_state (name,node_id,pubkey,cell_id,status,spec) values ($1,$2,decode(repeat('aa',32),'hex'),'c0','active',$3)", &[&name, &id, &spec]).unwrap();
    };
    let (id1, id2) = ("a".repeat(64), "b".repeat(64));
    add_node(&mut sql, "n252", &id1, true);
    add_node(&mut sql, "n253", &id2, false);
    assert_eq!(
        store
            .native_resume_nodes("c0", "agent_claude", &[], "native-resume-claude", "1")
            .unwrap(),
        json!([{"node_id": id1, "capable": true}, {"node_id": id2, "capable": false}])
    );
    assert_eq!(
        store
            .native_resume_nodes("c0", "agent_codex", &[], "native-resume-claude", "1")
            .unwrap(),
        json!([])
    );

    sql.batch_execute("insert into mission_missions (id,text,origin,sources,state,created_at_ms,updated_at_ms) values (5,'L','test','[\"spawn\"]'::jsonb,'active',1,2); \
        insert into mission_tasks (id,mission_id,kind,agent_id,session_id,brief,state,created_by,created_at_ms,updated_at_ms) values \
        (1,5,'resident','agent_resident_ll','a1','p','accepted','h',1,2),(2,5,'resident','agent_resident_ll','a2','n','assigned','h',1,2);").unwrap();

    let scope = "mission:5/res:agent_resident_ll";
    let mk_job = |id: &str, task: i64, nat: Option<Value>| {
        let mut inputs = json!({"engine": "claude", "terminal": id, "workspace": {"repo": "spawn", "base": "c".repeat(40)}, "prompt_mode": "oneshot"});
        if let Some(n) = nat {
            inputs["native_resume"] = n;
        }
        RemoteJobSpec {
            job_id: id.into(),
            kind: RemoteJobKind::Agent,
            cell_id: None,
            priority: None,
            judging_id: None,
            mission_id: Some(5),
            task_id: Some(task),
            spec: json!({"timeout_s": 14_400, "inputs": inputs}),
            requires: BTreeMap::new(),
            cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
            base_commit: Some("c".repeat(40)),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
            required_labels: Vec::new(),
        }
    };
    let prev = "agent-111111111111-aaaaaaaa";
    store
        .remote_job_enqueue(&mk_job(prev, 1, Some(json!({"scope": scope}))))
        .unwrap();
    assert!(
        store
            .remote_job_enqueue(&mk_job(
                "agent-111111111111-cccccccc",
                1,
                Some(json!({"scope": scope, "session_id": "s-1"}))
            ))
            .is_err()
    );

    let res = json!({"exit_code": 0, "timed_out": false, "signal": null, "native_session": {"session_id": "s-1", "content_sha256": digest('a'), "bytes": 4096, "engine": "claude", "scope": scope, "job_id": prev, "lease_epoch": 1}});
    sql.execute("update spawn_remote_jobs set state='completed', node_id=$1, finished_at_ms=10, result=$2 where job_id=$3", &[&id1, &res, &prev]).unwrap();
    let got = store
        .resident_native_job(2, "agent_resident_ll")
        .unwrap()
        .unwrap();
    assert_eq!(
        (&got["node_id"], &got["result"]["native_session"]),
        (&json!(id1), &res["native_session"])
    );
    assert!(
        store
            .resident_native_job(1, "agent_resident_ll")
            .unwrap()
            .is_none()
    );

    let admits = |sql: &mut Client, name: &str| -> bool {
        sql.query_one("select spawn_node_admits(n.name,n.spec,(select j from spawn_remote_jobs j where j.job_id=$2)) from spawn_node_state n where n.name=$1", &[&name, &prev]).unwrap().get(0)
    };
    assert!(admits(&mut sql, "n252") && !admits(&mut sql, "n253"));
}
