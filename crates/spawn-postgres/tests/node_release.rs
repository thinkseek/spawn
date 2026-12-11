//! Issue #350 — the control-plane half of fleet node auto-upgrade, ledger
//! side: the singleton `spawn_node_release` row with its owner-only setter
//! and clear, the reader-only grant, and the `spawn_node_gw_beat` offer
//! state machine (platform match, SHA difference, strictly-one-at-a-time
//! `upgrading` halt, per-sequence `rolled_back` halt, monotonic sequence
//! re-offer after a new publish, and no offer after clear).
//!
//! Every case gets a schema of its own via [`common::store`]; a real
//! PostgreSQL 16 is required (`SPAWN_TEST_DATABASE_URL`), as for the rest
//! of this crate's integration suite.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};
use std::thread;

use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_postgres::{NodeEnroll, NodeUpgradeReason, NodeUpgradeState, PostgresStore};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// A 40-hex release build SHA (a real commit length).
const TARGET_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const NEW_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn boot(counter: u64) -> String {
    format!("{counter:016x}8796a5b4c3d2e1f0")
}

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

fn assets_amd_arm() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("linux/amd64".to_string(), digest('a')),
        ("linux/arm64".to_string(), digest('b')),
    ])
}

/// Enroll `name` with a spec carrying the platform labels the offer rule
/// reads (`spawn_node_platform(spec -> 'labels')`); returns the node id.
fn enroll_labeled(store: &PostgresStore, name: &str, seed: u8, labels: &[&str]) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(100); 32];
    store
        .node_enroll_token(name, None, &token, 600_000)
        .expect("an enrollment token");
    let spec = json!({"v": 1, "name": name, "labels": labels});
    let enrolled = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll");
    assert!(enrolled.committed, "enroll committed: {}", enrolled.answer);
    enrolled.answer["node_id"]
        .as_str()
        .expect("a node id")
        .to_string()
}

/// A minimal valid beat, optionally with the node's reported build SHA and
/// an `upgrade` block.
fn beat_body(build_sha: Option<&str>, upgrade: Option<Value>) -> Value {
    let mut body = json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": 1, "total": 4}},
        "tmpfs_budget_mb": {"free": 1, "total": 2},
        "leases": [],
        "lease_results_pending": [],
        "warm_bases": [],
        "edge": "timer"
    });
    if let Some(sha) = build_sha {
        body["build_sha"] = json!(sha);
    }
    if let Some(upgrade) = upgrade {
        body["upgrade"] = upgrade;
    }
    body
}

/// Send one committed beat through the typed store and return its answer.
fn beat(store: &PostgresStore, node_id: &str, seq: i64, body: &Value) -> Value {
    store
        .node_gw_beat(node_id, &boot(1), seq, body, |_| true)
        .expect("a committed beat")
        .answer
}

#[test]
fn release_row_set_get_clear_and_the_sequence_never_reuses() {
    let (store, _schema) = common::store("nr_store");

    assert!(store.node_release().unwrap().is_none(), "no release yet");

    let assets = assets_amd_arm();
    let rel = store
        .set_node_release("v0.7.0", TARGET_SHA, &assets)
        .expect("first publish");
    assert_eq!(rel.seq, 1);
    assert_eq!(rel.tag, "v0.7.0");
    assert_eq!(rel.build_sha, TARGET_SHA);
    assert_eq!(rel.assets, assets);

    let got = store.node_release().unwrap().expect("the row");
    assert_eq!(got, rel);

    // Replacing the singleton bumps the monotonic sequence; still one row.
    let amd_only = BTreeMap::from([("linux/amd64".to_string(), digest('c'))]);
    let rel2 = store
        .set_node_release("v0.7.1", NEW_SHA, &amd_only)
        .expect("second publish");
    assert_eq!(rel2.seq, 2);
    let got2 = store.node_release().unwrap().expect("the row");
    assert_eq!(got2.tag, "v0.7.1");
    assert_eq!(got2.assets, amd_only);

    assert_eq!(store.clear_node_release().unwrap(), Some(2));
    assert!(store.node_release().unwrap().is_none());
    // Clearing with no row is a clean no-op returning null seq.
    assert_eq!(store.clear_node_release().unwrap(), None);

    // The sequence is NOT reset by clear: the next publish is seq 3. This
    // is what keeps a stale `rolled_back` beat naming seq 1/2 from halting
    // the new release (the offer rule matches rollback seq to the live seq).
    let rel3 = store
        .set_node_release("v0.8.0", TARGET_SHA, &assets)
        .expect("third publish after clear");
    assert_eq!(rel3.seq, 3);

    // Local validation fails before the SQL function (and its nextval).
    let bad_inputs: Vec<(&str, &str, BTreeMap<String, String>)> = vec![
        ("bad tag!", TARGET_SHA, assets_amd_arm()),
        ("v1", "ZZZ", assets_amd_arm()),
        ("v1", "abc", assets_amd_arm()),
        ("v1", TARGET_SHA, BTreeMap::new()),
    ];
    for (tag, sha, map) in &bad_inputs {
        assert!(
            store.set_node_release(tag, sha, map).is_err(),
            "reject tag={tag:?} sha={sha:?}"
        );
    }
    let mut bad_digest = assets_amd_arm();
    bad_digest.insert("linux/amd64".to_string(), "sha256:short".to_string());
    assert!(
        store
            .set_node_release("v1", TARGET_SHA, &bad_digest)
            .is_err()
    );

    let mut bad_platform = assets_amd_arm();
    bad_platform.insert("linux".to_string(), digest('a'));
    assert!(
        store
            .set_node_release("v1", TARGET_SHA, &bad_platform)
            .is_err()
    );

    let mut too_many = BTreeMap::new();
    for n in 0..17u8 {
        too_many.insert(format!("linux/arch{n}"), digest('a'));
    }
    assert!(store.set_node_release("v1", TARGET_SHA, &too_many).is_err());

    // None of the rejected publishes advanced the sequence.
    assert_eq!(store.node_release().unwrap().expect("still seq 3").seq, 3);
}

#[test]
fn release_setter_is_owner_only_and_the_reader_may_select() {
    let (store, schema) = common::store("nr_authz");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish");

    let mut admin = common::admin(&schema);
    let gateway_role = common::login(&schema, "spawn_node_gateway");
    let reader_role = common::login(&schema, "spawn_reader");

    let gateway_may_set: bool = admin
        .query_one(
            "select has_function_privilege($1, \
             'spawn_node_set_release(text, text, jsonb)', 'execute')",
            &[&gateway_role],
        )
        .unwrap()
        .get(0);
    assert!(!gateway_may_set, "gateway must not execute the setter");
    let gateway_may_clear: bool = admin
        .query_one(
            "select has_function_privilege($1, 'spawn_node_clear_release()', 'execute')",
            &[&gateway_role],
        )
        .unwrap()
        .get(0);
    assert!(!gateway_may_clear);
    let gateway_may_select_table: bool = admin
        .query_one(
            "select has_table_privilege($1, 'spawn_node_release', 'select')",
            &[&gateway_role],
        )
        .unwrap()
        .get(0);
    assert!(!gateway_may_select_table, "gateway has no table grant");

    let reader_may_select: bool = admin
        .query_one(
            "select has_table_privilege($1, 'spawn_node_release', 'select')",
            &[&reader_role],
        )
        .unwrap()
        .get(0);
    assert!(reader_may_select, "the reader gets SELECT on the ledger");
    let reader_may_set: bool = admin
        .query_one(
            "select has_function_privilege($1, \
             'spawn_node_set_release(text, text, jsonb)', 'execute')",
            &[&reader_role],
        )
        .unwrap()
        .get(0);
    assert!(!reader_may_set);

    // Live gateway login: the owner-only setter is refused with 42501.
    // The assets bind as `serde_json::Value` (the JSONB ToSql impl), as
    // the typed store binds it.
    let mut gateway = common::as_login(&schema, "spawn_node_gateway");
    let assets_value = json!({"linux/amd64": digest('a')});
    let error = gateway
        .query_one(
            "select spawn_node_set_release('v1', $1, $2)",
            &[&TARGET_SHA, &assets_value],
        )
        .expect_err("the gateway login must not set a release");
    assert_eq!(
        error.code(),
        Some(&SqlState::INSUFFICIENT_PRIVILEGE),
        "gateway setter denial: {error}"
    );
    let clear_error = gateway
        .query_one("select spawn_node_clear_release()", &[])
        .expect_err("the gateway login must not clear a release");
    assert_eq!(clear_error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));

    // The reader login reads the row but cannot write it.
    let mut reader = common::as_login(&schema, "spawn_reader");
    let tag: String = reader
        .query_one("select tag from spawn_node_release where id = 1", &[])
        .unwrap()
        .get(0);
    assert_eq!(tag, "v0.7.0");
    let reader_error = reader
        .query_one(
            "select spawn_node_set_release('v2', $1, $2)",
            &[&NEW_SHA, &assets_value],
        )
        .expect_err("the reader login must not set a release");
    assert_eq!(reader_error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
}

#[test]
fn gw_beat_offer_runs_the_one_at_a_time_state_machine() {
    let (store, _schema) = common::store("nr_offer");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");

    let amd = enroll_labeled(&store, "nr-amd64", 1, &["os:linux", "arch:x86_64"]);
    let arm = enroll_labeled(&store, "nr-arm64", 2, &["os:linux", "arch:aarch64"]);
    // freebsd/amd64 is not a release platform `spawn_node_platform` maps
    // (only linux/amd64, linux/arm64 and darwin/arm64), so the offer never
    // matches even with an amd64 asset present.
    let freebsd = enroll_labeled(&store, "nr-freebsd", 3, &["os:freebsd", "arch:amd64"]);

    let zero_sha = "0".repeat(40);

    // (a)+(b): an active release with an asset for linux/amd64 and a
    // reported SHA that differs -> the offer carries the ledger object.
    let answer = beat(&store, &amd, 1, &beat_body(Some(zero_sha.as_str()), None));
    let offer = answer.get("release").expect("amd64 behind gets an offer");
    assert_eq!(offer["seq"], 1);
    assert_eq!(offer["tag"], "v0.7.0");
    assert_eq!(offer["build_sha"], TARGET_SHA);
    assert_eq!(offer["assets"]["linux/amd64"], digest('a'));
    assert_eq!(offer["assets"]["linux/arm64"], digest('b'));

    // The node already reports the target SHA (exact match) -> no key.
    let answer = beat(&store, &amd, 2, &beat_body(Some(TARGET_SHA), None));
    assert!(
        answer.get("release").is_none(),
        "matching build_sha must not be offered: {answer}"
    );

    // A genuinely unsupported platform (freebsd/amd64 maps to no canonical
    // key) -> no offer, even though the release carries linux/amd64.
    let answer = beat(
        &store,
        &freebsd,
        1,
        &beat_body(Some(zero_sha.as_str()), None),
    );
    assert!(
        answer.get("release").is_none(),
        "an unsupported platform must not be offered: {answer}"
    );

    // (c) The arm64 node reports `upgrading` for seq 1: its own beat gets
    // no offer, and the fleet-wide halt stops the amd64 offer too (strictly
    // one upgrade at a time).
    let upgrading = json!({"seq": 1, "state": "upgrading", "build_sha": TARGET_SHA});
    let answer = beat(
        &store,
        &arm,
        1,
        &beat_body(Some(zero_sha.as_str()), Some(upgrading)),
    );
    assert!(
        answer.get("release").is_none(),
        "the upgrading node's own beat must not receive an offer: {answer}"
    );
    let answer = beat(&store, &amd, 3, &beat_body(Some(zero_sha.as_str()), None));
    assert!(
        answer.get("release").is_none(),
        "a fleet-wide upgrading node halts every offer: {answer}"
    );

    // The typed v1 projection exposes the cleaned upgrade block.
    let arm_row = store
        .node_v1("nr-arm64")
        .unwrap()
        .expect("the arm node row");
    let upgrade = arm_row.upgrade.expect("the upgrade block is projected");
    assert_eq!(upgrade.seq, 1);
    assert_eq!(upgrade.state, NodeUpgradeState::Upgrading);
    assert_eq!(upgrade.build_sha, TARGET_SHA);
    assert!(upgrade.reason.is_none());

    // (d) The arm64 node rolls back seq 1 with a closed reason: the seq-1
    // offer stays halted fleet-wide.
    let rolled_back = json!({
        "seq": 1,
        "state": "rolled_back",
        "build_sha": TARGET_SHA,
        "reason": "verify_failed"
    });
    beat(
        &store,
        &arm,
        2,
        &beat_body(Some(zero_sha.as_str()), Some(rolled_back)),
    );
    let answer = beat(&store, &amd, 4, &beat_body(Some(zero_sha.as_str()), None));
    assert!(
        answer.get("release").is_none(),
        "a rolled_back beat for the live seq halts that release: {answer}"
    );
    let arm_row = store.node_v1("nr-arm64").unwrap().unwrap();
    let upgrade = arm_row.upgrade.expect("rollback projected");
    assert_eq!(upgrade.state, NodeUpgradeState::RolledBack);
    assert_eq!(upgrade.reason, Some(NodeUpgradeReason::VerifyFailed));
    assert_eq!(upgrade.reason.unwrap().human(), "verify failed");

    // A new publish gets a fresh monotonic seq (2); the stale seq-1
    // rollback no longer matches r.seq, so the amd64 offer returns.
    let amd_only = BTreeMap::from([("linux/amd64".to_string(), digest('c'))]);
    store
        .set_node_release("v0.7.1", NEW_SHA, &amd_only)
        .expect("publish seq 2");
    let answer = beat(&store, &amd, 5, &beat_body(Some(zero_sha.as_str()), None));
    let offer = answer
        .get("release")
        .expect("the new seq re-offers past the stale rollback");
    assert_eq!(offer["seq"], 2);
    assert_eq!(offer["tag"], "v0.7.1");
    assert_eq!(offer["assets"]["linux/amd64"], digest('c'));
    assert!(
        offer["assets"].get("linux/arm64").is_none(),
        "the new release carries only its published assets"
    );

    // `release off` removes the offer entirely.
    store.clear_node_release().unwrap();
    let answer = beat(&store, &amd, 6, &beat_body(Some(zero_sha.as_str()), None));
    assert!(
        answer.get("release").is_none(),
        "a cleared release offers nothing: {answer}"
    );
}

#[test]
fn spawn_node_platform_maps_every_darwin_arm64_label_pair() {
    let (_store, schema) = common::store("nr_platform_darwin");
    let mut admin = common::admin(&schema);
    let mut platform = |labels: &[&str]| -> Option<String> {
        let value = json!(labels);
        admin
            .query_one("select spawn_node_platform($1)", &[&value])
            .unwrap()
            .get(0)
    };
    // Both OS markers combined with every accepted arch marker.
    for os in ["darwin", "os:darwin"] {
        for arch in ["arm64", "aarch64", "arch:arm64", "arch:aarch64"] {
            assert_eq!(
                platform(&[os, arch]).as_deref(),
                Some("darwin/arm64"),
                "{os} + {arch}"
            );
        }
    }
    // Order does not matter and unrelated markers may ride along.
    assert_eq!(
        platform(&["arch:aarch64", "x86_64", "os:darwin", "edge:timer"]).as_deref(),
        Some("darwin/arm64")
    );
    // A darwin node with an x86_64 arch marker is not darwin/arm64 (and the
    // function currently maps no darwin/amd64 key).
    assert_eq!(platform(&["os:darwin", "arch:amd64"]).as_deref(), None);
    // A non-array / empty label set maps to null.
    assert_eq!(platform(&[]).as_deref(), None);
}

#[test]
fn gw_beat_offers_darwin_arm64_when_the_release_carries_its_asset() {
    let (store, _schema) = common::store("nr_darwin_match");
    let mut assets = assets_amd_arm();
    assets.insert("darwin/arm64".to_string(), digest('d'));
    store
        .set_node_release("v0.8.0", TARGET_SHA, &assets)
        .expect("publish with the darwin asset");

    let darwin = enroll_labeled(&store, "nr-darwin-ok", 4, &["os:darwin", "arch:arm64"]);
    let answer = beat(
        &store,
        &darwin,
        1,
        &beat_body(Some("0".repeat(40).as_str()), None),
    );
    let offer = answer
        .get("release")
        .expect("a darwin/arm64 node is offered");
    assert_eq!(offer["seq"], 1);
    assert_eq!(offer["assets"]["darwin/arm64"], digest('d'));
    assert_eq!(offer["assets"]["linux/amd64"], digest('a'));

    // A release with no darwin asset does not offer the darwin node. Use a
    // fresh schema so the one-at-a-time offer slot cannot carry over.
    let (linux_only, _schema2) = common::store("nr_darwin_missing");
    linux_only
        .set_node_release("v0.8.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish linux-only");
    let darwin2 = enroll_labeled(&linux_only, "nr-darwin-no-asset", 5, &["darwin", "aarch64"]);
    let answer = beat(
        &linux_only,
        &darwin2,
        1,
        &beat_body(Some("0".repeat(40).as_str()), None),
    );
    assert!(
        answer.get("release").is_none(),
        "darwin/arm64 without a matching asset is not offered: {answer}"
    );
}

#[test]
fn node_v1_projection_fail_closed_on_malformed_upgrade_blocks() {
    let (store, schema) = common::store("nr_proj");
    let node = enroll_labeled(&store, "nr-bad-up", 7, &["os:linux", "arch:x86_64"]);
    beat(
        &store,
        &node,
        1,
        &beat_body(Some("0".repeat(40).as_str()), None),
    );

    let mut admin = common::admin(&schema);
    let mut set_beat = |sql_beat: &str| {
        admin
            .batch_execute(&format!(
                "update spawn_node_state set beat = '{sql_beat}'::jsonb where name = 'nr-bad-up'"
            ))
            .expect("write the beat");
    };

    // Seq above the 2^53-1 bound -> the strict projection drops the block.
    set_beat(
        r#"{"upgrade":{"seq":9007199254740992,"state":"upgrading","build_sha":"0123456789abcdef"}}"#,
    );
    assert!(
        store
            .node_v1("nr-bad-up")
            .unwrap()
            .unwrap()
            .upgrade
            .is_none(),
        "over-max seq must project to no upgrade"
    );

    // Unknown state word.
    set_beat(r#"{"upgrade":{"seq":1,"state":"weird","build_sha":"0123456789abcdef"}}"#);
    assert!(
        store
            .node_v1("nr-bad-up")
            .unwrap()
            .unwrap()
            .upgrade
            .is_none()
    );

    // Bad build SHA.
    set_beat(r#"{"upgrade":{"seq":1,"state":"upgrading","build_sha":"ZZZ"}}"#);
    assert!(
        store
            .node_v1("nr-bad-up")
            .unwrap()
            .unwrap()
            .upgrade
            .is_none()
    );

    // rolled_back without a reason.
    set_beat(r#"{"upgrade":{"seq":1,"state":"rolled_back","build_sha":"0123456789abcdef"}}"#);
    assert!(
        store
            .node_v1("nr-bad-up")
            .unwrap()
            .unwrap()
            .upgrade
            .is_none()
    );

    // Unknown reason word.
    set_beat(
        r#"{"upgrade":{"seq":1,"state":"rolled_back","build_sha":"0123456789abcdef","reason":"nope"}}"#,
    );
    assert!(
        store
            .node_v1("nr-bad-up")
            .unwrap()
            .unwrap()
            .upgrade
            .is_none()
    );

    // A well-formed block (including the no_beat human vocabulary) survives.
    set_beat(
        r#"{"upgrade":{"seq":42,"state":"rolled_back","build_sha":"0123456789abcdef","reason":"no_beat"}}"#,
    );
    let row = store.node_v1("nr-bad-up").unwrap().unwrap();
    let upgrade = row.upgrade.expect("well-formed block projected");
    assert_eq!(upgrade.seq, 42);
    assert_eq!(upgrade.reason, Some(NodeUpgradeReason::NoBeat));
    assert_eq!(upgrade.reason.unwrap().human(), "no beat within 120 s");

    // `nodes_v1` carries the same cleaned block.
    let nodes = store.nodes_v1().unwrap();
    let node_row = nodes
        .iter()
        .find(|n| n.name == "nr-bad-up")
        .expect("the node in nodes_v1");
    assert!(node_row.upgrade.is_some());
}

#[test]
fn schema_applies_twice_idempotently_with_the_release_ledger() {
    // `common::store` already applies schema.sql once through TestSchema;
    // applying the whole file a second and third time as the owner must
    // succeed (create table/sequence if-not-exists, create or replace
    // functions, idempotent grants DO block).
    let (store, schema) = common::store("nr_idem");
    common::all_migrate_warnings(&schema);
    common::all_migrate_warnings(&schema);

    // The ledger still works after the re-applies.
    let rel = store
        .set_node_release("v9.9.9", TARGET_SHA, &assets_amd_arm())
        .expect("set after repeated applies");
    assert_eq!(rel.tag, "v9.9.9");
    assert!(store.node_release().unwrap().is_some());
}

/// Read the R2 atomic offer slot `(offer_node_id, offer_seq)` from the
/// singleton ledger row.
fn offer_slot(admin: &mut postgres::Client) -> (Option<String>, Option<i64>) {
    let row = admin
        .query_one(
            "select offer_node_id, offer_seq from spawn_node_release where id = 1",
            &[],
        )
        .expect("read the offer slot");
    (row.get(0), row.get(1))
}

/// Read the offer timestamp (`offer_at_ms`) from the singleton ledger row.
fn offer_at_ms(admin: &mut postgres::Client) -> i64 {
    admin
        .query_one(
            "select offer_at_ms from spawn_node_release where id = 1",
            &[],
        )
        .expect("read offer_at_ms")
        .get(0)
}

/// Read the R3 release-scoped cooldown map (`node_id -> expiry_ms`).
fn cooldown_map(admin: &mut postgres::Client) -> Value {
    admin
        .query_one(
            "select offer_cooldowns from spawn_node_release where id = 1",
            &[],
        )
        .expect("read offer_cooldowns")
        .get(0)
}

/// Backdate the current offer slot by `age_ms` so tests simulate TTL
/// passage without sleeping 180 s.
fn age_offer(admin: &mut postgres::Client, age_ms: i64) {
    admin
        .execute(
            "update spawn_node_release set offer_at_ms = spawn_now_ms() - $1 \
             where id = 1",
            &[&age_ms],
        )
        .expect("backdate the offer slot");
}

/// The server's current `spawn_now_ms()`, for bounding cooldown stamps.
fn server_now(admin: &mut postgres::Client) -> i64 {
    admin
        .query_one("select spawn_now_ms()", &[])
        .expect("server now")
        .get(0)
}

/// P1#1 (sequential half): the first beating node claims the one slot; a
/// second sequential beat is refused while the slot is fresh; the same
/// holder is re-offered on ordinary beats but its `offer_at_ms` is NOT
/// advanced (R3: only matching upgrade progress refreshes the TTL); reaching
/// the target SHA reconciles the slot closed and hands it to the next node.
#[test]
fn offer_slot_is_claimed_once_by_sequential_beats() {
    let (store, schema) = common::store("nr_slot_seq");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let a = enroll_labeled(&store, "nr-slot-a", 41, &["os:linux", "arch:x86_64"]);
    let b = enroll_labeled(&store, "nr-slot-b", 42, &["os:linux", "arch:x86_64"]);
    let zero = "0".repeat(40);
    let behind = beat_body(Some(zero.as_str()), None);
    let mut admin = common::admin(&schema);

    // A's first beat claims the slot and receives the offer.
    let answer = beat(&store, &a, 1, &behind);
    let offer = answer.get("release").expect("A claims the offer");
    assert_eq!(offer["seq"], 1);
    assert_eq!(offer["tag"], "v0.7.0");
    assert_eq!(offer_slot(&mut admin), (Some(a.clone()), Some(1)));

    // B's sequential beat must NOT receive the offer; the slot stays A.
    let answer = beat(&store, &b, 1, &behind);
    assert!(
        answer.get("release").is_none(),
        "the second sequential beat must not get the slot: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(a.clone()), Some(1)));

    // R3 P1#1: the same holder A keeps receiving the offer on later
    // ordinary behind beats, but an ordinary heartbeat must NOT advance
    // offer_at_ms — only a matching `upgrading` progress beat may refresh
    // the TTL (otherwise a release-ignoring legacy holder re-arms the
    // 180 s window on every beat and stalls the rollout). Backdate the slot
    // to 100 s ago (aged but inside the TTL) so millisecond clock granularity
    // cannot mask a refresh.
    age_offer(&mut admin, 100_000);
    let at_before = offer_at_ms(&mut admin);
    let answer = beat(&store, &a, 2, &behind);
    assert!(
        answer.get("release").is_some(),
        "the slot holder is re-offered until progress: {answer}"
    );
    assert_eq!(
        offer_at_ms(&mut admin),
        at_before,
        "R3: an ordinary same-holder beat must not refresh offer_at_ms"
    );
    assert_eq!(offer_slot(&mut admin), (Some(a.clone()), Some(1)));

    // A reports the exact target SHA: success reconciles the slot away and
    // the answer carries no offer.
    let reached = beat_body(Some(TARGET_SHA), None);
    let answer = beat(&store, &a, 3, &reached);
    assert!(
        answer.get("release").is_none(),
        "target reached -> no offer: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (None, None));

    // The freed slot is claimable by B on its next beat.
    let answer = beat(&store, &b, 2, &behind);
    assert!(
        answer.get("release").is_some(),
        "B claims the freed slot: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(b.clone()), Some(1)));
}

/// P1#1 (concurrent half): two nodes beating at the same instant through
/// separate connections and a barrier must produce exactly ONE offer and
/// exactly one persisted slot; the loser's follow-up beat is still
/// refused while the winner's fresh slot is held.
#[test]
fn concurrent_beats_reserve_exactly_one_offer_slot() {
    let (store, schema) = common::store("nr_slot_conc");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let n1 = enroll_labeled(&store, "nr-conc-1", 51, &["os:linux", "arch:x86_64"]);
    let n2 = enroll_labeled(&store, "nr-conc-2", 52, &["os:linux", "arch:x86_64"]);
    let schema_name = schema.to_string();
    let boot_id = boot(1);
    let zero = "0".repeat(40);
    let body = beat_body(Some(zero.as_str()), None);

    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<(String, Value)> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for node_id in [n1.clone(), n2.clone()] {
            let barrier = Arc::clone(&barrier);
            let schema_name = schema_name.clone();
            let boot_id = boot_id.clone();
            let body = body.clone();
            handles.push(scope.spawn(move || {
                let mut client = common::admin(&schema_name);
                barrier.wait();
                let answer: Value = client
                    .query_one(
                        "select spawn_node_gw_beat($1, $2, $3, $4)",
                        &[&node_id, &boot_id, &1i64, &body],
                    )
                    .expect("concurrent beat RPC")
                    .get(0);
                (node_id, answer)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("beat thread"))
            .collect()
    });

    let offered = results
        .iter()
        .filter(|(_, answer)| answer.get("release").is_some())
        .count();
    assert_eq!(
        offered, 1,
        "exactly one of the two concurrent beats gets an offer: {results:?}"
    );
    let (winner_id, winner_answer) = results
        .iter()
        .find(|(_, answer)| answer.get("release").is_some())
        .expect("the winning beat");
    assert_eq!(winner_answer["release"]["seq"], 1);
    let (loser_id, loser_answer) = results
        .iter()
        .find(|(id, _)| id != winner_id)
        .expect("the losing beat");
    assert_eq!(
        loser_answer["ok"], true,
        "loser beat is still a valid ack: {loser_answer}"
    );
    assert!(
        loser_answer.get("release").is_none(),
        "the loser must receive no release: {loser_answer}"
    );

    // The ledger records precisely the winner's slot.
    let mut admin = common::admin(&schema);
    assert_eq!(offer_slot(&mut admin), (Some(winner_id.clone()), Some(1)));

    // Sequential follow-ups after the race: the loser remains blocked by
    // the fresh winner slot; the winner itself is re-offered.
    let answer = beat(&store, loser_id, 2, &body);
    assert!(
        answer.get("release").is_none(),
        "loser follow-up blocked: {answer}"
    );
    let answer = beat(&store, winner_id, 2, &body);
    assert!(
        answer.get("release").is_some(),
        "winner follow-up re-offered: {answer}"
    );
}

/// P1#2 (lost path): a holder that goes silent past the lost window is
/// recorded lost by the sweep, which clears its offer reservation; the next
/// live node then claims the same seq.
#[test]
fn sweep_marks_lost_holder_and_clears_offer_slot() {
    let (store, schema) = common::store("nr_lost");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let lost_node = enroll_labeled(&store, "nr-lost-a", 61, &["os:linux", "arch:x86_64"]);
    let next_node = enroll_labeled(&store, "nr-lost-b", 62, &["os:linux", "arch:x86_64"]);
    let zero_sha = "0".repeat(40);
    let behind = beat_body(Some(zero_sha.as_str()), None);
    let mut admin = common::admin(&schema);

    // The lost node claims seq 1 and holds the reservation.
    let answer = beat(&store, &lost_node, 1, &behind);
    assert!(
        answer.get("release").is_some(),
        "lost node claims: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(lost_node.clone()), Some(1)));

    // Age the beat past the 30 s lost window (and the 180 s offer TTL);
    // the owner sweep records it lost and clears the slot.
    admin
        .execute(
            "update spawn_node_state set last_beat_ms = spawn_now_ms() - 200000 \
             where node_id = $1",
            &[&lost_node],
        )
        .unwrap();
    let sweep: Value = admin
        .query_one("select spawn_node_sweep()", &[])
        .unwrap()
        .get(0);
    assert!(
        sweep["lost"].as_i64().unwrap_or(0) >= 1,
        "sweep records the silent node lost: {sweep}"
    );
    let lost_flag: bool = admin
        .query_one(
            "select lost_recorded from spawn_node_state where node_id = $1",
            &[&lost_node],
        )
        .unwrap()
        .get(0);
    assert!(lost_flag, "the silent node is marked lost");
    assert_eq!(
        offer_slot(&mut admin),
        (None, None),
        "sweep clears the lost slot"
    );

    // A fresh live node claims the same seq without deadlock.
    let answer = beat(&store, &next_node, 1, &behind);
    assert!(
        answer.get("release").is_some(),
        "next node recovers after lost: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(next_node.clone()), Some(1)));
}

/// P1#2 (revoked path): revoking the slot holder through the owner admin RPC
/// clears the reservation immediately, and the revoked node's own beats are
/// rejected as `revoked`.
#[test]
fn revoke_clears_offer_slot_and_rejects_the_revoked_node() {
    let (store, schema) = common::store("nr_revoke");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let revoked_node = enroll_labeled(&store, "nr-revoke-a", 63, &["os:linux", "arch:x86_64"]);
    let zero_sha = "0".repeat(40);
    let behind = beat_body(Some(zero_sha.as_str()), None);
    let mut admin = common::admin(&schema);

    let answer = beat(&store, &revoked_node, 1, &behind);
    assert!(answer.get("release").is_some(), "node claims: {answer}");
    assert_eq!(
        offer_slot(&mut admin),
        (Some(revoked_node.clone()), Some(1))
    );

    let revoked: bool = admin
        .query_one("select spawn_node_admin('nr-revoke-a', 'revoke')", &[])
        .unwrap()
        .get(0);
    assert!(revoked);
    assert_eq!(
        offer_slot(&mut admin),
        (None, None),
        "revoke clears the slot"
    );

    let answer = beat(&store, &revoked_node, 2, &behind);
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["error"], "revoked");
}

/// P1#2 (TTL + new seq): a stale `upgrading` beat past the 180 s freshness
/// gate no longer blocks offers; a FRESH upgrading beat on seq 1 still
/// enforces one-at-a-time; publishing seq 2 (which resets the slot and no
/// longer matches the old seq) recovers the rollout at once.
#[test]
fn stale_upgrading_ttl_and_new_seq_recover_the_rollout() {
    let (store, schema) = common::store("nr_ttlseq");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let stale_node = enroll_labeled(&store, "nr-ttl-a", 64, &["os:linux", "arch:x86_64"]);
    let ttl_node = enroll_labeled(&store, "nr-ttl-b", 65, &["os:linux", "arch:x86_64"]);
    let blocked_node = enroll_labeled(&store, "nr-ttl-c", 66, &["os:linux", "arch:x86_64"]);
    let zero_sha = "0".repeat(40);
    let behind = beat_body(Some(zero_sha.as_str()), None);
    let mut admin = common::admin(&schema);

    // stale_node claims seq 1 and reports upgrading to TARGET_SHA.
    let answer = beat(&store, &stale_node, 1, &behind);
    assert!(
        answer.get("release").is_some(),
        "stale node claims: {answer}"
    );
    let upgrading_seq1 = json!({"seq": 1, "state": "upgrading", "build_sha": TARGET_SHA});
    let answer = beat(
        &store,
        &stale_node,
        2,
        &beat_body(Some(zero_sha.as_str()), Some(upgrading_seq1.clone())),
    );
    assert!(
        answer.get("release").is_none(),
        "own upgrading beat gets no offer"
    );

    // Age stale_node past the offer/upgrading TTL without sweeping: the
    // freshness gate alone must make its upgrading block non-blocking.
    admin
        .execute(
            "update spawn_node_state set last_beat_ms = spawn_now_ms() - 200000 \
             where node_id = $1",
            &[&stale_node],
        )
        .unwrap();
    let answer = beat(&store, &ttl_node, 1, &behind);
    assert!(
        answer.get("release").is_some(),
        "a stale (>TTL) upgrading beat must not wedge ttl_node: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(ttl_node.clone()), Some(1)));

    // ttl_node's OWN fresh upgrading beat now holds the live seq-1 block.
    let answer = beat(
        &store,
        &ttl_node,
        2,
        &beat_body(Some(zero_sha.as_str()), Some(upgrading_seq1)),
    );
    assert!(answer.get("release").is_none());
    let answer = beat(&store, &blocked_node, 1, &behind);
    assert!(
        answer.get("release").is_none(),
        "a fresh upgrading seq 1 halts seq 1 for blocked_node: {answer}"
    );

    // Publishing a new seq resets the reservation and the old seq-1
    // upgrading block no longer matches r.seq = 2: blocked_node is offered.
    let amd_only = BTreeMap::from([("linux/amd64".to_string(), digest('c'))]);
    store
        .set_node_release("v0.7.1", NEW_SHA, &amd_only)
        .expect("publish seq 2");
    let answer = beat(&store, &blocked_node, 2, &behind);
    let offer = answer
        .get("release")
        .expect("a new release seq recovers past the upgrading node");
    assert_eq!(offer["seq"], 2);
    assert_eq!(offer["tag"], "v0.7.1");
    assert_eq!(offer["assets"]["linux/amd64"], digest('c'));
    assert_eq!(
        offer_slot(&mut admin),
        (Some(blocked_node.clone()), Some(2))
    );
}

/// P2#6a: JSON `null`/non-string asset values and null upgrade scalar fields
/// are rejected rather than slipping through SQL three-valued logic.
#[test]
fn set_release_and_beat_valid_reject_json_null_fields() {
    let (store, schema) = common::store("nr_nulls");
    let mut admin = common::admin(&schema);
    let sha = TARGET_SHA;

    // Direct SQL probes against the owner RPC (the typed store would also
    // reject most shapes locally; these pin the SQL contract).
    let null_asset = json!({"linux/amd64": Value::Null});
    let error = admin
        .query_one(
            "select spawn_node_set_release('v1', $1, $2)",
            &[&sha, &null_asset],
        )
        .expect_err("JSON null asset value must be rejected");
    assert_eq!(
        error.code(),
        Some(&SqlState::INVALID_PARAMETER_VALUE),
        "{error}"
    );

    let numeric_asset = json!({"linux/amd64": 123});
    let error = admin
        .query_one(
            "select spawn_node_set_release('v1', $1, $2)",
            &[&sha, &numeric_asset],
        )
        .expect_err("non-string asset value must be rejected");
    assert_eq!(error.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));

    let bad_digest = json!({"linux/amd64": "sha256:short"});
    let error = admin
        .query_one(
            "select spawn_node_set_release('v1', $1, $2)",
            &[&sha, &bad_digest],
        )
        .expect_err("malformed asset digest must be rejected");
    assert_eq!(error.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));

    // A null tag / build_sha argument is rejected too.
    let error = admin
        .query_one(
            "select spawn_node_set_release(null, $1, $2)",
            &[&sha, &json!({"linux/amd64": digest('a')})],
        )
        .expect_err("null tag must be rejected");
    assert_eq!(error.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));

    // No row was armed by any rejected call.
    assert!(store.node_release().unwrap().is_none());

    // beat_valid fails closed on null upgrade scalars.
    let null_state: bool = admin
        .query_one(
            "select spawn_node_beat_valid($1::jsonb)",
            &[&json!({"upgrade": {"seq": 1, "state": Value::Null,
                                  "build_sha": TARGET_SHA}})],
        )
        .unwrap()
        .get(0);
    assert!(!null_state, "null upgrade.state must be invalid");

    let null_sha: bool = admin
        .query_one(
            "select spawn_node_beat_valid($1::jsonb)",
            &[&json!({"upgrade": {"seq": 1, "state": "upgrading",
                                  "build_sha": Value::Null}})],
        )
        .unwrap()
        .get(0);
    assert!(!null_sha, "null upgrade.build_sha must be invalid");

    let null_reason: bool = admin
        .query_one(
            "select spawn_node_beat_valid($1::jsonb)",
            &[&json!({"upgrade": {"seq": 1, "state": "rolled_back",
                                  "build_sha": TARGET_SHA, "reason": Value::Null}})],
        )
        .unwrap()
        .get(0);
    assert!(!null_reason, "null upgrade.reason must be invalid");

    // A live beat carrying a null upgrade state is a bad_request answer.
    let node = enroll_labeled(&store, "nr-null-beat", 71, &["os:linux", "arch:x86_64"]);
    let body = beat_body(
        Some("0".repeat(40).as_str()),
        Some(json!({"seq": 1, "state": Value::Null, "build_sha": TARGET_SHA})),
    );
    let answer = beat(&store, &node, 1, &body);
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["error"], "bad_request");

    // The well-formed block still validates (no over-broad rejection).
    let valid: bool = admin
        .query_one(
            "select spawn_node_beat_valid($1::jsonb)",
            &[&json!({"upgrade": {"seq": 3, "state": "rolled_back",
                                   "build_sha": TARGET_SHA, "reason": "no_beat"}})],
        )
        .unwrap()
        .get(0);
    assert!(valid);
}

/// R3 P1#1 mandated exact sequence: a healthy legacy node that claims the
/// offer but ignores `release` can no longer stall the rollout.
///
/// 1. legacy node claims the slot;
/// 2. repeated ordinary beats (slot aged inside the TTL) do NOT advance
///    `offer_at_ms`;
/// 3. after the slot ages past the 180 s TTL with no matching upgrading
///    progress, the legacy beat enters the release-scoped cooldown (900 s,
///    longer than the slot TTL per issue #467) and gets `release = null`, and
///    the triplet is cleared;
/// 4. the legacy node beating first again stays cooldown-blocked;
/// 5. an upgrade-capable node claims the freed reservation immediately
///    (the legacy cooldown entry survives; the claimer has none);
/// 6. the capable node's matching `upgrading` progress beat refreshes
///    `offer_at_ms`, retains the slot and clears its own cooldown entry.
#[test]
#[allow(clippy::too_many_lines)] // one six-phase scenario; splitting would obscure the phase ordering
fn r3_legacy_holder_cooldown_capable_claim_and_progress_refresh() {
    let (store, schema) = common::store("nr_r3_cool_seq");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let legacy = enroll_labeled(&store, "nr-r3-legacy", 81, &["os:linux", "arch:x86_64"]);
    let capable = enroll_labeled(&store, "nr-r3-capable", 82, &["os:linux", "arch:x86_64"]);
    let zero = "0".repeat(40);
    let behind = beat_body(Some(zero.as_str()), None);
    let mut admin = common::admin(&schema);

    // 1. The legacy node claims the one slot and receives the offer.
    let answer = beat(&store, &legacy, 1, &behind);
    assert!(answer.get("release").is_some(), "legacy claims: {answer}");
    assert_eq!(offer_slot(&mut admin), (Some(legacy.clone()), Some(1)));
    let claimed_at = offer_at_ms(&mut admin);
    assert!(
        server_now(&mut admin) - claimed_at < 5_000,
        "the claim stamps v_now"
    );

    // 2. Repeated ordinary beats do not advance offer_at_ms. The slot is
    // backdated to 100 s ago (aged but inside the 180 s TTL), so the exact
    // equality below pins the no-refresh write rather than clock jitter.
    age_offer(&mut admin, 100_000);
    let aged_at = offer_at_ms(&mut admin);
    for seq in 2..=4 {
        let answer = beat(&store, &legacy, seq, &behind);
        assert!(
            answer.get("release").is_some(),
            "the same holder is re-offered on ordinary beats: {answer}"
        );
        assert_eq!(
            offer_at_ms(&mut admin),
            aged_at,
            "ordinary beat {seq} must not refresh offer_at_ms"
        );
    }

    // 3. Age the slot past the TTL and beat the legacy node again: the
    // expiry transition cools the old holder and frees the triplet; the
    // cooldown gate withholds the offer from this very beat.
    age_offer(&mut admin, 181_000);
    let now_before = server_now(&mut admin);
    let answer = beat(&store, &legacy, 5, &behind);
    assert_eq!(answer["ok"], true, "the cooled beat is still a valid ack");
    assert!(
        answer.get("release").is_none(),
        "the expired legacy holder's post-expiry beat is cooled: {answer}"
    );
    assert_eq!(
        offer_slot(&mut admin),
        (None, None),
        "the expiry transition clears the reservation triplet"
    );
    let cooldowns = cooldown_map(&mut admin);
    let until = cooldowns[&legacy]
        .as_i64()
        .expect("the legacy cooldown expiry is stamped as a number");
    let now_after = server_now(&mut admin);
    // Issue #467: the per-node unacknowledged-offer cooldown is decoupled
    // from the 180 s reservation TTL and lasts 900 s, so phase-locked legacy
    // nodes cannot alternate claims every slot TTL ahead of a capable node.
    assert!(
        until >= now_before + 900_000 - 10_000 && until <= now_after + 900_000 + 10_000,
        "cooldown[{legacy}] = now + 900000, got {until} around {now_before}..{now_after}"
    );
    assert!(
        until - now_before > 180_000,
        "the offer cooldown must outlive the 180 s reservation TTL: {}",
        until - now_before
    );

    // 4. The legacy node beating first again remains cooldown-blocked and
    // cannot re-claim ahead of a capable node.
    let answer = beat(&store, &legacy, 6, &behind);
    assert!(
        answer.get("release").is_none(),
        "an active cooldown blocks the legacy re-claim: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (None, None));

    // 5. The upgrade-capable node claims the expired reservation at once.
    let answer = beat(&store, &capable, 1, &behind);
    let offer = answer
        .get("release")
        .expect("the capable node claims the freed slot immediately");
    assert_eq!(offer["seq"], 1);
    assert_eq!(offer["tag"], "v0.7.0");
    assert_eq!(
        offer_slot(&mut admin),
        (Some(capable.clone()), Some(1)),
        "the capable node owns the slot"
    );
    let cooldowns = cooldown_map(&mut admin);
    assert!(
        cooldowns.get(&legacy).is_some(),
        "the legacy cooldown entry survives the new claim: {cooldowns}"
    );
    assert!(
        cooldowns.get(&capable).is_none(),
        "a fresh claim drops the claimer's cooldown entry: {cooldowns}"
    );

    // 6. Backdate the capable holder's slot past the TTL, then report
    // matching active `upgrading` progress for seq 1. The holder-progress
    // check prevents the expiry->cooldown transition; the progress branch
    // alone refreshes offer_at_ms and keeps the slot.
    age_offer(&mut admin, 200_000);
    let backdated = offer_at_ms(&mut admin);
    let upgrading = json!({"seq": 1, "state": "upgrading", "build_sha": TARGET_SHA});
    let answer = beat(
        &store,
        &capable,
        2,
        &beat_body(Some(zero.as_str()), Some(upgrading)),
    );
    assert!(
        answer.get("release").is_none(),
        "the upgrading beat is fleet-halted and gets no offer: {answer}"
    );
    assert_eq!(
        offer_slot(&mut admin),
        (Some(capable.clone()), Some(1)),
        "the progressing holder retains the slot"
    );
    let refreshed = offer_at_ms(&mut admin);
    assert!(
        refreshed > backdated,
        "the matching progress beat refreshes offer_at_ms: {backdated} -> {refreshed}"
    );
    let age_ms = server_now(&mut admin) - refreshed;
    assert!(
        (0..10_000).contains(&age_ms),
        "the refreshed stamp is server-now-ish, age {age_ms} ms"
    );
    let cooldowns = cooldown_map(&mut admin);
    assert!(
        cooldowns.get(&capable).is_none(),
        "a progress beat clears its own cooldown entry: {cooldowns}"
    );
    assert!(
        cooldowns.get(&legacy).is_some(),
        "the other node's cooldown entry is untouched: {cooldowns}"
    );
}

/// R3 P1#1 guarantees (b)/(c) plus map pruning: the expiry transition prunes
/// entries at/past `v_now` while keeping unrelated active entries; an active
/// cooldown blocks the same node's ordinary beats; once its entry has
/// expired the lone node retries and re-claims (the transient-hiccup case).
#[test]
fn r3_cooldown_prunes_expired_entries_and_lone_node_retries() {
    let (store, schema) = common::store("nr_r3_cool_retry");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let node = enroll_labeled(&store, "nr-r3-retry", 83, &["os:linux", "arch:x86_64"]);
    let zero = "0".repeat(40);
    let behind = beat_body(Some(zero.as_str()), None);
    let mut admin = common::admin(&schema);

    // The lone node claims the slot.
    let answer = beat(&store, &node, 1, &behind);
    assert!(
        answer.get("release").is_some(),
        "lone node claims: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (Some(node.clone()), Some(1)));

    // Seed the cooldown map with one stale entry (must be pruned) and one
    // unrelated active entry (must survive), then age the held slot past TTL.
    admin
        .execute(
            "update spawn_node_release set offer_cooldowns = jsonb_build_object(\
             'ghost-old', spawn_now_ms() - 1000, \
             'ghost-future', spawn_now_ms() + 60000) where id = 1",
            &[],
        )
        .unwrap();
    age_offer(&mut admin, 181_000);

    // The expiry transition prunes ghost-old, keeps ghost-future and adds
    // the holder's fresh entry; this beat is cooled and gets no release.
    let answer = beat(&store, &node, 2, &behind);
    assert!(
        answer.get("release").is_none(),
        "the holder enters cooldown on expiry: {answer}"
    );
    assert_eq!(offer_slot(&mut admin), (None, None));
    let cooldowns = cooldown_map(&mut admin);
    assert!(
        cooldowns.get("ghost-old").is_none(),
        "expired cooldown entries are pruned: {cooldowns}"
    );
    assert!(
        cooldowns.get("ghost-future").is_some(),
        "unrelated active entries survive pruning: {cooldowns}"
    );
    assert!(
        cooldowns[&node].as_i64().is_some(),
        "the expired holder is cooled: {cooldowns}"
    );

    // The active cooldown blocks the same node's next ordinary beat.
    let answer = beat(&store, &node, 3, &behind);
    assert!(
        answer.get("release").is_none(),
        "an active cooldown blocks the next beat: {answer}"
    );

    // Simulate the cooldown TTL elapsing for this node only.
    admin
        .execute(
            "update spawn_node_release set offer_cooldowns = \
             offer_cooldowns || jsonb_build_object($1::text, spawn_now_ms() - 1) where id = 1",
            &[&node],
        )
        .unwrap();

    // Guarantee (c): the transiently hiccuping lone node retries after the
    // cooldown expires and re-claims the same seq.
    let answer = beat(&store, &node, 4, &behind);
    let offer = answer
        .get("release")
        .expect("the lone node retries after its cooldown expires");
    assert_eq!(offer["seq"], 1);
    assert_eq!(
        offer_slot(&mut admin),
        (Some(node.clone()), Some(1)),
        "the retry re-arms the slot"
    );
    let cooldowns = cooldown_map(&mut admin);
    assert!(
        cooldowns.get(&node).is_none(),
        "the re-claim removes the node's expired entry: {cooldowns}"
    );
    assert!(
        cooldowns.get("ghost-future").is_some(),
        "the unrelated active entry is still untouched: {cooldowns}"
    );
}

/// R3 P1#1 cooldown exception: a beat reporting matching active
/// `upgrading` progress clears the beating node's cooldown entry even when
/// the slot is already empty (the progress branch rewrites the map), while
/// the fleet-wide upgrading gate still withholds the offer.
#[test]
fn r3_matching_progress_clears_an_active_cooldown_entry() {
    let (store, schema) = common::store("nr_r3_cool_prog");
    store
        .set_node_release("v0.7.0", TARGET_SHA, &assets_amd_arm())
        .expect("publish seq 1");
    let node = enroll_labeled(&store, "nr-r3-prog", 84, &["os:linux", "arch:x86_64"]);
    let zero = "0".repeat(40);
    let behind = beat_body(Some(zero.as_str()), None);
    let mut admin = common::admin(&schema);

    let answer = beat(&store, &node, 1, &behind);
    assert!(answer.get("release").is_some());
    age_offer(&mut admin, 181_000);
    let answer = beat(&store, &node, 2, &behind);
    assert!(answer.get("release").is_none(), "expiry cools the holder");
    assert!(cooldown_map(&mut admin).get(&node).is_some());

    let upgrading = json!({"seq": 1, "state": "upgrading", "build_sha": TARGET_SHA});
    let answer = beat(
        &store,
        &node,
        3,
        &beat_body(Some(zero.as_str()), Some(upgrading)),
    );
    assert!(
        answer.get("release").is_none(),
        "a fresh upgrading beat is fleet-halted: {answer}"
    );
    let cooldowns = cooldown_map(&mut admin);
    assert!(
        cooldowns.get(&node).is_none(),
        "matching upgrade progress clears the active cooldown entry: {cooldowns}"
    );
    assert_eq!(
        offer_slot(&mut admin),
        (None, None),
        "a progress beat does not arm a claim by itself"
    );
}

/// The exact `spawn_node_release` shape shipped by R2 head `f6cdd51d7`
/// (PR#464 R2): the tag grammar is an unnamed column CHECK, so PostgreSQL
/// auto-names it `spawn_node_release_tag_check` (and its regex accepts the
/// bare literal `"v"` by backtracking); there is no `offer_cooldowns` column.
const LEGACY_R2_RELEASE_DDL: &str = r"
create table if not exists spawn_node_release (
    id integer primary key check (id = 1),
    seq bigint not null check (seq >= 1),
    tag text not null check (tag ~ '^v?[A-Za-z0-9._-]{1,64}$'),
    build_sha text not null check (build_sha ~ '^[0-9a-f]{7,64}$'),
    assets jsonb not null default '{}'::jsonb
        check (jsonb_typeof(assets) = 'object'),
    updated_at_ms bigint not null default 0,
    offer_node_id text,
    offer_seq bigint,
    offer_at_ms bigint,
    constraint spawn_node_release_offer_triplet_chk check (
        (offer_node_id is null and offer_seq is null and offer_at_ms is null)
        or (offer_node_id is not null and offer_seq is not null and offer_at_ms is not null
            and offer_seq >= 1 and offer_at_ms >= 0))
);
";

/// R3 migration test: a schema holding the R2-shaped ledger (with a live
/// row) applies the current `schema.sql` three times idempotently; the
/// cooldown column appears with the object default, the auto-named legacy
/// tag CHECK is replaced by the named parity constraint that rejects bare
/// `"v"`, and both the table CHECK and the owner RPC enforce the tightened
/// grammar (`"v"` rejected with 23514/22023; `"vv"` accepted, matching
/// Rust's strip-one-leading-`v` rule).
#[test]
#[allow(clippy::too_many_lines)] // migration + constraint/RPC assertions form one idempotency scenario
fn r3_migrates_the_r2_ledger_table_idempotently() {
    let schema = common::Schema::new("nr_r3_mig");
    let name = schema.name().to_string();
    let mut admin = common::admin(&schema);
    admin
        .batch_execute(&format!(
            "{}; set search_path to {name}; {LEGACY_R2_RELEASE_DDL}",
            spawn_postgres::made_schema_sql(&name),
        ))
        .expect("create the schema and the R2 legacy ledger");
    admin
        .execute(
            "insert into spawn_node_release \
             (id, seq, tag, build_sha, assets, updated_at_ms) \
             values (1, 1, 'v0.7.0', $1, $2, 1700000000000)",
            &[&TARGET_SHA, &json!({"linux/amd64": digest('a')})],
        )
        .expect("a legacy row is present before migration");

    // `tests/node_release.rs` sits one directory below the crate root, so
    // the schema path is `../sql/schema.sql` (the `common/mod.rs` helper
    // uses `../../sql` because it lives one level deeper).
    let schema_sql = include_str!("../sql/schema.sql");
    for apply in 1..=2 {
        admin
            .batch_execute(&format!("set search_path to {name}; {schema_sql}"))
            .unwrap_or_else(|error| panic!("R3 schema apply #{apply} must be idempotent: {error}"));
    }

    // The R3 column exists as jsonb and the surviving legacy row got `{}`.
    let data_type: String = admin
        .query_one(
            "select data_type from information_schema.columns \
             where table_schema = current_schema() \
               and table_name = 'spawn_node_release' \
               and column_name = 'offer_cooldowns'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(data_type, "jsonb", "offer_cooldowns is a jsonb column");
    let cooldowns: Value = admin
        .query_one(
            "select offer_cooldowns from spawn_node_release where id = 1",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        cooldowns,
        json!({}),
        "the legacy row defaults to an empty map"
    );
    let tag: String = admin
        .query_one("select tag from spawn_node_release where id = 1", &[])
        .unwrap()
        .get(0);
    assert_eq!(tag, "v0.7.0", "the legacy row survives the migration");

    // Exactly one grammar constraint with the R3 name; the auto-named R2
    // inline check is gone (not duplicated).
    let grammar_count: i64 = admin
        .query_one(
            "select count(*) from pg_constraint \
             where conrelid = 'spawn_node_release'::regclass \
               and conname = 'spawn_node_release_tag_grammar_chk'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(grammar_count, 1, "the R3 grammar constraint exists once");
    let legacy_count: i64 = admin
        .query_one(
            "select count(*) from pg_constraint \
             where conrelid = 'spawn_node_release'::regclass \
               and conname = 'spawn_node_release_tag_check'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(legacy_count, 0, "the auto-named R2 tag check was replaced");

    // The migrated TABLE CHECK rejects the bare literal "v" (23514).
    let error = admin
        .execute("update spawn_node_release set tag = 'v' where id = 1", &[])
        .expect_err("the migrated grammar CHECK rejects bare \"v\"");
    assert_eq!(
        error.code(),
        Some(&SqlState::CHECK_VIOLATION),
        "bare v must violate the table check: {error}"
    );

    // The owner RPC applies the same grammar with 22023 before any write.
    let error = admin
        .query_one(
            "select spawn_node_set_release('v', $1, $2)",
            &[&TARGET_SHA, &json!({"linux/amd64": digest('a')})],
        )
        .expect_err("the RPC rejects bare \"v\"");
    assert_eq!(
        error.code(),
        Some(&SqlState::INVALID_PARAMETER_VALUE),
        "bare v must be a 22023 parameter error: {error}"
    );

    // "vv" is accepted by all three grammars: Rust strips exactly one
    // leading lowercase v and validates the remaining body "v".
    let row: Value = admin
        .query_one(
            "select spawn_node_set_release('vv', $1, $2)",
            &[&TARGET_SHA, &json!({"linux/amd64": digest('a')})],
        )
        .unwrap()
        .get(0);
    assert_eq!(row["tag"], "vv");
    let tag: String = admin
        .query_one("select tag from spawn_node_release where id = 1", &[])
        .unwrap()
        .get(0);
    assert_eq!(tag, "vv", "the table CHECK accepts the double-v tag");

    // A third re-apply after the grammar swap stays green (the DO block's
    // guard sees the named constraint and does not touch the legacy name).
    admin
        .batch_execute(&format!("set search_path to {name}; {schema_sql}"))
        .expect("a third schema apply after migration is idempotent");
}
