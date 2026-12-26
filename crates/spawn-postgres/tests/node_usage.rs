//! PG16 contract tests for `spawn_node_usage_buckets` and `spawn_node_gw_usage`.

mod common;

use common::{admin, store};
use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_postgres::{NodeEnroll, PostgresStore, role_url_with_passfile};

const SPEC_SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const BOOT_ID: &str = "00000000000000018796a5b4c3d2e1f1";
const HOUR_MS: i64 = 3_600_000;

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

fn current_hour_ms(client: &mut Client) -> i64 {
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    now - (now % HOUR_MS)
}

#[test]
fn node_usage_high_water_upsert_and_window_clamp() {
    let (store, schema) = store("node_usage_upsert");
    let mut client = admin(&schema);
    let node_id = enroll_node(&store, "n252", 51);
    let hour = current_hour_ms(&mut client);

    let first = json!([
        {
            "source": "claude",
            "model": "claude-opus-4-6",
            "bucket_ms": hour,
            "messages": 4,
            "input_tokens": 1000,
            "output_tokens": 200,
            "cache_write_tokens": 100,
            "cache_read_tokens": 500,
            "observed_at_ms": hour + 1000
        },
        {
            "source": "codex",
            "model": "gpt-5",
            "bucket_ms": hour - 8 * 24 * HOUR_MS,
            "messages": 1,
            "input_tokens": 10,
            "output_tokens": 10,
            "cache_write_tokens": 0,
            "cache_read_tokens": 0,
            "observed_at_ms": hour
        },
        {
            "source": "codex",
            "model": "gpt-5",
            "bucket_ms": hour + 123,
            "messages": 1,
            "input_tokens": 10,
            "output_tokens": 10,
            "cache_write_tokens": 0,
            "cache_read_tokens": 0,
            "observed_at_ms": hour
        },
        {
            "source": "invalid",
            "model": "gpt-5",
            "bucket_ms": hour,
            "messages": 1,
            "input_tokens": 10,
            "output_tokens": 10,
            "cache_write_tokens": 0,
            "cache_read_tokens": 0,
            "observed_at_ms": hour
        }
    ]);
    let res1 = store
        .node_gw_usage(&node_id, BOOT_ID, &first, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res1.answer["ok"], true, "res1={}", res1.answer);
    assert_eq!(res1.answer["accepted"], 1);
    assert_eq!(res1.answer["skipped"], 3);

    // Lower counts must never regress; higher output advances high-water mark.
    let second = json!([
        {
            "source": "claude",
            "model": "claude-opus-4-6",
            "bucket_ms": hour,
            "messages": 2,
            "input_tokens": 400,
            "output_tokens": 500,
            "cache_write_tokens": 50,
            "cache_read_tokens": 1000,
            "observed_at_ms": hour + 500
        }
    ]);
    let res2 = store
        .node_gw_usage(&node_id, BOOT_ID, &second, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res2.answer["ok"], true);
    assert_eq!(res2.answer["accepted"], 1);
    assert_eq!(res2.answer["skipped"], 0);

    let row = client
        .query_one(
            "select node, messages, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, observed_at_ms
               from spawn_node_usage_buckets",
            &[],
        )
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "n252");
    assert_eq!(row.get::<_, i64>(1), 4);
    assert_eq!(row.get::<_, i64>(2), 1000);
    assert_eq!(row.get::<_, i64>(3), 500);
    assert_eq!(row.get::<_, i64>(4), 100);
    assert_eq!(row.get::<_, i64>(5), 1000);
    assert_eq!(row.get::<_, i64>(6), hour + 1000);
}

#[test]
fn node_usage_gateway_role_has_zero_direct_table_access() {
    let (store, schema) = store("node_usage_gw_priv");
    let node_id = enroll_node(&store, "mac24", 52);
    let gw_url = role_url_with_passfile(&common::schema_url(&schema), "spawn_node_gateway", None)
        .expect("gateway role url");
    let mut gw = Client::connect(&gw_url, NoTls).unwrap();
    assert!(
        gw.query("select 1 from spawn_node_usage_buckets", &[])
            .is_err(),
        "spawn_node_gateway must not read spawn_node_usage_buckets directly"
    );
    let hour = {
        let mut a = admin(&schema);
        current_hour_ms(&mut a)
    };
    let ans: Value = gw
        .query_one(
            "select spawn_node_gw_usage($1, $2, $3, '{}'::jsonb)",
            &[
                &node_id,
                &BOOT_ID,
                &json!([{
                    "source": "agy",
                    "model": "gemini-4-neon",
                    "bucket_ms": hour,
                    "messages": 1,
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_write_tokens": 0,
                    "cache_read_tokens": 0,
                    "observed_at_ms": hour + 100
                }]),
            ],
        )
        .unwrap()
        .get(0);
    assert_eq!(ans["ok"], true, "ans={ans}");
    assert_eq!(ans["accepted"], 1);
}
