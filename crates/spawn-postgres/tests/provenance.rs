//! Universal file provenance contract matrix (PV1): idempotent schema & refold survival, RBAC,
//! append-only immutability, check constraints, read-back / idempotency / atomicity, and
//! cycle-safe / deep-diamond `prov_blast_radius` walks.

use std::time::{Duration, Instant};

use postgres::Client;
use serde_json::json;
use spawn_postgres::{
    ConnectOptions, PostgresStore, ProvAttributionSource, ProvBoundary, ProvChangeInput,
    ProvChangeKind, ProvDirection, ProvEdgeInput, ProvEdgeKind, ProvEntryClass, ProvEntryInput,
    ProvLink, role_url_with_passfile,
};

mod common;
use common::{admin, as_login, migrate_warnings, schema_url, store};

const TABLES: [&str; 3] = ["prov_changes", "prov_entries", "prov_edges"];

fn change(id: &str, rev: i32, agent: &str, at_ms: i64) -> ProvChangeInput {
    ProvChangeInput {
        change_id: id.into(),
        rev,
        kind: ProvChangeKind::Edit,
        domain: "code".into(),
        agent_id: agent.into(),
        execution_id: Some(format!("exec-{agent}")),
        task_id: Some(577),
        preset_id: Some("default".into()),
        model_label: Some("model-a".into()),
        transcript_ref: Some(format!("t/{id}.jsonl")),
        attributed: ProvAttributionSource::Host,
        base: format!("tree-{id}-{rev}-base"),
        result: format!("tree-{id}-{rev}-result"),
        boundary: ProvBoundary::Checkpoint,
        at_ms,
    }
}

fn entry(path: &str, after: &str) -> ProvEntryInput {
    ProvEntryInput {
        path: path.into(),
        before: None,
        after: Some(after.into()),
        size: Some(42),
        class: ProvEntryClass::Content,
        origin: None,
    }
}

fn edge(kind: ProvEdgeKind, dst: &str) -> ProvEdgeInput {
    ProvEdgeInput {
        kind,
        dst: dst.into(),
        detail: json!({}),
        at_ms: None,
    }
}

fn db_msg(err: &postgres::Error) -> String {
    err.as_db_error()
        .map_or_else(|| err.to_string(), |db| db.message().to_string())
}

fn count(client: &mut Client, table: &str) -> i64 {
    client
        .query_one(&format!("select count(*) from {table}"), &[])
        .unwrap()
        .get(0)
}

#[test]
fn provenance_schema_rbac_and_append_only_immutability() {
    let (store, schema) = store("prov_rbac_immut");
    let id = store
        .record_change(
            &change("c-1", 1, "a", 1_000),
            &[entry("src/a.rs", "ba")],
            &[edge(ProvEdgeKind::Used, "x")],
        )
        .unwrap();

    // Re-migrate + refold preserve rows and triggers.
    assert!(migrate_warnings(&schema).is_empty());
    store.migrate().unwrap();
    let mut client = admin(&schema);
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    for t in TABLES {
        assert_eq!(count(&mut client, t), 1);
    }
    let triggers: i64 = client.query_one("select count(*) from pg_trigger where tgrelid in ('prov_changes'::regclass,'prov_entries'::regclass,'prov_edges'::regclass) and not tgisinternal", &[]).unwrap().get(0);
    assert_eq!(triggers, 6);

    // Table & function privileges: reader SELECT only, others none.
    let (reader, sup, human) = (
        common::login(&schema, "spawn_reader"),
        common::login(&schema, "spawn_supervisor"),
        common::login(&schema, "spawn_human"),
    );
    for t in TABLES {
        for (role, can_sel) in [
            ("public", false),
            (reader.as_str(), true),
            (sup.as_str(), false),
            (human.as_str(), false),
        ] {
            for priv_ in ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
                let held: bool = client
                    .query_one(
                        "select has_table_privilege($1::text,$2::text,$3::text)",
                        &[&role, &t, &priv_],
                    )
                    .unwrap()
                    .get(0);
                assert_eq!(held, can_sel && priv_ == "SELECT", "{role} {priv_} {t}");
            }
        }
    }
    for login in ["spawn_reader", "spawn_supervisor"] {
        let url = role_url_with_passfile(&schema_url(&schema), login, None).unwrap();
        let s = PostgresStore::connect_with_options(&url, &ConnectOptions::default()).unwrap();
        assert!(
            s.record_change(&change("c-2", 1, "a", 2_000), &[], &[])
                .unwrap_err()
                .to_string()
                .contains("permission denied")
        );
    }
    let mut rdr = as_login(&schema, "spawn_reader");
    assert_eq!(
        rdr.query_one("select count(*) from prov_changes where id = $1", &[&id])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    assert!(
        db_msg(
            &rdr.execute(
                "insert into prov_edges (kind,src,dst,at_ms) values ('used',$1,'x',1)",
                &[&id]
            )
            .unwrap_err()
        )
        .contains("permission denied")
    );

    // Owner UPDATE / DELETE / TRUNCATE blocked by triggers.
    for stmt in [
        "update prov_changes set agent_id='z'",
        "delete from prov_changes",
        "truncate prov_changes cascade",
        "update prov_entries set after='z'",
        "delete from prov_entries",
        "truncate prov_entries",
        "update prov_edges set dst='z'",
        "delete from prov_edges",
        "truncate prov_edges",
    ] {
        let msg = db_msg(&client.batch_execute(stmt).unwrap_err());
        assert!(
            msg.contains("append-only") || msg.contains("provenance"),
            "{stmt}: {msg}"
        );
    }
}

#[test]
fn provenance_roundtrip_idempotency_atomicity_and_checks() {
    let (store, schema) = store("prov_roundtrip_checks");
    let mut client = admin(&schema);

    // Check constraints & malformed JSON rejected atomically.
    let good = json!({"change_id": "c-ok", "rev": 1, "kind": "edit", "domain": "code", "agent_id": "a", "base": "t0", "result": "t1", "boundary": "job", "at_ms": 1});
    let with = |k: &str, v: serde_json::Value| {
        let mut m = good.clone();
        m[k] = v;
        m
    };
    for (ch, en, ed) in [
        (with("kind", json!("rewrite")), json!([]), json!([])),
        (with("attributed", json!("guessed")), json!([]), json!([])),
        (with("boundary", json!("commit")), json!([]), json!([])),
        (with("id", json!("7")), json!([]), json!([])),
        (
            good.clone(),
            json!([{"path": "a", "class": "binary"}]),
            json!([]),
        ),
        (
            good.clone(),
            json!([]),
            json!([{"kind": "copied", "dst": "x"}]),
        ),
        (good.clone(), json!({}), json!([])),
    ] {
        assert!(
            client
                .query_one(
                    "select spawn_prov_record_change($1,$2,$3)",
                    &[&ch, &en, &ed]
                )
                .is_err()
        );
    }
    for bad in [
        ProvChangeInput {
            rev: 0,
            ..change("x", 1, "a", 1)
        },
        ProvChangeInput {
            change_id: String::new(),
            ..change("x", 1, "a", 1)
        },
        ProvChangeInput {
            base: String::new(),
            ..change("x", 1, "a", 1)
        },
    ] {
        assert!(
            store
                .record_change(&bad, &[], &[])
                .unwrap_err()
                .to_string()
                .contains("check constraint")
        );
    }
    let mut neg = entry("src/a.rs", "b");
    neg.size = Some(-1);
    assert!(
        store
            .record_change(&change("x", 1, "a", 1), &[neg], &[])
            .is_err()
    );
    assert_eq!(count(&mut client, "prov_changes"), 0);
    assert_provenance_roundtrip_and_atomicity(&store);
}

fn assert_provenance_roundtrip_and_atomicity(store: &PostgresStore) {
    // Roundtrip + reads by key/id/path/agent/execution + reordered idempotency + conflict/dangling/dup atomicity.
    let c1 = change("c-1", 1, "agent_a", 1_000);
    let entries = [
        entry("src/b.rs", "b1"),
        ProvEntryInput {
            path: "src/a.rs".into(),
            before: Some("a0".into()),
            after: None,
            size: None,
            class: ProvEntryClass::Mechanical,
            origin: None,
        },
    ];
    let edges = [
        ProvEdgeInput {
            kind: ProvEdgeKind::Used,
            dst: "spec".into(),
            detail: json!({"why": "spec"}),
            at_ms: Some(900),
        },
        edge(ProvEdgeKind::Includes, "c-0"),
    ];
    let id = store.record_change(&c1, &entries, &edges).unwrap();
    assert_eq!(store.prov_change("c-1", 1).unwrap().unwrap().id, id);
    assert_eq!(
        store.prov_change_by_id(id).unwrap().unwrap().change_id,
        "c-1"
    );
    assert_eq!(store.prov_entries(id).unwrap()[0].path, "src/a.rs");
    assert_eq!(store.prov_edges(id).unwrap()[1].at_ms, 1_000);
    assert_eq!(
        store
            .record_change(
                &c1,
                &[entries[1].clone(), entries[0].clone()],
                &[edges[1].clone(), edges[0].clone()]
            )
            .unwrap(),
        id
    );
    let mut conflict = c1.clone();
    conflict.agent_id = "agent_z".into();
    assert!(
        store
            .record_change(&conflict, &entries, &edges)
            .unwrap_err()
            .to_string()
            .contains("recorded already with different content")
    );

    let rev2 = store
        .record_change(
            &change("c-1", 2, "agent_a", 2_000),
            &[entry("src/b.rs", "b2")],
            &[],
        )
        .unwrap();
    assert_eq!(
        store
            .prov_changes_for_path("src/b.rs")
            .unwrap()
            .iter()
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        [id, rev2]
    );
    assert_eq!(store.prov_changes_for_agent("agent_a").unwrap().len(), 2);
    assert_eq!(
        store
            .prov_changes_for_execution("exec-agent_a")
            .unwrap()
            .len(),
        2
    );
    let mut bad_orig = entry("src/d.rs", "bd");
    bad_orig.origin = Some(id + 999);
    assert!(
        store
            .record_change(&change("c-4", 1, "a", 4_000), &[bad_orig], &[])
            .is_err()
    );
    assert!(
        store
            .record_change(
                &change("c-5", 1, "a", 5_000),
                &[entry("src/e.rs", "x"), entry("src/e.rs", "y")],
                &[]
            )
            .is_err()
    );
    assert_eq!(store.prov_change("c-4", 1).unwrap(), None);
    assert_eq!(store.prov_change("c-5", 1).unwrap(), None);
}

#[test]
fn provenance_blast_radius_cycles_clique_and_deep_diamonds() {
    let (store, _schema) = store("prov_blast");
    let ch_a = store
        .record_change(
            &change("A", 1, "a", 1),
            &[entry("a.rs", "ba")],
            &[edge(ProvEdgeKind::Used, "B")],
        )
        .unwrap();
    let ch_b = store
        .record_change(
            &change("B", 1, "b", 2),
            &[entry("b.rs", "bb")],
            &[edge(ProvEdgeKind::Used, "A")],
        )
        .unwrap();
    let ch_c = store
        .record_change(
            &change("C", 1, "c", 3),
            &[entry("c.rs", "bc")],
            &[
                edge(ProvEdgeKind::Includes, "bb"),
                edge(ProvEdgeKind::Supersedes, "C"),
            ],
        )
        .unwrap();
    let mut back = entry("c.rs", "bc");
    back.origin = Some(ch_c);
    let d_in = change("D", 1, "d", 4);
    let d_tree = d_in.result.clone();
    let ch_d = store.record_change(&d_in, &[back], &[]).unwrap();
    let ch_e = store
        .record_change(
            &change("E", 1, "e", 5),
            &[],
            &[edge(ProvEdgeKind::Redacts, &d_tree)],
        )
        .unwrap();

    let fwd = store
        .prov_blast_radius(ch_a, ProvDirection::Forward, 32)
        .unwrap();
    let summary: Vec<_> = fwd.iter().map(|n| (n.id, n.depth, n.via)).collect();
    assert_eq!(
        summary,
        [
            (ch_b, 1, ProvLink::Edge(ProvEdgeKind::Used)),
            (ch_c, 2, ProvLink::Edge(ProvEdgeKind::Includes)),
            (ch_d, 3, ProvLink::Origin),
            (ch_e, 4, ProvLink::Edge(ProvEdgeKind::Redacts))
        ]
    );
    let bwd = store
        .prov_blast_radius(ch_e, ProvDirection::Backward, 32)
        .unwrap();
    assert_eq!(
        bwd.iter().map(|n| n.id).collect::<Vec<_>>(),
        [ch_d, ch_c, ch_b, ch_a]
    );
    assert_eq!(
        store
            .prov_blast_radius(ch_a, ProvDirection::Forward, 2)
            .unwrap()
            .len(),
        2
    );
    assert!(
        store
            .prov_blast_radius(ch_a, ProvDirection::Forward, 0)
            .unwrap()
            .is_empty()
    );
    assert_clique_and_diamond_walks(&store);
}

fn assert_clique_and_diamond_walks(store: &PostgresStore) {
    // Dense 12-clique & 32-layer diamond finish well under 2s without exponential blowup.
    let names: Vec<_> = (0..12).map(|n| format!("N{n}")).collect();
    let clique: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let es: Vec<_> = names.iter().map(|o| edge(ProvEdgeKind::Used, o)).collect();
            store
                .record_change(
                    &change(n, 1, "n", i64::try_from(100 + i).unwrap()),
                    &[],
                    &es,
                )
                .unwrap()
        })
        .collect();
    let t0 = Instant::now();
    let cr = store
        .prov_blast_radius(clique[0], ProvDirection::Forward, u16::MAX)
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(2) && cr.len() == 11 && cr.iter().all(|n| n.depth == 1)
    );

    let mut tops = vec![
        store
            .record_change(&change("T0", 1, "d", 200), &[], &[])
            .unwrap(),
    ];
    for i in 1..=32 {
        let prev = format!("T{}", i - 1);
        let (l, r) = (format!("L{i}"), format!("R{i}"));
        let ts = i64::from(200 + i * 3);
        store
            .record_change(
                &change(&l, 1, "d", ts),
                &[],
                &[edge(ProvEdgeKind::Used, &prev)],
            )
            .unwrap();
        store
            .record_change(
                &change(&r, 1, "d", ts + 1),
                &[],
                &[edge(ProvEdgeKind::Used, &prev)],
            )
            .unwrap();
        tops.push(
            store
                .record_change(
                    &change(&format!("T{i}"), 1, "d", ts + 2),
                    &[],
                    &[edge(ProvEdgeKind::Used, &l), edge(ProvEdgeKind::Used, &r)],
                )
                .unwrap(),
        );
    }
    let t1 = Instant::now();
    let dr = store
        .prov_blast_radius(tops[0], ProvDirection::Forward, u16::MAX)
        .unwrap();
    assert!(t1.elapsed() < Duration::from_secs(2) && dr.len() == 96);
    assert_eq!(
        store
            .prov_blast_radius(tops[32], ProvDirection::Backward, u16::MAX)
            .unwrap()
            .len(),
        96
    );
}
