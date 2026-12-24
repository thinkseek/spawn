//! PG16 contract tests for `spawn_raw_session_segments` read summaries & segment lookup.

mod common;

use common::{admin, store};
use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{NodeEnroll, PostgresStore, RawSessionSummaryFilter};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BOOT_ID: &str = "00000000000000018796a5b4c3d2e1f0";

fn enroll_node(store: &PostgresStore, name: &str, seed: u8) -> String {
    let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store
        .node_enroll_token(name, None, &token, 600_000)
        .unwrap();
    let spec = json!({"v": 1, "name": name, "holds": {}});
    let req = NodeEnroll {
        token_sha256: &token,
        pubkey: &pubkey,
        boot_id: BOOT_ID,
        spec_sha256: SPEC_SHA,
        spec: &spec,
    };
    let enrolled = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"].as_str().unwrap().to_string()
}

fn add_seg(client: &mut Client, node_id: &str, payload: &Value) -> i64 {
    let row = client
        .query_one(
            "select spawn_node_gw_raw_session_segment($1, $2, $3)",
            &[&node_id, &BOOT_ID, payload],
        )
        .unwrap();
    let ans: Value = row.get(0);
    assert_eq!(ans["ok"], true, "ans={ans}");
    ans["segment_id"].as_i64().unwrap()
}

#[test]
fn raw_session_totals_summaries_and_segment_lookup() {
    let (store, schema) = store("raw_session_summaries");
    let mut client = admin(&schema);
    let node_a = enroll_node(&store, "mac24", 41);
    let node_b = enroll_node(&store, "n252", 42);
    let s1 = add_seg(
        &mut client,
        &node_a,
        &json!({
            "cell_id": "c0", "source_kind": "claude_cli", "engine": "claude",
            "artifact_kind": "native_transcript", "session_key": "claude:sess-a",
            "logical_path": "claude-cli/proj/a.jsonl", "generation": 0, "byte_offset": 0,
            "plain_bytes": 100, "plain_sha256": "a".repeat(64), "ciphertext_bytes": 168,
            "ciphertext_sha256": "b".repeat(64), "recipient_key_id": "9fc012fdcd92a1bc",
            "storage_backend": "s3", "storage_key": "raw-sessions/v1/mac24/claude_cli/bb/b.srw1",
            "captured_at_ms": 1_000,
        }),
    );
    let _s2 = add_seg(
        &mut client,
        &node_a,
        &json!({
            "cell_id": "c0", "source_kind": "claude_cli", "engine": "claude",
            "artifact_kind": "native_transcript", "session_key": "claude:sess-a",
            "logical_path": "claude-cli/proj/a.jsonl", "generation": 0, "byte_offset": 100,
            "plain_bytes": 250, "plain_sha256": "c".repeat(64), "ciphertext_bytes": 318,
            "ciphertext_sha256": "d".repeat(64), "recipient_key_id": "9fc012fdcd92a1bc",
            "storage_backend": "s3", "storage_key": "raw-sessions/v1/mac24/claude_cli/dd/d.srw1",
            "captured_at_ms": 2_000,
        }),
    );
    let _s3 = add_seg(
        &mut client,
        &node_b,
        &json!({
            "cell_id": "c0", "source_kind": "t3_code", "engine": "codex",
            "artifact_kind": "native_transcript", "session_key": "t3:sess-b",
            "logical_path": "t3/rollout-b.jsonl", "job_id": "job-99", "generation": 0,
            "byte_offset": 0, "plain_bytes": 500, "plain_sha256": "e".repeat(64),
            "ciphertext_bytes": 568, "ciphertext_sha256": "f".repeat(64),
            "recipient_key_id": "9fc012fdcd92a1bc", "storage_backend": "s3",
            "storage_key": "raw-sessions/v1/n252/t3_code/ff/f.srw1", "captured_at_ms": 3_000,
        }),
    );

    let recent = store.recent_raw_sources(2_500).unwrap();
    assert_eq!(
        recent,
        vec![json!({"node":"mac24", "source":"claude_cli", "streams":1, "latest_ms":2000})]
    );
    assert_eq!(store.recent_raw_sources(603_000).unwrap().len(), 1);
    assert!(store.recent_raw_sources(603_001).unwrap().is_empty());

    let totals = store.raw_session_totals().unwrap();
    assert_eq!(
        (totals.sessions, totals.segments, totals.plain_bytes),
        (2, 3, 850)
    );
    assert_eq!(totals.recipient_key_ids, vec!["9fc012fdcd92a1bc"]);
    assert_eq!((totals.by_node.len(), totals.by_source.len()), (2, 2));

    let all = store
        .list_raw_session_summaries(&RawSessionSummaryFilter {
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].node_name, "n252");
    assert_eq!(
        (
            all[1].node_name.as_str(),
            all[1].segment_count,
            all[1].plain_bytes
        ),
        ("mac24", 2, 350)
    );

    let q_hit = store
        .list_raw_session_summaries(&RawSessionSummaryFilter {
            query: Some("JOB-99"),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(q_hit.len(), 1);
    assert_eq!(q_hit[0].session_key, "t3:sess-b");

    let one = store.get_raw_session_segment(s1).unwrap().unwrap();
    assert_eq!(
        (one.id, one.plain_bytes, one.node_name.as_str()),
        (s1, 100, "mac24")
    );
    assert!(store.get_raw_session_segment(999_999).unwrap().is_none());
}
