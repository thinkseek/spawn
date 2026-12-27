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

#[test]
fn cost_node_usage_reports_fleet_statuses_and_model_rollups() {
    let (store, schema) = store("cost_node_usage_rollup");
    let mut client = admin(&schema);
    let node_rep = enroll_node(&store, "n252", 61);
    let _node_nocoll = enroll_node(&store, "n199", 62);
    let _node_lost = enroll_node(&store, "mac24", 63);
    let node_stale = enroll_node(&store, "desktop", 64);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % HOUR_MS);
    let stale_hour = hour - 2 * 86_400_000;
    let stale_recorded = now - 1_200_000;
    client
        .execute(
            "update spawn_node_state set last_beat_ms = $1, lost_recorded = false where name = 'n199'",
            &[&(now - 10_000)],
        )
        .unwrap();
    client
        .execute(
            "update spawn_node_state set last_beat_ms = $1, lost_recorded = true where name = 'mac24'",
            &[&(now - 600_000)],
        )
        .unwrap();
    let batch = json!([{
        "source": "claude",
        "model": "deepseek/deepseek-flash",
        "bucket_ms": hour,
        "messages": 5,
        "input_tokens": 1000,
        "output_tokens": 200,
        "cache_write_tokens": 0,
        "cache_read_tokens": 300,
        "observed_at_ms": hour + 1000
    }]);
    let res = store
        .node_gw_usage(&node_rep, BOOT_ID, &batch, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res.answer["accepted"], 1);
    let stale_batch = json!([{
        "source": "claude",
        "model": "deepseek/deepseek-flash",
        "bucket_ms": stale_hour,
        "messages": 2,
        "input_tokens": 100,
        "output_tokens": 20,
        "cache_write_tokens": 0,
        "cache_read_tokens": 0,
        "observed_at_ms": stale_hour + 1000
    }]);
    let stale_res = store
        .node_gw_usage(&node_stale, BOOT_ID, &stale_batch, &json!({}), |a| {
            a["ok"] == true
        })
        .unwrap();
    assert_eq!(stale_res.answer["accepted"], 1);
    client
        .execute(
            "update spawn_node_usage_buckets set recorded_at_ms = $1 where node = 'desktop'",
            &[&stale_recorded],
        )
        .unwrap();
    let out = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    assert_eq!(out["total"]["messages"], 5);
    let nodes = out["by_node"].as_array().unwrap();
    let node_of = |name: &str| nodes.iter().find(|n| n["node"] == name).unwrap();
    let status_of = |name: &str| node_of(name)["status"].as_str().unwrap();
    assert_eq!(status_of("n252"), "reported");
    assert_eq!(status_of("desktop"), "stale");
    assert_eq!(node_of("desktop")["last_recorded_at_ms"], stale_recorded);
    assert_eq!(status_of("n199"), "no_collector");
    assert_eq!(status_of("mac24"), "unreachable");
    assert_eq!(out["by_model"][0]["source"], "claude");
    assert_eq!(out["by_model"][0]["model"], "deepseek-flash");
    assert_eq!(out["by_model"][0]["messages"], 5);
}

#[test]
fn cost_node_usage_normalizes_vendor_prefixes_without_duplicate_keys() {
    let (store, schema) = store("cost_node_usage_norm");
    let mut client = admin(&schema);
    let node = enroll_node(&store, "n252", 71);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % HOUR_MS);
    let row = |source: &str, model: &str, messages: i64, input_tokens: i64| {
        json!({
            "source": source,
            "model": model,
            "bucket_ms": hour,
            "messages": messages,
            "input_tokens": input_tokens,
            "output_tokens": 10,
            "cache_write_tokens": 0,
            "cache_read_tokens": 0,
            "observed_at_ms": hour + 1000
        })
    };
    let batch = json!([
        row(
            "claude",
            "passthrough/accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            3,
            100
        ),
        row(
            "claude",
            "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            4,
            200
        ),
        row("claude", "DeepSeek-V4P1-Flash-1214-Ultrafast", 5, 300),
        row("claude", "deepseek-v4p1-flash-1214", 2, 50),
        row("claude", "model_api/seed-serving-dev-test-20261128", 1, 20),
        row("claude", "ark/kuka-t", 1, 30),
        row("claude", "passthrough/claude-opus-5-5", 1, 40),
        row("codex", "deepseek/deepseek-flash", 2, 60),
        row("codex", "deepseek-flash", 3, 90),
        row("codex", "cursor/gpt-6.3-astra", 1, 70),
    ]);
    let res = store
        .node_gw_usage(&node, BOOT_ID, &batch, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res.answer["accepted"], 10);

    let out = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    let models = out["by_model"].as_array().unwrap();
    let mut keys = std::collections::BTreeSet::new();
    for m in models {
        let key = (
            m["source"].as_str().unwrap().to_string(),
            m["model"].as_str().unwrap().to_string(),
        );
        assert!(keys.insert(key.clone()), "duplicate by_model key: {key:?}");
    }
    let find = |src: &str, mdl: &str| {
        models
            .iter()
            .find(|m| m["source"] == src && m["model"] == mdl)
            .unwrap_or_else(|| panic!("missing ({src}, {mdl}) in {models:?}"))
    };
    let ufast = find("claude", "deepseek-v4p1-flash-1214-ultrafast");
    assert_eq!(ufast["messages"], 12);
    assert_eq!(ufast["tokens"]["input"], 600);
    assert_eq!(find("claude", "deepseek-v4p1-flash-1214")["messages"], 2);
    let ds = find("codex", "deepseek-flash");
    assert_eq!(ds["messages"], 5);
    assert_eq!(ds["tokens"]["input"], 150);
    assert_eq!(
        find("claude", "model_api/seed-serving-dev-test-20261128")["messages"],
        1
    );
    assert_eq!(find("claude", "ark/kuka-t")["messages"], 1);
    assert_eq!(find("claude", "passthrough/claude-opus-5-5")["messages"], 1);
    assert_eq!(find("codex", "gpt-6.3-astra")["messages"], 1);
}

#[test]
fn cost_trend_includes_node_usage_only_when_unscoped() {
    let (store, schema) = store("cost_trend_fleet");
    let mut client = admin(&schema);
    let node = enroll_node(&store, "mac24", 91);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % HOUR_MS);
    let batch = json!([{
        "source": "agy",
        "model": "gemini-4-neon",
        "bucket_ms": hour,
        "messages": 1,
        "input_tokens": 1_000_000,
        "output_tokens": 0,
        "cache_write_tokens": 0,
        "cache_read_tokens": 0,
        "observed_at_ms": hour + 1000
    }]);
    let prices = json!({
        "gemini-4-neon": {"input": 3.0, "output": 15.0, "cache_write": 3.0, "cache_read": 0.15}
    });
    assert_eq!(
        store
            .node_gw_usage(&node, BOOT_ID, &batch, &prices, |a| a["ok"] == true)
            .unwrap()
            .answer["accepted"],
        1
    );
    let sum_usd = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|b| b["usd"].as_f64().unwrap_or(0.0))
            .sum::<f64>()
    };
    let fleet = store
        .cost_trend_for_mission(hour - HOUR_MS, hour + HOUR_MS, HOUR_MS, None)
        .unwrap();
    let scoped = store
        .cost_trend_for_mission(hour - HOUR_MS, hour + HOUR_MS, HOUR_MS, Some(1))
        .unwrap();
    assert!((sum_usd(&fleet) - 3.0).abs() < 1e-6, "fleet={fleet}");
    assert!(sum_usd(&scoped).abs() < 1e-9, "scoped={scoped}");
}

#[test]
fn node_usage_backfill_prices_historical_unpriced_buckets() {
    let (store, schema) = store("node_usage_backfill");
    let mut client = admin(&schema);
    let node_id = enroll_node(&store, "mac24", 81);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % HOUR_MS);
    let batch = json!([
        {
            "source": "agy",
            "model": "gemini-4-hydrogen-tiered-high",
            "bucket_ms": hour,
            "messages": 2,
            "input_tokens": 1_000_000,
            "output_tokens": 0,
            "cache_write_tokens": 0,
            "cache_read_tokens": 1_000_000,
            "observed_at_ms": hour + 1000
        },
        {
            "source": "claude",
            "model": "coze-2-2-turbo-261215",
            "bucket_ms": hour,
            "messages": 3,
            "input_tokens": 1_000_000,
            "output_tokens": 1_000_000,
            "cache_write_tokens": 0,
            "cache_read_tokens": 0,
            "observed_at_ms": hour + 2000
        }
    ]);
    let res = store
        .node_gw_usage(&node_id, BOOT_ID, &batch, &json!({}), |a| a["ok"] == true)
        .unwrap();
    assert_eq!(res.answer["accepted"], 2);

    let before = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    assert_eq!(before["total"]["unpriced_tokens"], 4_000_000);
    let recorded_before = before["by_node"][0]["last_recorded_at_ms"]
        .as_i64()
        .expect("recorded_at_ms");
    let before_models = before["by_model"].as_array().unwrap();
    for m in before_models {
        assert_eq!(m["usd"], Value::Null, "expected null usd before backfill");
    }

    let prices = json!({
        "gemini-4-hydrogen-tiered": {"input": 0.30, "output": 2.50, "cache_write": 0.30, "cache_read": 0.075},
        "coze-2-2-turbo": {"input": 0.4469, "output": 2.2345, "cache_write": 0.4469, "cache_read": 0.0223}
    });
    assert_eq!(store.cost_backfill_unpriced(&prices).unwrap(), 2);
    assert_eq!(store.cost_backfill_unpriced(&prices).unwrap(), 0);

    let after = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    assert_eq!(after["total"]["unpriced_tokens"], 0);
    assert_eq!(after["by_node"][0]["status"], "reported");
    assert_eq!(
        after["by_node"][0]["last_recorded_at_ms"].as_i64(),
        Some(recorded_before)
    );
    let after_models = after["by_model"].as_array().unwrap();
    let find = |src: &str, mdl: &str| {
        after_models
            .iter()
            .find(|m| m["source"] == src && m["model"] == mdl)
            .unwrap_or_else(|| panic!("missing ({src}, {mdl}) in {after_models:?}"))
    };
    let h_usd = find("agy", "gemini-4-hydrogen-tiered-high")["usd"]
        .as_f64()
        .expect("hydrogen usd");
    let c_usd = find("claude", "coze-2-2-turbo-261215")["usd"]
        .as_f64()
        .expect("coze usd");
    assert!((h_usd - 0.375).abs() < 1e-6, "h_usd={h_usd}");
    assert!((c_usd - 2.6814).abs() < 1e-6, "c_usd={c_usd}");
}

#[test]
fn node_usage_backfill_reprices_and_lookup_handles_case_and_cursor() {
    let (store, schema) = store("node_usage_reprice_case");
    let mut client = admin(&schema);
    let node_id = enroll_node(&store, "mac24", 82);
    let now: i64 = client
        .query_one("select spawn_now_ms()", &[])
        .unwrap()
        .get(0);
    let hour = now - (now % HOUR_MS);
    let initial = json!({
        "gemini-4-hydrogen-tiered": {"input": 0.30, "output": 2.50, "cache_write": 0.30, "cache_read": 0.075}
    });
    let batch = json!([{
        "source": "agy",
        "model": "gemini-4-hydrogen-tiered-high",
        "bucket_ms": hour,
        "messages": 2,
        "input_tokens": 1_000_000,
        "output_tokens": 0,
        "cache_write_tokens": 0,
        "cache_read_tokens": 1_000_000,
        "observed_at_ms": hour + 1000
    }]);
    assert_eq!(
        store
            .node_gw_usage(&node_id, BOOT_ID, &batch, &initial, |a| a["ok"] == true)
            .unwrap()
            .answer["accepted"],
        1
    );
    let before = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    let recorded_before = before["by_node"][0]["last_recorded_at_ms"]
        .as_i64()
        .expect("recorded_at_ms");

    let repriced_rates = json!({
        "gemini-4-hydrogen-tiered": {"input": 1.50, "output": 7.50, "cache_write": 1.50, "cache_read": 0.075}
    });
    assert_eq!(store.cost_backfill_unpriced(&repriced_rates).unwrap(), 1);
    assert_eq!(store.cost_backfill_unpriced(&repriced_rates).unwrap(), 0);
    let repriced = store
        .cost_node_usage(now - 86_400_000, now + 60_000, now)
        .unwrap();
    assert_eq!(
        repriced["by_node"][0]["last_recorded_at_ms"].as_i64(),
        Some(recorded_before)
    );
    let h_new = repriced["by_model"][0]["usd"].as_f64().unwrap();
    assert!((h_new - 1.575).abs() < 1e-6, "h_new={h_new}");

    // Mixed-case model names and cursor/ prefix must resolve via spawn_cost_price_lookup.
    let catalog = json!({
        "deepseek-v4p1-flash-1214-ultrafast": {"input": 0.375, "output": 1.5, "cache_write": 0.375, "cache_read": 0.0075},
        "claude-opus-5-6": {"input": 4.0, "output": 20.0, "cache_write": 5.0, "cache_read": 0.2}
    });
    let fw_hit: Option<Value> = client
        .query_one(
            "select spawn_cost_price_lookup($1::jsonb, $2)",
            &[&catalog, &"DeepSeek-V4P1-Flash-1214-Ultrafast"],
        )
        .unwrap()
        .get(0);
    assert_eq!(fw_hit.unwrap()["input"], 0.375);
    let cur_hit: Option<Value> = client
        .query_one(
            "select spawn_cost_price_lookup($1::jsonb, $2)",
            &[&catalog, &"cursor/claude-opus-5-6"],
        )
        .unwrap()
        .get(0);
    assert_eq!(cur_hit.unwrap()["input"], 4.0);
}
