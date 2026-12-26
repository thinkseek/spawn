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
use spawn_postgres::{
    NodeEnroll, NodeGateToolchainAsset, NodeGateToolchainReason, NodeGateToolchainState,
    PostgresStore, RemoteJobKind, RemoteJobSpec,
};

mod common;
use common::{admin, as_login, store};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BOOT_ID: &str = "00000000000000018796a5b4c3d2e1f0";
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
    let req = NodeEnroll {
        token_sha256: &tok,
        pubkey: &pk,
        boot_id: BOOT_ID,
        spec_sha256: SPEC_SHA,
        spec: &spec,
    };
    let res = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(res.committed);
    res.answer["node_id"].as_str().unwrap().into()
}

fn beat_ans(
    store: &PostgresStore,
    nid: &str,
    seq: i64,
    sha: Option<&str>,
    upgrade: Option<Value>,
) -> Value {
    let mut b = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": 1, "total": 4}}, "tmpfs_budget_mb": {"free": 1, "total": 2},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"});
    if let Some(s) = sha {
        b["build_sha"] = json!(s);
    }
    if let Some(u) = upgrade {
        b["upgrade"] = u;
    }
    store
        .node_gw_beat(nid, BOOT_ID, seq, &b, |_| true)
        .unwrap()
        .answer
}

#[test]
fn nodes_lifecycle_hops_coord_power_and_rbac() {
    let (store, schema) = store("nodes_lifecycle");
    assert_eq!(store.nodes().unwrap(), json!([]));

    for login in ["spawn_supervisor", "spawn_reader"] {
        let err = as_login(&schema, login)
            .query_one("select spawn_node_record($1)", &[&joined("r", "s")])
            .unwrap_err();
        assert_eq!(err.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    }
    for bad in [
        joined("r", "-oProxyCommand=sh"),
        joined("r", "user:pw@host"),
        joined("-x", "s"),
        json!({"type": "node.drained", "name": "r"}),
    ] {
        assert!(store.node_record(&bad).is_err(), "{bad}");
    }

    let join = store
        .node_record(&joined("runner", "spawn-runner"))
        .unwrap();
    assert!(store.node_record(&joined("runner", "other")).is_err());
    for (rec, want_state) in [
        (
            json!({"type": "node.heartbeat", "name": "runner", "join": join, "load1": 2.5, "mem_available": 1024, "disk_free": 4096}),
            None,
        ),
        (
            json!({"type": "node.lost", "name": "runner", "join": join, "silent_ms": 60_000}),
            Some("lost"),
        ),
        (
            json!({"type": "node.back", "name": "runner", "join": join, "down_ms": 100}),
            None,
        ),
        (
            json!({"type": "node.drained", "name": "runner"}),
            Some("drained"),
        ),
        (json!({"type": "node.undrained", "name": "runner"}), None),
        (json!({"type": "node.removed", "name": "runner"}), None),
    ] {
        store.node_record(&rec).unwrap();
        if let Some(st) = want_state {
            assert_eq!(store.nodes().unwrap()[0]["state"], st);
        }
    }
    assert_eq!(store.nodes().unwrap(), json!([]));

    let log = store.read_global(GlobalPosition(0), 50).unwrap();
    assert!(log.iter().all(
        |e| matches!(e.event.kind, EventKind::NodeRecorded { .. }) && e.event.kind.is_control()
    ));

    let mk_tcp = |name: &str, ep: &str, via: Option<&str>| {
        let mut v = joined(name, name);
        (v["transport"], v["endpoint"]) = (json!("tcp"), json!(ep));
        if let Some(h) = via {
            v["via"] = json!([h]);
        }
        v
    };
    store
        .node_record(&mk_tcp("edge-b", "10.0.0.1:9000", None))
        .unwrap();
    store
        .node_record(&mk_tcp("edge-a", "10.0.0.2:9000", Some("edge-b")))
        .unwrap();
    store
        .node_record(&json!({"type": "node.removed", "name": "edge-b"}))
        .unwrap();
    assert!(
        store
            .node_record(&mk_tcp("edge-b", "10.0.0.1:9000", Some("edge-a")))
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

    let r1 = store
        .set_node_release("v0.7.0", TARGET_SHA, &assets())
        .unwrap();
    let r2 = store
        .set_node_release("v0.7.1", NEW_SHA, &assets())
        .unwrap();
    assert_eq!(
        (
            r1.seq,
            r2.seq,
            store.clear_node_release().unwrap(),
            store.clear_node_release().unwrap()
        ),
        (1, 2, Some(2), None)
    );
    assert_eq!(
        store
            .set_node_release("v0.8.0", TARGET_SHA, &assets())
            .unwrap()
            .seq,
        3
    );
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

    let n1 = enroll(&store, "nr-a", 1, &["os:linux", "arch:x86_64"]);
    let n2 = enroll(&store, "nr-b", 2, &["os:darwin", "arch:arm64"]);
    let n3 = enroll(&store, "nr-c", 3, &["os:freebsd", "arch:amd64"]);
    let zero = "0".repeat(40);
    assert!(
        beat_ans(&store, &n3, 1, Some(&zero), None)
            .get("release")
            .is_none()
    );

    let bar = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [n1.clone(), n2.clone()]
        .into_iter()
        .map(|nid| {
            let (s, b, z) = (schema.store(), bar.clone(), zero.clone());
            thread::spawn(move || {
                b.wait();
                beat_ans(&s, &nid, 1, Some(&z), None)
                    .get("release")
                    .is_some()
            })
        })
        .collect();
    let got: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(got.iter().filter(|&&x| x).count(), 1);

    let (holder, other) = if got[0] { (&n1, &n2) } else { (&n2, &n1) };
    let rb = json!({"state": "rolled_back", "seq": 3, "build_sha": TARGET_SHA, "reason": "verify_failed"});
    beat_ans(&store, holder, 2, Some(&zero), Some(rb));
    assert!(
        beat_ans(&store, other, 2, Some(&zero), None)
            .get("release")
            .is_none()
    );
    store
        .set_node_release("v0.8.1", NEW_SHA, &assets())
        .unwrap();
    assert_eq!(
        beat_ans(&store, other, 3, Some(&zero), None)["release"]["seq"],
        4
    );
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

    sql.batch_execute(
        "insert into mission_missions (id,text,origin,sources,state,created_at_ms,updated_at_ms) values (5,'L','test','[\"spawn\"]'::jsonb,'active',1,2); \
         insert into mission_tasks (id,mission_id,kind,agent_id,session_id,brief,state,created_by,created_at_ms,updated_at_ms) values \
         (1,5,'resident','agent_resident_ll','a1','p','accepted','h',1,2),(2,5,'resident','agent_resident_ll','a2','n','assigned','h',1,2);",
    )
    .unwrap();

    let scope = "mission:5/res:agent_resident_ll";
    let base = "c".repeat(40);
    let mk_job = |id: &str, task: i64, nat: Value| RemoteJobSpec {
        job_id: id.into(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(5),
        task_id: Some(task),
        spec: json!({"timeout_s": 14_400, "inputs": {"engine": "claude", "terminal": id, "workspace": {"repo": "spawn", "base": base}, "prompt_mode": "oneshot", "native_resume": nat}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some(base.clone()),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    let prev = "agent-111111111111-aaaaaaaa";
    store
        .remote_job_enqueue(&mk_job(prev, 1, json!({"scope": scope})))
        .unwrap();
    assert!(
        store
            .remote_job_enqueue(&mk_job(
                "agent-111111111111-cccccccc",
                1,
                json!({"scope": scope, "session_id": "s-1"})
            ))
            .is_err()
    );

    let res = json!({"exit_code": 0, "timed_out": false, "signal": null,
        "native_session": {"session_id": "s-1", "content_sha256": digest('a'), "bytes": 4096, "engine": "claude", "scope": scope, "job_id": prev, "lease_epoch": 1}});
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

    // Runtime-2 inputs allow `session_id` and valid `execution_profile`, and fail closed on bad profiles.
    let mut with_prof = mk_job("agent-111111111111-dddddddd", 2, json!({"scope": scope}));
    with_prof.spec["inputs"]["session_id"] = json!("session_resident_ll");
    with_prof.spec["inputs"]["execution_profile"] = json!("t3-ac0a3dfd");
    store.remote_job_enqueue(&with_prof).unwrap();
    for bad in [json!("../escape"), json!("BadCase"), json!(42)] {
        let mut bad_job = mk_job("agent-111111111111-eeeeeeee", 2, json!({"scope": scope}));
        bad_job.spec["inputs"]["execution_profile"] = bad;
        assert!(store.remote_job_enqueue(&bad_job).is_err());
    }
}

const TC_SHA: &str = "e0076ff19ecf8c98659784ca06346e84dbf2007f4be5e9eba61f8bb04a8085ec";
const TC_PROBE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const TC_URL: &str =
    "https://github.com/thinkseek/spawn-gate/releases/download/toolchain-v1/bundle.tar.gz";

fn tc_assets() -> BTreeMap<String, NodeGateToolchainAsset> {
    BTreeMap::from([(
        "linux/amd64".into(),
        NodeGateToolchainAsset {
            url: TC_URL.into(),
            sha256: TC_SHA.into(),
            size: 409_025_030,
        },
    )])
}

fn enroll_gate_node(
    store: &PostgresStore,
    name: &str,
    seed: u8,
    labels: &[&str],
    gate_cap: u64,
) -> String {
    let (tok, pk) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store.node_enroll_token(name, None, &tok, 600_000).unwrap();
    let spec = json!({
        "v": 1, "name": name, "labels": labels,
        "capacities_total": {"gate_sandbox": gate_cap}
    });
    let req = NodeEnroll {
        token_sha256: &tok,
        pubkey: &pk,
        boot_id: BOOT_ID,
        spec_sha256: SPEC_SHA,
        spec: &spec,
    };
    let res = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(res.committed);
    res.answer["node_id"].as_str().unwrap().into()
}

fn beat_tc(
    store: &PostgresStore,
    nid: &str,
    seq: i64,
    state: &str,
    unready: &[&str],
    tc_val: Option<Value>,
) -> Value {
    let mut b = json!({
        "v": 1, "cell_id": "c0", "state": state, "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": 1, "total": 2}},
        "tmpfs_budget_mb": {"free": 1, "total": 2},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    });
    if !unready.is_empty() {
        b["unready_reasons"] = json!(unready);
    }
    if let Some(v) = tc_val {
        b["gate_toolchain"] = v;
    }
    store
        .node_gw_beat(nid, BOOT_ID, seq, &b, |_| true)
        .unwrap()
        .answer
}

#[test]
fn gate_toolchain_ledger_monotonic_seq_validation_and_rbac() {
    let (store, schema) = store("gate_tc_rbac");
    let mut db = admin(&schema);
    assert!(store.get_node_gate_toolchain().unwrap().is_none());
    let tc1 = store
        .set_node_gate_toolchain("v1-20261216", &tc_assets())
        .unwrap();
    let tc2 = store
        .set_node_gate_toolchain("v1-20261217", &tc_assets())
        .unwrap();
    assert_eq!(
        (
            tc1.seq,
            tc2.seq,
            store.clear_node_gate_toolchain().unwrap(),
            store.clear_node_gate_toolchain().unwrap()
        ),
        (1, 2, Some(2), None)
    );
    assert_eq!(
        store
            .set_node_gate_toolchain("v1-20261216", &tc_assets())
            .unwrap()
            .seq,
        3
    );
    assert!(
        store
            .set_node_gate_toolchain("bad/ver", &tc_assets())
            .is_err()
    );
    assert!(
        store
            .set_node_gate_toolchain("v1", &BTreeMap::new())
            .is_err()
    );

    let (gw, rdr) = (
        common::login(&schema, "spawn_node_gateway"),
        common::login(&schema, "spawn_reader"),
    );
    assert!(
        !db.query_one(
            "select has_function_privilege($1,'spawn_node_set_gate_toolchain(text,jsonb)','execute')",
            &[&gw]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
    assert!(
        !db.query_one(
            "select has_table_privilege($1,'spawn_node_gate_toolchain','select')",
            &[&gw]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
    assert!(
        db.query_one(
            "select has_table_privilege($1,'spawn_node_gate_toolchain','select')",
            &[&rdr]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
}

fn assert_gate_toolchain_offer_scope_and_syncing_ttl(
    store: &PostgresStore,
    db: &mut Client,
    gate_node: &str,
    non_gate: &str,
    wrong_plat: &str,
    tc: &spawn_postgres::NodeGateToolchain,
) {
    assert!(
        beat_tc(store, non_gate, 1, "idle", &[], None)
            .get("gate_toolchain")
            .is_none()
    );
    assert!(
        beat_tc(store, wrong_plat, 1, "idle", &[], None)
            .get("gate_toolchain")
            .is_none()
    );
    assert_eq!(
        beat_tc(store, gate_node, 1, "idle", &[], None)["gate_toolchain"],
        json!({"seq": tc.seq, "version": "v1-20261216", "url": TC_URL, "sha256": TC_SHA, "size": 409_025_030})
    );

    // Syncing within 10m TTL suppresses offer; expiring TTL re-offers.
    let syncing = json!({"state": "syncing", "seq": tc.seq, "attempts": 0});
    assert!(
        beat_tc(store, gate_node, 2, "idle", &[], Some(syncing.clone()))
            .get("gate_toolchain")
            .is_none()
    );
    db.execute(
        "update spawn_node_gate_toolchain set backoff = jsonb_set(backoff, array[$1, 'syncing_since_ms'], '1'::jsonb) where id = 1",
        &[&gate_node],
    )
    .unwrap();
    assert_eq!(
        beat_tc(store, gate_node, 3, "idle", &[], Some(syncing))["gate_toolchain"]["seq"],
        tc.seq
    );
}

fn assert_gate_toolchain_failure_backoff_and_repush(
    store: &PostgresStore,
    db: &mut Client,
    gate_node: &str,
    tc: &spawn_postgres::NodeGateToolchain,
) {
    // Failure records backoff, deduplicates identical beats, re-pushes once elapsed.
    let fail1 = json!({"state": "failed", "seq": tc.seq, "reason": "probe_failed", "attempts": 1});
    assert!(
        beat_tc(
            store,
            gate_node,
            4,
            "draining",
            &["gate_toolchain_unhealthy"],
            Some(fail1.clone())
        )
        .get("gate_toolchain")
        .is_none()
    );
    assert!(
        beat_tc(
            store,
            gate_node,
            5,
            "draining",
            &["gate_toolchain_unhealthy"],
            Some(fail1.clone())
        )
        .get("gate_toolchain")
        .is_none()
    );
    assert_eq!(
        store.get_node_gate_toolchain().unwrap().unwrap().backoff[gate_node].attempts,
        1
    );
    db.execute(
        "update spawn_node_gate_toolchain set backoff = jsonb_set(backoff, array[$1, 'next_offer_ms'], '1'::jsonb) where id = 1",
        &[&gate_node],
    )
    .unwrap();
    assert_eq!(
        beat_tc(
            store,
            gate_node,
            6,
            "draining",
            &["gate_toolchain_unhealthy"],
            Some(fail1)
        )["gate_toolchain"]["seq"],
        tc.seq
    );
}

fn assert_gate_toolchain_second_failure_projects(
    store: &PostgresStore,
    gate_node: &str,
    tc: &spawn_postgres::NodeGateToolchain,
) {
    // Second failure advances attempts=2 and projects onto NodeV1.
    let fail2 = json!({"state": "failed", "seq": tc.seq, "reason": "hash_mismatch", "attempts": 2});
    assert!(
        beat_tc(
            store,
            gate_node,
            7,
            "draining",
            &["gate_toolchain_unhealthy"],
            Some(fail2)
        )
        .get("gate_toolchain")
        .is_none()
    );
    let node_row = store.node_v1("tc-gate").unwrap().unwrap();
    let proj = node_row.gate_toolchain.as_ref().unwrap();
    assert!(
        node_row.is_gate_capable()
            && proj.state == NodeGateToolchainState::Failed
            && proj.reason == Some(NodeGateToolchainReason::HashMismatch)
            && proj.attempts == 2
    );
}

fn assert_gate_toolchain_ready_recovery_and_reoffer(
    store: &PostgresStore,
    gate_node: &str,
    tc: &spawn_postgres::NodeGateToolchain,
) {
    // Healthy-current clears backoff and emits ready once; unready reason re-triggers offer.
    let ready = json!({"version": "v1-20261216", "sha256": TC_SHA, "state": "ready", "seq": tc.seq, "probe_sha256": TC_PROBE, "attempts": 0});
    assert!(
        beat_tc(store, gate_node, 8, "idle", &[], Some(ready.clone()))
            .get("gate_toolchain")
            .is_none()
    );
    assert!(
        !store
            .get_node_gate_toolchain()
            .unwrap()
            .unwrap()
            .backoff
            .contains_key(gate_node)
    );
    assert!(
        beat_tc(store, gate_node, 9, "idle", &[], Some(ready.clone()))
            .get("gate_toolchain")
            .is_none()
    );
    assert_eq!(
        beat_tc(
            store,
            gate_node,
            10,
            "draining",
            &["gate_toolchain_unhealthy"],
            Some(ready)
        )["gate_toolchain"]["seq"],
        tc.seq
    );
}

#[test]
fn gate_toolchain_autopush_syncing_ttl_failure_backoff_and_ready_recovery() {
    let (store, schema) = store("gate_tc_autopush");
    let mut db = admin(&schema);
    let tc = store
        .set_node_gate_toolchain("v1-20261216", &tc_assets())
        .unwrap();
    let gate_node = enroll_gate_node(&store, "tc-gate", 11, &["os:linux", "arch:x86_64"], 2);
    let non_gate = enroll_gate_node(&store, "tc-nogate", 12, &["os:linux", "arch:x86_64"], 0);
    let wrong_plat = enroll_gate_node(&store, "tc-mac", 13, &["os:darwin", "arch:arm64"], 2);

    assert_gate_toolchain_offer_scope_and_syncing_ttl(
        &store,
        &mut db,
        &gate_node,
        &non_gate,
        &wrong_plat,
        &tc,
    );
    assert_gate_toolchain_failure_backoff_and_repush(&store, &mut db, &gate_node, &tc);
    assert_gate_toolchain_second_failure_projects(&store, &gate_node, &tc);
    assert_gate_toolchain_ready_recovery_and_reoffer(&store, &gate_node, &tc);

    let fact_types: Vec<String> = db
        .query(
            "select kind #>> '{detail,record,type}' from spawn_events
              where event_name = 'node.recorded'
                and kind #>> '{detail,record,type}' in ('node.gate_toolchain_failed', 'node.gate_toolchain_ready')
              order by id",
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        fact_types,
        vec![
            "node.gate_toolchain_failed",
            "node.gate_toolchain_failed",
            "node.gate_toolchain_ready"
        ]
    );
}

#[test]
fn gate_toolchain_stale_seq_failure_does_not_backoff_newly_armed_target() {
    let (store, schema) = store("gate_tc_stale");
    let gate_node = enroll_gate_node(&store, "tc-gate", 11, &["os:linux", "arch:x86_64"], 2);
    let seq1 = store
        .set_node_gate_toolchain("v1-20261216", &tc_assets())
        .unwrap()
        .seq;
    let syncing = json!({"state": "syncing", "seq": seq1, "attempts": 0});
    let answer = beat_tc(&store, &gate_node, 1, "idle", &[], Some(syncing));
    assert_eq!(answer["ok"], true);
    assert!(answer.get("gate_toolchain").is_none());

    let seq2 = store
        .set_node_gate_toolchain("v1-20261220", &tc_assets())
        .unwrap()
        .seq;
    let failed = json!({"state": "failed", "seq": seq1, "reason": "probe_failed", "attempts": 1});
    let answer = beat_tc(
        &store,
        &gate_node,
        2,
        "draining",
        &["gate_toolchain_unhealthy"],
        Some(failed),
    );
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["gate_toolchain"]["seq"], seq2);
    let target = store.get_node_gate_toolchain().unwrap().unwrap();
    assert!(!target.backoff.contains_key(&gate_node));
    let failures: i64 = admin(&schema)
        .query_one(
            "select count(*) from spawn_events
              where event_name = 'node.recorded'
                and kind #>> '{detail,record,type}' = 'node.gate_toolchain_failed'
                and kind #>> '{detail,record,seq}' = $1::bigint::text",
            &[&seq2],
        )
        .unwrap()
        .get(0);
    assert_eq!(failures, 0);
}

#[test]
fn agent_inputs_full_field_set_is_accepted_by_schema_contract() {
    use spawn_core::node_proto::grant::{
        AgentInputs, AgentWorkspace, NativeResumeSpec, PromptMode,
    };

    let (store, _schema) = store("nodes_agent_inputs_full");
    let base = "c".repeat(40);
    let digest = format!("sha256:{}", "1".repeat(64));
    let job_id = "agent-full-contract-01";

    // Every field that can coexist in one valid unattended oneshot input is populated.
    // `resume_native_session_id` is mutually exclusive with `native_resume` + oneshot in
    // AgentInputs::validate, so it is covered by the resume variant below.
    let inputs = AgentInputs {
        structured_driver: true,
        driver_kind: Some("claude_stream".into()),
        session_id: Some("session-full-contract".into()),
        engine: "claude".into(),
        terminal: Some(job_id.into()),
        workspace: Some(AgentWorkspace {
            repo: "spawn".into(),
            base: base.clone(),
        }),
        // A non-empty working_dir conflicts with a workspace in both Rust and SQL; empty is the
        // populated value the contract permits alongside a workspace.
        working_dir: Some(String::new()),
        prompt_mode: Some(PromptMode::Oneshot),
        initial_prompt: Some("Run the full contract".into()),
        resume_native_session_id: None,
        model: Some("claude-opus-5-5".into()),
        execution_profile: Some("t3-ac0a3dfd".into()),
        turn_timeout_s: Some(900),
        herdr_session: Some("herdr-full-1".into()),
        context_digest: Some(digest.clone()),
        native_resume: Some(Box::new(NativeResumeSpec {
            scope: "scope/full-contract".into(),
            session_id: Some("session-native-full-1".into()),
            content_sha256: Some(digest.clone()),
            source_job_id: Some("agent-full-src-01".into()),
            source_lease_epoch: Some(3),
        })),
    };
    inputs
        .validate()
        .expect("the full oneshot AgentInputs is valid");
    let inputs_value = serde_json::to_value(&inputs).expect("serialize AgentInputs");
    assert!(inputs_value["structured_driver"].as_bool() == Some(true));

    let spec = json!({
        "timeout_s": 3600,
        "inputs": inputs_value,
        "artifact_urls": [{
            "role": "context_pack",
            "digest": digest,
            "size": 1024,
            "url": "https://example.invalid/context.pack",
        }],
    });
    let job = RemoteJobSpec {
        job_id: job_id.into(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec,
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".into(), 1_i64),
            ("tmpfs_mb".into(), 32_768_i64),
        ]),
        base_commit: Some(base),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    store.remote_job_enqueue(&job).expect(
        "every populated AgentInputs field must be accepted by spawn_remote_agent_job_problem",
    );
    assert!(store.remote_job(job_id).unwrap().is_some());

    // The resume branch populates the mutually exclusive resume_native_session_id; it is an
    // attended continuation (no tmpfs tier, a pinned node) and must likewise pass the schema.
    let resume_id = "agent-full-resume-01";
    let resume_inputs = AgentInputs {
        prompt_mode: Some(PromptMode::Resume),
        resume_native_session_id: Some("session-resume-full-1".into()),
        native_resume: None,
        context_digest: None,
        terminal: Some(resume_id.into()),
        ..inputs.clone()
    };
    resume_inputs
        .validate()
        .expect("the resume AgentInputs is valid");
    let resume_spec =
        json!({"timeout_s": 3600, "inputs": serde_json::to_value(&resume_inputs).unwrap()});
    let resume_job = RemoteJobSpec {
        job_id: resume_id.into(),
        spec: resume_spec,
        cost: BTreeMap::from([("agent_claude".into(), 1_i64)]),
        attended_on: Some("resume-node".into()),
        ..job
    };
    store
        .remote_job_enqueue(&resume_job)
        .expect("resume AgentInputs with resume_native_session_id must be accepted");
    assert!(store.remote_job(resume_id).unwrap().is_some());
}

#[test]
fn migrate_avoids_hot_table_exclusive_locks_and_admits_checks_gate_and_pg() {
    let (store, schema) = store("migrate_hot_locks_admits");
    let mut reader = admin(&schema);
    // Hold AccessShareLock on spawn_commands, mission_missions and spawn_events in reverse order of schema.sql;
    // re-running migrate() must NOT acquire AccessExclusiveLock on any hot table (no 40P01 deadlock).
    reader
        .batch_execute(
            "begin; select count(*) from spawn_commands; select count(*) from mission_missions; select count(*) from spawn_events;",
        )
        .expect("hold reader share locks");
    store
        .migrate()
        .expect("re-running migrate() under concurrent hot-table readers must not deadlock");
    reader.batch_execute("rollback").expect("release reader");

    // A non-gate node (no gate_sandbox capacity, no pg hold, like mac24) must not be admitted
    // for gate jobs or receive static pg in need_sync.
    let mut db = admin(&schema);
    let mac_spec = json!({
        "labels": ["darwin", "aarch64", "mac24"],
        "capacities_total": {"agent_agy": 4},
        "holds": {},
        "versions": {"agent-runtime": "2", "spawn-hc": "1"}
    });
    let linux_spec = json!({
        "labels": ["linux", "x86_64", "n252"],
        "capacities_total": {"gate_sandbox": 4},
        "holds": {"pg": "16"},
        "versions": {"agent-runtime": "2", "spawn-hc": "1"}
    });
    let gate_job = RemoteJobSpec {
        job_id: "gate-mac-pg-guard-1".into(),
        kind: RemoteJobKind::Gate,
        cell_id: Some("c0".into()),
        priority: Some(10),
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 60}),
        requires: BTreeMap::from([
            ("pg".into(), "16".into()),
            ("registry".into(), "a".repeat(64)),
        ]),
        cost: BTreeMap::from([("gate_sandbox".into(), 1_i64)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    store.remote_job_enqueue(&gate_job).unwrap();
    let mac_admits: bool = db
        .query_one(
            "select spawn_node_admits('mac24', $1, (select j from spawn_remote_jobs j where j.job_id = $2))",
            &[&mac_spec, &gate_job.job_id],
        )
        .unwrap()
        .get(0);
    let linux_admits: bool = db
        .query_one(
            "select spawn_node_admits('n252', $1, (select j from spawn_remote_jobs j where j.job_id = $2))",
            &[&linux_spec, &gate_job.job_id],
        )
        .unwrap()
        .get(0);
    assert!(
        !mac_admits,
        "zero gate_sandbox / missing pg must reject gate job"
    );
    assert!(
        linux_admits,
        "linux node with gate_sandbox>0 and matching pg must admit gate job"
    );
}

#[test]
fn node_release_rollback_persists_across_restarted_node_beat_and_pinned_job_never_defers() {
    let (store, schema) = store("nr_rollback_and_pin_defer");
    let mut db = admin(&schema);
    let zero = "0".repeat(40);

    // 1. Persistent rollback circuit-breaker (Cairn v2.0 5-step counterexample):
    // Node A claims seq 1, reports rolled_back, then restarts and sends a clean beat
    // overwriting spawn_node_state.beat. Node B must STILL receive no offer for seq 1.
    let rel1 = store
        .set_node_release("v0.9.0", TARGET_SHA, &assets())
        .unwrap();
    let n1 = enroll(&store, "rb-a", 41, &["os:linux", "arch:x86_64"]);
    let n2 = enroll(&store, "rb-b", 42, &["os:linux", "arch:x86_64"]);
    assert_eq!(
        beat_ans(&store, &n1, 1, Some(&zero), None)["release"]["seq"],
        json!(rel1.seq)
    );
    let rb = json!({"state": "rolled_back", "seq": rel1.seq, "build_sha": TARGET_SHA, "reason": "verify_failed"});
    assert!(
        beat_ans(&store, &n1, 2, Some(&zero), Some(rb))
            .get("release")
            .is_none()
    );
    // Node A restarts / loses local rollback file and sends a plain normal beat.
    assert!(
        beat_ans(&store, &n1, 3, Some(&zero), None)
            .get("release")
            .is_none()
    );
    // Node B must NOT receive seq 1 even though no node's latest beat carries rolled_back.
    assert!(
        beat_ans(&store, &n2, 1, Some(&zero), None)
            .get("release")
            .is_none()
    );
    // Arming a new release seq clears the rollback halt.
    let rel2 = store
        .set_node_release("v0.9.1", NEW_SHA, &assets())
        .unwrap();
    assert_eq!(
        beat_ans(&store, &n2, 2, Some(&zero), None)["release"]["seq"],
        json!(rel2.seq)
    );

    // 2. Pinned job (`target_node_id = n_slow`) must never be deferred for 10s by a
    // strictly healthier unpinned peer (`n_fast`) that cannot legally receive the job.
    let n_slow = enroll(&store, "pin-slow", 43, &["os:linux", "arch:x86_64"]);
    let n_fast = enroll(&store, "pin-fast", 44, &["os:linux", "arch:x86_64"]);
    db.execute(
        "update spawn_node_state set gate_fault_strikes = 2 where node_id = $1",
        &[&n_slow],
    )
    .unwrap();
    // Seed fresh beat on healthier peer n_fast so defer subquery sees it as strictly better.
    let _ = beat_ans(&store, &n_fast, 1, Some(&zero), None);
    let pinned = RemoteJobSpec {
        job_id: "gate-pinned-no-defer-1".into(),
        kind: RemoteJobKind::Gate,
        cell_id: Some("c0".into()),
        priority: Some(10),
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 60, "target_node_id": n_slow}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("gate_sandbox".into(), 1_i64)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    store.remote_job_enqueue(&pinned).unwrap();
    let ans = beat_ans(&store, &n_slow, 1, Some(&zero), None);
    let grants = ans["grants"].as_array().expect("grants array");
    assert_eq!(
        grants.len(),
        1,
        "pinned job must grant immediately to target_node_id instead of deferring: {ans}"
    );
    assert_eq!(grants[0]["job_id"], json!("gate-pinned-no-defer-1"));
}
