//! Perf Slice P3: the `/api/features` sibling read must be exact after the
//! duplicate `mission_rows!` query is removed.
//!
//! `read_map` already holds every open/active feature mission as a full
//! row (`feature_missions`); it now fetches only the source-sharing
//! siblings *outside* that page (`source_missions(sources, exclude_ids)`),
//! as a lean landed-only projection. These tests pin the three cases the
//! truncation contract turns on, against a real disposable Postgres:
//!
//! 1. an open mission with no siblings fetches zero extra rows;
//! 2. an open mission plus a closed/dropped sibling with landed tasks and a
//!    `source.moved` edge keeps the sibling's landed tasks and peer id;
//! 3. `?mission=<id>` / `?limit=1` must still pull in *another open* mission
//!    sharing the source (excluding page ids, not open state).
//!
//! The stream view is also compared field-for-field against the all-lean
//! fetch (`exclude_ids = []`): every key `verify_mission_tasks_crypto` reads
//! from a landed task must be identical whether the mission arrived as a
//! full page row or as a lean sibling row.

#![cfg(test)]

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::{TestSchema, test_connect_options};

use super::super::answer::shared_stream;
use super::read_map;

const SRC: &str = "/p3/shared.git";

struct Harness {
    _schema: TestSchema,
    store: PostgresStore,
    client: postgres::Client,
}

fn harness(tag: &str) -> Harness {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = TestSchema::new(tag);
    let store =
        PostgresStore::connect_in_schema_with_options(&url, &schema, &test_connect_options())
            .expect("connect and migrate schema");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let client = postgres::Client::connect(&owner_url, postgres::NoTls).expect("owner client");
    Harness {
        _schema: schema,
        store,
        client,
    }
}

fn record(client: &mut postgres::Client, value: &Value) {
    client
        .query_one("select spawn_control_record($1)", &[value])
        .expect("a control record");
}

/// Assign and land a task with deterministic ids/commits and a
/// `task.landed` control record (so `landed_seq` is populated).
fn landed_task(client: &mut postgres::Client, mission: i64, task: i64, objective: i64) {
    record(
        client,
        &json!({"type": "task.assigned", "id": task, "mission_id": mission,
               "kind": "ephemeral", "created_by": "human",
               "agent_id": format!("agent_{task}"), "session_id": format!("session_{task}"),
               "objective": objective, "brief": format!("task {task}")}),
    );
    record(
        client,
        &json!({"type": "task.landed", "id": task,
               "from": "a".repeat(40), "to": format!("{:040x}", task)}),
    );
}

/// Exactly the landed-task keys the proof stream consumes, projected so a
/// full page row and a lean sibling row can be compared fairly.
fn consumed_task(task: &Value) -> Value {
    let chain = match task.get("chain").and_then(Value::as_object) {
        Some(chain) => json!({
            "contract_digest": chain.get("contract_digest"),
            "base_commit": chain.get("base_commit"),
            "handoff_digest": chain.get("handoff_digest"),
            "commit": chain.get("commit"),
            "touched": chain.get("touched"),
            "gate_verdict": chain.get("gate_verdict"),
            "verifier_digest": chain.get("verifier_digest"),
        }),
        None => Value::Null,
    };
    json!({
        "id": task.get("id"),
        "state": task.get("state"),
        "objective": task.get("objective"),
        "base": task.get("base"),
        "candidate": task.get("candidate"),
        "updated_at_ms": task.get("updated_at_ms"),
        "landed_seq": task.get("landed_seq"),
        "chain": chain,
    })
}

fn consumed_landed(
    stream: &(Vec<&Value>, &[spawn_postgres::SourceMovedEdge], Vec<i64>),
) -> Vec<Value> {
    let mut tasks: Vec<Value> = stream.0.iter().map(|task| consumed_task(task)).collect();
    tasks.sort_by_key(|task| task["id"].as_i64().unwrap_or(i64::MAX));
    tasks
}

#[test]
fn solo_open_mission_fetches_zero_extra_sibling_rows() {
    let mut h = harness("perf_p3_solo");
    let source = "/p3/solo.git";
    let mission = h
        .store
        .mission_add("Solo open", &json!([source]), "human")
        .expect("mission");
    landed_task(&mut h.client, mission, 7101, 1);

    // Nothing else shares the source: excluding the loaded id leaves zero
    // extra rows (the optimization's no-sibling fast path).
    let extra = h
        .store
        .source_missions(&[source], &[mission])
        .expect("extra siblings");
    assert_eq!(extra, json!([]), "{extra}");

    let map = read_map(&h.store, None, 50).expect("read_map");
    assert_eq!(map["missions"].as_array().expect("missions").len(), 1);
    assert_eq!(map["missions"][0]["id"], mission);
}

#[test]
fn closed_sibling_landed_tasks_and_moves_survive_the_lean_fetch() {
    let mut h = harness("perf_p3_closed_sibling");
    let open = h
        .store
        .mission_add("Open", &json!([SRC]), "human")
        .expect("open");
    let closed = h
        .store
        .mission_add("Dropped", &json!([SRC]), "human")
        .expect("closed");
    landed_task(&mut h.client, open, 7201, 1);
    landed_task(&mut h.client, closed, 7211, 2);
    landed_task(&mut h.client, closed, 7212, 2);
    h.store
        .mission_close(closed, "done", "shipped")
        .expect("close");
    h.store
        .source_moved(SRC, &"a".repeat(40), &"b".repeat(40))
        .expect("moved");

    // The page holds only the open mission; the closed sibling is the one
    // lean extra row, with only its two landed tasks.
    let extra = h.store.source_missions(&[SRC], &[open]).expect("extra");
    let ids: Vec<i64> = extra
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![closed]);
    let closed_row = &extra[0];
    assert_eq!(closed_row["sources"], json!([SRC]));
    let task_ids: Vec<i64> = closed_row["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_i64().unwrap())
        .collect();
    assert_eq!(task_ids, vec![7212, 7211], "newest-first task order");
    for task in closed_row["tasks"].as_array().unwrap() {
        assert_eq!(task["state"], "landed");
        assert!(task["landed_seq"].as_i64().is_some(), "{task}");
        assert!(task.get("gates").is_none());
    }

    // End-to-end map: only the open mission is a page row, but the closed
    // sibling's landings are in its proof stream.
    let map = read_map(&h.store, None, 50).expect("read_map");
    let page_ids: Vec<i64> = map["missions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(page_ids, vec![open]);

    // Stream equivalence: the production assembly (full page row + lean
    // extra) vs an all-lean fetch must expose identical consumed landings
    // and the same peers/moves for the open mission.
    let moves = h.store.source_moved_transitions(&[SRC]).expect("moves");
    let page = crate::serve::feature_missions(&h.store).expect("page");
    let page_ids: Vec<i64> = page.iter().filter_map(|m| m["id"].as_i64()).collect();
    let lean_extra = h
        .store
        .source_missions(&[SRC], &page_ids)
        .expect("lean extra");
    let combined: Vec<&Value> = page
        .iter()
        .chain(lean_extra.as_array().into_iter().flatten())
        .collect();
    let open_value = page
        .iter()
        .find(|m| m["id"].as_i64() == Some(open))
        .expect("open page row");
    let new_stream = shared_stream(open_value, &combined, &moves).expect("stream");
    let all_lean = h.store.source_missions(&[SRC], &[]).expect("all lean");
    let all_lean_rows: Vec<&Value> = all_lean.as_array().unwrap().iter().collect();
    let ref_stream = shared_stream(open_value, &all_lean_rows, &moves).expect("ref stream");

    assert_eq!(
        new_stream.2,
        vec![open, closed],
        "peers preserve closed sibling"
    );
    assert_eq!(ref_stream.2, new_stream.2);
    assert_eq!(consumed_landed(&new_stream), consumed_landed(&ref_stream));
    let landed_ids: Vec<i64> = new_stream
        .0
        .iter()
        .map(|t| t["id"].as_i64().unwrap())
        .collect();
    assert!(landed_ids.contains(&7211) && landed_ids.contains(&7212));
    assert!(landed_ids.contains(&7201));
}

#[test]
fn mission_filter_and_limit_keep_an_open_peer_via_exclude_ids() {
    let mut h = harness("perf_p3_peer_filter");
    let peer_source = "/p3/peer.git";
    let wanted = h
        .store
        .mission_add("Wanted", &json!([peer_source]), "human")
        .expect("wanted");
    let peer = h
        .store
        .mission_add("Other open", &json!([peer_source]), "human")
        .expect("peer");
    landed_task(&mut h.client, wanted, 7301, 1);
    landed_task(&mut h.client, peer, 7311, 2);

    // `?mission=<wanted>`: the page retains only `wanted`, so exclude_ids
    // is just [wanted]; the other OPEN mission must still be fetched.
    let map = read_map(&h.store, Some(wanted), 50).expect("filtered read_map");
    assert_eq!(map["missions"].as_array().unwrap().len(), 1);
    assert_eq!(map["missions"][0]["id"], wanted);

    let moves = h
        .store
        .source_moved_transitions(&[peer_source])
        .expect("moves");
    let page = crate::serve::feature_missions(&h.store).expect("page");
    let filtered: Vec<Value> = page
        .into_iter()
        .filter(|m| m["id"].as_i64() == Some(wanted))
        .collect();
    let exclude: Vec<i64> = filtered.iter().filter_map(|m| m["id"].as_i64()).collect();
    let extra = h
        .store
        .source_missions(&[peer_source], &exclude)
        .expect("peer extra");
    let extra_ids: Vec<i64> = extra
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(extra_ids, vec![peer], "open peer is not skipped by state");

    let combined: Vec<&Value> = filtered
        .iter()
        .chain(extra.as_array().into_iter().flatten())
        .collect();
    let wanted_value = &filtered[0];
    let stream = shared_stream(wanted_value, &combined, &moves).expect("stream");
    assert_eq!(stream.2, vec![wanted, peer], "peers include the open peer");
    let landed_ids: Vec<i64> = stream.0.iter().map(|t| t["id"].as_i64().unwrap()).collect();
    assert!(
        landed_ids.contains(&7311),
        "the peer's landed task must survive: {landed_ids:?}"
    );

    // `?limit=1` truncates the full page the same way: only the lowest id is
    // loaded, the other open mission is still an extra sibling.
    let limited = read_map(&h.store, None, 1).expect("limited read_map");
    let limited_ids: Vec<i64> = limited["missions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(limited_ids.len(), 1);
    let loaded = limited_ids[0];
    let extra_limit = h
        .store
        .source_missions(&[peer_source], &[loaded])
        .expect("limit extra");
    let extra_limit_ids: Vec<i64> = extra_limit
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    // The truncated-away open peer is still fetched (not skipped as "open").
    assert_eq!(extra_limit_ids, vec![peer]);
}

#[test]
fn lower_id_closed_sibling_keeps_id_sorted_peer_order() {
    let mut h = harness("perf_p3_order");
    let source = "/p3/order.git";
    // Create the closed sibling first so its id is LOWER than the open page
    // mission. The page+extra concatenation would otherwise put the higher
    // open id first; the old aggregate was globally id ordered.
    let closed = h
        .store
        .mission_add("Old dropped", &json!([source]), "human")
        .expect("closed");
    h.store
        .mission_close(closed, "done", "shipped")
        .expect("close");
    let open = h
        .store
        .mission_add("New open", &json!([source]), "human")
        .expect("open");
    landed_task(&mut h.client, closed, 7411, 2);
    landed_task(&mut h.client, open, 7401, 1);

    let moves = h.store.source_moved_transitions(&[source]).expect("moves");
    let page = crate::serve::feature_missions(&h.store).expect("page");
    let page_ids: Vec<i64> = page.iter().filter_map(|m| m["id"].as_i64()).collect();
    let extra = h
        .store
        .source_missions(&[source], &page_ids)
        .expect("extra");
    // Deliberately assemble in read_map's page-then-extra order (unsorted).
    let combined: Vec<&Value> = page
        .iter()
        .chain(extra.as_array().into_iter().flatten())
        .collect();
    let open_value = page
        .iter()
        .find(|m| m["id"].as_i64() == Some(open))
        .expect("open row");
    let stream = shared_stream(open_value, &combined, &moves).expect("stream");
    assert_eq!(stream.2, vec![closed, open], "peers restored to id order");

    // End-to-end read still succeeds and names the single open page row.
    let map = read_map(&h.store, None, 50).expect("read_map");
    assert_eq!(map["missions"].as_array().unwrap().len(), 1);
    assert_eq!(map["missions"][0]["id"], open);
}
