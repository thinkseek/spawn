//! Deploy-on-landing contract matrix (#54): `PostgresStore::main_landing`, owner-only
//! `spawn_deploy_record`, pending owner push requests (`owner_requests`), and `judging` counts.

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{ConnectOptions, PostgresStore, PushRequest, role_url_with_passfile};

mod common;
use common::{admin, schema_url, store};

const SOURCE: &str = "/tmp/deploy-live.git";
const ELSEWHERE: &str = "/tmp/deploy-other.git";

fn commit(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn accepted_task(store: &PostgresStore, source: &str) -> i64 {
    let m = store
        .mission_add("deployed", &json!([source]), "human")
        .unwrap();
    store
        .mission_configure(m, Some("/scenarios"), "gate", None, None, &[])
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w", "brief", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    store.integrator_record(&json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "accepted", "base": commit('0'), "candidate": commit('1')})).unwrap();
    t
}

fn control(client: &mut Client, record: &Value) -> i64 {
    client
        .query_one("select spawn_control_record($1)", &[record])
        .unwrap()
        .get(0)
}

#[test]
fn main_landing_accepts_only_gated_landings_and_tracks_holds_and_deploys() {
    let (store, schema) = store("deploy_landing");
    let mut client = admin(&schema);
    let task = accepted_task(&store, SOURCE);
    let other_task = accepted_task(&store, ELSEWHERE);

    let read = store.main_landing(SOURCE, &commit('a'), None).unwrap();
    assert_eq!(
        (
            &read["landing"],
            &read["first_undeployed_ms"],
            &read["hold"],
            &read["last_deploy"]
        ),
        (&Value::Null, &Value::Null, &Value::Null, &Value::Null)
    );
    assert!(read["now_ms"].as_i64().is_some());

    // Plain source_moved (no verdict) is ignored; task.landed on SOURCE is recognized; ELSEWHERE is ignored.
    store
        .source_moved(SOURCE, &commit('0'), &commit('d'))
        .unwrap();
    assert_eq!(
        store.main_landing(SOURCE, &commit('d'), None).unwrap()["landing"],
        Value::Null
    );
    let landed = store
        .integrator_record(
            &json!({"type": "task.landed", "id": task, "from": commit('d'), "to": commit('a')}),
        )
        .unwrap();
    store.integrator_record(&json!({"type": "task.landed", "id": other_task, "from": commit('0'), "to": commit('b')})).unwrap();

    let r_a = store
        .main_landing(SOURCE, &commit('a'), Some(&commit('d')))
        .unwrap();
    assert_eq!(
        (
            &r_a["landing"]["record"],
            &r_a["landing"]["event"],
            &r_a["landing"]["task"]
        ),
        (&json!("task.landed"), &json!(landed), &json!(task))
    );
    assert_eq!(r_a["first_undeployed_ms"], r_a["landing"]["at_ms"]);
    assert_eq!(
        store.main_landing(SOURCE, &commit('b'), None).unwrap()["landing"],
        Value::Null
    );

    // Owner gated push accepted on SOURCE vs ELSEWHERE vs rejected.
    let pushed = control(
        &mut client,
        &json!({"type": "source.moved", "source": SOURCE, "from": commit('a'), "to": commit('c'), "request": 7, "by": "human", "verdict": "accepted"}),
    );
    control(
        &mut client,
        &json!({"type": "source.moved", "source": ELSEWHERE, "from": commit('b'), "to": commit('e'), "request": 8, "by": "human", "verdict": "accepted"}),
    );
    control(
        &mut client,
        &json!({"type": "source.moved", "source": SOURCE, "from": commit('c'), "to": commit('f'), "request": 9, "by": "human", "verdict": "rejected"}),
    );

    let r_c = store
        .main_landing(SOURCE, &commit('c'), Some(&commit('d')))
        .unwrap();
    assert_eq!(
        (
            &r_c["landing"]["record"],
            &r_c["landing"]["event"],
            &r_c["landing"]["request"]
        ),
        (&json!("source.moved"), &json!(pushed), &json!(7))
    );
    assert_eq!(r_c["first_undeployed_ms"], r_a["landing"]["at_ms"]);
    assert_eq!(
        store.main_landing(SOURCE, &commit('e'), None).unwrap()["landing"],
        Value::Null
    );
    assert_eq!(
        store.main_landing(SOURCE, &commit('f'), None).unwrap()["landing"],
        Value::Null
    );
    assert_eq!(
        store
            .main_landing(SOURCE, &commit('c'), Some(&commit('c')))
            .unwrap()["first_undeployed_ms"],
        Value::Null
    );

    // Hold + last_deploy + release.
    assert_hold_and_last_deploy(&store);
}

fn assert_hold_and_last_deploy(store: &PostgresStore) {
    let lock = store.source_hold_lock(SOURCE).unwrap();
    let held = store
        .source_hold(SOURCE, &commit('c'), 60, Some("deploy c"))
        .unwrap();
    drop(lock);
    store.deploy_record(&json!({"type": "deploy.finished", "ok": false, "head": commit('c'), "by": "landing", "reason": "build failed"})).unwrap();
    let r = store.main_landing(SOURCE, &commit('c'), None).unwrap();
    assert_eq!(
        (
            &r["hold"]["hold"],
            &r["hold"]["reason"],
            &r["last_deploy"]["ok"],
            &r["last_deploy"]["head"]
        ),
        (
            &held["hold"],
            &json!("deploy c"),
            &json!(false),
            &json!(commit('c'))
        )
    );
    store.source_release(SOURCE).unwrap();
    assert_eq!(
        store.main_landing(SOURCE, &commit('c'), None).unwrap()["hold"],
        Value::Null
    );
}

#[test]
fn deploy_record_schema_validation_refold_and_owner_only_rbac() {
    let (store, schema) = store("deploy_record_rbac");
    let mut client = admin(&schema);
    store.deploy_record(&json!({"type": "deploy.finished", "ok": true, "head": commit('a'), "by": "owner", "reason": ""})).unwrap();
    for bad in [
        json!({"type": "deploy.started", "ok": true}),
        json!({"type": "deploy.finished", "ok": true, "head": commit('a'), "by": "owner", "reason": "", "env": "secret"}),
        json!({"type": "deploy.finished", "ok": "yes", "head": commit('a'), "by": "owner", "reason": ""}),
        json!({"type": "deploy.finished", "ok": true, "head": "HEAD", "by": "owner", "reason": ""}),
        json!({"type": "deploy.finished", "ok": true, "head": commit('a'), "by": "agent", "reason": ""}),
        json!({"type": "deploy.finished", "ok": false, "head": commit('a'), "by": "landing", "reason": "x".repeat(501)}),
        json!({"type": "deploy.finished", "ok": false, "head": commit('a'), "by": "landing"}),
    ] {
        assert!(store.deploy_record(&bad).is_err(), "{bad}");
    }
    let count: i64 = client.query_one("select count(*) from spawn_events where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'", &[]).unwrap().get(0);
    assert_eq!(count, 1);
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();

    let url = role_url_with_passfile(&schema_url(&schema), "spawn_supervisor", None).unwrap();
    let sup = PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
    let err = sup.deploy_record(&json!({"type": "deploy.finished", "ok": true, "head": commit('a'), "by": "owner", "reason": ""})).unwrap_err().to_string();
    assert!(
        err.contains("permission denied") || err.contains("may not record deploys"),
        "{err}"
    );
}

#[test]
fn owner_requests_queue_and_judging_counts_match_integrator_state() {
    let (store, schema) = store("deploy_requests_judging");
    let mut client = admin(&schema);
    let judging = || store.main_landing(SOURCE, &commit('a'), None).unwrap()["judging"].clone();
    assert_eq!(judging(), json!(0));

    // Pending owner push requests mirror source_pushes_pending per source.
    let m_src = store.mission_add("src", &json!([SOURCE]), "human").unwrap();
    store
        .mission_configure(m_src, Some("/scenarios"), "gate", None, None, &[])
        .unwrap();
    accepted_task(&store, ELSEWHERE);
    let ask = |src: &str, d: char| {
        let c = commit(d);
        store
            .source_push_request(
                src,
                &c,
                &format!("refs/spawn-owner/{c}"),
                &PushRequest {
                    gated: true,
                    urgent: false,
                    reason: None,
                },
            )
            .unwrap()
    };
    let pending = |src: &str, main: &str| -> Vec<Value> {
        let listed: Vec<Value> = store.main_landing(src, main, None).unwrap()["owner_requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["request"].clone())
            .collect();
        let queue: Vec<Value> = store
            .source_pushes_pending()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["source"] == src)
            .map(|r| r["request"].clone())
            .collect();
        assert_eq!(listed, queue);
        listed
    };
    let elsewhere = ask(ELSEWHERE, 'e');
    assert!(pending(SOURCE, &commit('a')).is_empty());
    let (r1, r2) = (ask(SOURCE, 'b'), ask(SOURCE, 'c'));
    assert_eq!(pending(SOURCE, &commit('a')), [json!(r1), json!(r2)]);
    control(
        &mut client,
        &json!({"type": "source.push_no_verdict", "request": r1, "reason": "fault", "judging": "0123456789abcdef"}),
    );
    assert_eq!(pending(SOURCE, &commit('a')), [json!(r1), json!(r2)]);
    control(
        &mut client,
        &json!({"type": "source.push_refused", "request": r1, "reason": "conflict"}),
    );
    assert_eq!(pending(SOURCE, &commit('a')), [json!(r2)]);
    control(
        &mut client,
        &json!({"type": "source.moved", "source": SOURCE, "from": commit('a'), "to": commit('c'), "request": r2, "by": "human", "verdict": "accepted"}),
    );
    assert!(pending(SOURCE, &commit('c')).is_empty());
    assert_eq!(pending(ELSEWHERE, &commit('a')), [json!(elsewhere)]);

    // Judging counts: gated reported + accepted, excluding ungated and landed.
    let t_gate = store
        .task_assign(m_src, "ephemeral", "w", "b", "default")
        .unwrap();
    store.task_delivered(t_gate, 1).unwrap();
    assert_eq!(judging(), json!(0));
    assert!(store.task_reported(t_gate, "done").unwrap());
    assert_eq!(judging(), json!(1));
    let acc = accepted_task(&store, SOURCE);
    assert_eq!(judging(), json!(2));

    let m_rev = store.mission_add("rev", &json!([SOURCE]), "human").unwrap();
    let t_rev = store
        .task_assign(m_rev, "ephemeral", "w", "b", "default")
        .unwrap();
    store.task_delivered(t_rev, 1).unwrap();
    assert!(store.task_reported(t_rev, "done").unwrap());
    store.task_review(t_rev, true, "", None).unwrap();
    assert_eq!(judging(), json!(2));

    let m_both = store
        .mission_add("both", &json!([SOURCE]), "human")
        .unwrap();
    store
        .mission_configure(m_both, Some("/scenarios"), "review", None, None, &[])
        .unwrap();
    let t_both = store
        .task_assign(m_both, "ephemeral", "w", "b", "default")
        .unwrap();
    store.task_delivered(t_both, 1).unwrap();
    assert!(store.task_reported(t_both, "done").unwrap());
    assert_eq!(judging(), json!(2));
    store.task_review(t_both, true, "", None).unwrap();
    assert_eq!(judging(), json!(3));

    store
        .integrator_record(
            &json!({"type": "task.landed", "id": acc, "from": commit('0'), "to": commit('a')}),
        )
        .unwrap();
    assert_eq!(judging(), json!(2));
}
