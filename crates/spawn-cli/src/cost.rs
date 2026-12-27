//! Fleet model-call cost accounting, CLI subcommands, and `/api/cost` window builder.

use serde_json::{Value, json};
use spawn_core::cost_reconcile::{
    AllocationBasis, SignedProviderReceipt, parse_bill_csv, parse_bill_json,
    verify_provider_receipt,
};
use spawn_core::quota_view::{BillingTier, classify_billing_tier};
use spawn_postgres::{ModelPrice, PostgresStore, ReconciliationQuery};

pub(crate) use crate::model_prices::Prices;

pub(crate) mod archive;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
const WINDOWS: [(&str, i64); 2] = [("24h", DAY_MS), ("7d", 7 * DAY_MS)];

pub(crate) const USAGE: &str = "usage: spawn cost (price set <model> (--price <input,output,cache_write,cache_read> | --price-like <model> | --price-free) | bill import (--csv <path> | --json <path>) | bill rollback <source> <document_id> | fx set <currency> <rate_to_usd> [--effective-ms <ms>] [--source <name>] | attest --receipt <path> --key-file <path> | usage-ingest --node <slug> --stdin)";

pub(crate) fn record(store: &PostgresStore, prices: &Prices) -> Result<Option<String>, String> {
    let count = store
        .cost_record(prices.as_value())
        .map_err(|e| format!("cost: {e}"))?;
    Ok((count > 0).then(|| format!("cost: recorded {count} model call{}", plural(count))))
}

pub(crate) fn backfill_unpriced(
    store: &PostgresStore,
    prices: &Prices,
) -> Result<Option<String>, String> {
    store
        .cost_seed(Prices::built_in().as_value(), prices.as_value())
        .map_err(|e| e.to_string())?;
    let count = store
        .cost_backfill_unpriced(prices.as_value())
        .map_err(|e| format!("cost backfill: {e}"))?;
    Ok((count > 0).then(|| {
        format!(
            "cost: backfilled {count} unpriced model call{}",
            plural(count)
        )
    }))
}

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    match args {
        [p, s, model, rest @ ..] if p == "price" && s == "set" => price_set_command(model, rest),
        [b, i, rest @ ..] if b == "bill" && i == "import" => bill_import_command(rest),
        [b, r, source, document_id] if b == "bill" && r == "rollback" => {
            let result = crate::open_store()?
                .cost_bill_rollback(source, document_id)
                .map_err(|e| e.to_string())?;
            println!("{}", json!(result));
            Ok(0)
        }
        [f, s, currency, rate, rest @ ..] if f == "fx" && s == "set" => {
            fx_set_command(currency, rate, rest)
        }
        [a, rest @ ..] if a == "attest" => attest_command(rest),
        [u, rest @ ..] if u == "usage-ingest" => usage_ingest_command(rest),
        _ => Err(USAGE.into()),
    }
}

fn usage_ingest_command(rest: &[String]) -> Result<i32, String> {
    use std::io::Read;
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    let flags = crate::Flags::parse_with_switches(rest, &["stdin"])?;
    if flags.names().any(|f| f != "node") || !flags.switch("stdin") {
        return Err(USAGE.into());
    }
    let node = flags
        .get("node")
        .ok_or_else(|| "usage-ingest requires --node <slug>".to_string())?;
    let valid_node = (1..=48).contains(&node.len())
        && (node.as_bytes()[0].is_ascii_lowercase() || node.as_bytes()[0].is_ascii_digit())
        && node.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !valid_node {
        return Err(format!("invalid --node slug {node}"));
    }
    let mut raw = Vec::new();
    std::io::stdin()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read stdin: {e}"))?;
    if raw.len() > MAX_BYTES {
        return Err(format!("usage-ingest payload exceeds {MAX_BYTES} bytes"));
    }
    let payload: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("parse usage-ingest JSON: {e}"))?;
    if payload.get("v").and_then(Value::as_i64) != Some(1) {
        return Err("usage-ingest payload requires {\"v\": 1, \"buckets\": [...]}".into());
    }
    let buckets = payload
        .get("buckets")
        .filter(|v| v.is_array())
        .ok_or_else(|| "usage-ingest payload requires \"buckets\" array".to_string())?;
    let result = crate::open_store()?
        .cost_proxy_usage_ingest(&node, buckets, Prices::from_env()?.as_value())
        .map_err(|e| e.to_string())?;
    println!("{}", json!(result));
    Ok(0)
}

fn attest_command(rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    if flags.names().any(|f| !matches!(f, "receipt" | "key-file")) {
        return Err(USAGE.into());
    }
    let receipt_path = flags
        .get("receipt")
        .ok_or_else(|| "attest requires --receipt <path>".to_string())?;
    let key_path = flags
        .get("key-file")
        .ok_or_else(|| "attest requires --key-file <path>".to_string())?;
    let key = std::fs::read(&key_path).map_err(|e| format!("read {key_path}: {e}"))?;
    let raw =
        std::fs::read_to_string(&receipt_path).map_err(|e| format!("read {receipt_path}: {e}"))?;
    let receipt: SignedProviderReceipt =
        serde_json::from_str(&raw).map_err(|e| format!("parse receipt: {e}"))?;
    let verified =
        verify_provider_receipt(&receipt, key.trim_ascii()).map_err(|e| e.to_string())?;
    let updated = crate::open_store()?
        .cost_attest_verified(&verified)
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        json!({"attested": updated, "usage_source": verified.usage_source(),
               "message_id": verified.message_id(), "attested_model": verified.attested_model(),
               "kind": verified.kind().as_str()})
    );
    Ok(0)
}

fn price_set_command(model: &str, rest: &[String]) -> Result<i32, String> {
    if !spawn_core::command::is_model_label(model) {
        return Err(USAGE.into());
    }
    let flags = crate::Flags::parse_with_switches(rest, &["price-free"])?;
    if flags.names().any(|f| !matches!(f, "price" | "price-like")) {
        return Err(USAGE.into());
    }
    let declaration = crate::model_prices::declaration(&flags)?;
    if matches!(declaration, ModelPrice::Lookup {}) {
        return Err(USAGE.into());
    }
    let (_, count) = crate::open_store()?
        .cost_price(Prices::from_env()?.as_value(), model, &declaration, None)
        .map_err(|e| e.to_string())?;
    println!("{}", json!({"model": model, "backfilled": count}));
    Ok(0)
}

fn bill_import_command(rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    if flags.names().any(|f| !matches!(f, "csv" | "json")) {
        return Err(USAGE.into());
    }
    let (is_csv, path) = match (flags.get("csv"), flags.get("json")) {
        (Some(path), None) => (true, path),
        (None, Some(path)) => (false, path),
        _ => {
            return Err("bill import requires exactly one of --csv <path> or --json <path>".into());
        }
    };
    let store = crate::open_store()?;
    let now_ms = store.database_now_ms().map_err(|e| e.to_string())?;
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
    let lines = if is_csv {
        parse_bill_csv(&raw, now_ms)
    } else {
        parse_bill_json(&raw, now_ms)
    }
    .map_err(|e| e.to_string())?;
    let result = store.cost_bill_import(&lines).map_err(|e| e.to_string())?;
    println!("{}", json!(result));
    Ok(0)
}

fn fx_set_command(currency: &str, rate: &str, rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    if flags
        .names()
        .any(|f| !matches!(f, "effective-ms" | "source"))
    {
        return Err(USAGE.into());
    }
    let store = crate::open_store()?;
    let now_ms = store.database_now_ms().map_err(|e| e.to_string())?;
    let effective_ms = match flags.get("effective-ms") {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| format!("invalid --effective-ms {raw}"))?,
        None => now_ms,
    };
    let source = flags.get("source").unwrap_or_else(|| "manual".to_string());
    store
        .cost_fx_set(currency, effective_ms, rate, &source, Some(now_ms))
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        json!({"currency": currency.to_ascii_uppercase(), "effective_ms": effective_ms,
               "rate_to_usd": rate, "source": source})
    );
    Ok(0)
}

fn plural(count: i64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

pub(super) fn spawn_worker(
    thread_name: &str,
    log_name: &'static str,
    nice_19: bool,
    repeat: Option<std::time::Duration>,
    mut pass: impl FnMut(&PostgresStore) -> Vec<String> + Send + 'static,
) {
    let max_wait = std::time::Duration::from_mins(5);
    let spawned = std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            if nice_19 {
                let tid = std::fs::read_link("/proc/thread-self")
                    .ok()
                    .and_then(|l| l.file_name()?.to_str()?.parse::<i32>().ok())
                    .and_then(rustix::process::Pid::from_raw);
                if let Err(e) = rustix::process::setpriority_process(tid, 19) {
                    eprintln!("spawn loop: {log_name}: nice 19: {e}");
                }
            }
            let mut wait = std::time::Duration::from_secs(5);
            loop {
                match crate::config::open_store() {
                    Ok(store) => {
                        wait = std::time::Duration::from_secs(5);
                        for line in pass(&store) {
                            println!("{line}");
                        }
                        let Some(every) = repeat else { return };
                        std::thread::sleep(every);
                    }
                    Err(e) => {
                        eprintln!(
                            "spawn loop: {log_name}: {e}; trying again in {} s",
                            wait.as_secs()
                        );
                        std::thread::sleep(wait);
                        wait = (wait * 2).min(max_wait);
                    }
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("spawn loop: {log_name}: cannot start its thread: {e}");
    }
}

pub(crate) fn window_of(asked: Option<&str>) -> Result<(&'static str, i64), String> {
    let asked = asked.filter(|t| !t.is_empty()).unwrap_or("24h");
    WINDOWS
        .iter()
        .find(|(name, _)| *name == asked)
        .copied()
        .ok_or_else(|| format!("window is 24h or 7d, not {asked}"))
}

fn trend_step(length_ms: i64) -> i64 {
    if length_ms <= DAY_MS { HOUR_MS } else { DAY_MS }
}

pub(crate) fn window(
    store: &PostgresStore,
    name: &str,
    length_ms: i64,
    query: &ReconciliationQuery,
) -> Result<Value, String> {
    let mid = query.mission_id;
    let until_ms = store.database_now_ms().map_err(|e| e.to_string())?;
    let since_ms = until_ms.saturating_sub(length_ms);
    let mut answer = store
        .cost_window_for_mission(since_ms, until_ms, mid)
        .map_err(|e| e.to_string())?;
    let prev_since = since_ms.saturating_sub(length_ms);
    let mut previous = store
        .cost_summary_for_mission(prev_since, since_ms, mid)
        .map_err(|e| e.to_string())?;
    if let Value::Object(map) = &mut previous {
        map.insert("since_ms".into(), json!(prev_since));
        map.insert("until_ms".into(), json!(since_ms));
    }
    let step = trend_step(length_ms);
    let trend = store
        .cost_trend_for_mission(since_ms, until_ms, step, mid)
        .map_err(|e| e.to_string())?;
    let day_start = until_ms - until_ms.rem_euclid(DAY_MS);
    let budgets = store
        .cost_budgets_for_mission(day_start, until_ms.saturating_add(1), mid)
        .map_err(|e| e.to_string())?;
    let mut node_usage = store
        .cost_node_usage(since_ms, until_ms, until_ms)
        .map_err(|e| e.to_string())?;
    let billing_tiers = build_billing_tiers(&answer["models"], &mut node_usage["by_model"], mid);
    let coverage = store
        .cost_coverage_for_mission(since_ms, until_ms, mid)
        .map_err(|e| e.to_string())?;
    let (rec_since, rec_until) = match query.watermark_ms {
        Some(wm) => (wm.saturating_sub(length_ms), wm.saturating_add(1)),
        None => (since_ms, until_ms),
    };
    let reconciliation = store
        .cost_reconciliation(rec_since, rec_until, query)
        .map_err(|e| e.to_string())?;
    if let Value::Object(map) = &mut answer {
        map.insert("window".into(), json!(name));
        map.insert("since_ms".into(), json!(since_ms));
        map.insert("until_ms".into(), json!(until_ms));
        if let Some(m) = mid {
            map.insert("mission".into(), json!(m));
        }
        map.insert("previous".into(), previous);
        map.insert("trend_step_ms".into(), json!(step));
        map.insert("trend".into(), trend);
        map.insert("budgets".into(), budgets);
        map.insert("node_usage".into(), node_usage);
        map.insert("billing_tiers".into(), billing_tiers);
        map.insert("coverage".into(), coverage);
        map.insert("reconciliation".into(), reconciliation);
    }
    Ok(answer)
}

#[derive(Default)]
struct TierAcc {
    input: i64,
    output: i64,
    cache_write: i64,
    cache_read: i64,
    messages: i64,
    usd: f64,
}

impl TierAcc {
    fn add(&mut self, row: &Value, messages: i64) {
        let t = &row["tokens"];
        self.input += t["input"].as_i64().unwrap_or(0);
        self.output += t["output"].as_i64().unwrap_or(0);
        self.cache_write += t["cache_write"].as_i64().unwrap_or(0);
        self.cache_read += t["cache_read"].as_i64().unwrap_or(0);
        self.messages += messages;
        self.usd += row["usd"].as_f64().unwrap_or(0.0);
    }

    fn tokens_json(&self) -> Value {
        json!({
            "input": self.input,
            "output": self.output,
            "cache_write": self.cache_write,
            "cache_read": self.cache_read,
        })
    }
}

fn billing_tier_slug(tier: BillingTier) -> &'static str {
    match tier {
        BillingTier::FixedSubscription {} => "fixed_subscription",
        BillingTier::InternalFree {} => "internal_free",
        BillingTier::PaygApi {} => "payg_api",
        BillingTier::ExternalKey {} => "external_key",
    }
}

fn build_billing_tiers(
    models: &Value,
    node_by_model: &mut Value,
    mission_id: Option<i64>,
) -> Value {
    let (mut fixed, mut free, mut payg, mut ext) = (
        TierAcc::default(),
        TierAcc::default(),
        TierAcc::default(),
        TierAcc::default(),
    );
    let mut fold = |row: &Value, tier: BillingTier, messages: i64| match tier {
        BillingTier::FixedSubscription {} => fixed.add(row, messages),
        BillingTier::InternalFree {} => free.add(row, messages),
        BillingTier::PaygApi {} => payg.add(row, messages),
        BillingTier::ExternalKey {} => ext.add(row, messages),
    };
    for row in models.as_array().into_iter().flatten() {
        let model = row["model"].as_str().unwrap_or("");
        fold(row, classify_billing_tier("", model, false), 0);
    }
    if let Some(rows) = node_by_model.as_array_mut() {
        for row in rows {
            let source = row["source"].as_str().unwrap_or("").to_string();
            let model = row["model"].as_str().unwrap_or("").to_string();
            let tier = classify_billing_tier(&source, &model, source == "astergate_ext");
            if let Some(obj) = row.as_object_mut() {
                obj.insert("tier".into(), json!(billing_tier_slug(tier)));
            }
            if mission_id.is_none() {
                let messages = row["messages"].as_i64().unwrap_or(0);
                fold(row, tier, messages);
            }
        }
    }
    json!({
        "fixed_subscription": { "tokens": fixed.tokens_json(), "messages": fixed.messages, "retail_equiv_usd": fixed.usd },
        "internal_free": { "tokens": free.tokens_json(), "messages": free.messages, "usd": 0.0 },
        "payg_api": { "tokens": payg.tokens_json(), "messages": payg.messages, "estimated_usd": payg.usd },
        "external_key": { "tokens": ext.tokens_json(), "messages": ext.messages, "retail_equiv_usd": ext.usd },
        "owner_cash_estimated_usd": payg.usd,
    })
}

pub(crate) fn reconciliation_query(
    allocation: Option<&str>,
    mission: Option<&str>,
    task: Option<&str>,
    watermark_event_id: Option<&str>,
    watermark_ms: Option<&str>,
) -> Result<ReconciliationQuery, String> {
    let allocation = match allocation.filter(|t| !t.is_empty()) {
        None => AllocationBasis::EstimatedUsd {},
        Some(text) => AllocationBasis::parse(text)
            .ok_or_else(|| format!("allocation is estimated_usd, tokens or none, not {text}"))?,
    };
    let opt_i64 = |name: &str, raw: Option<&str>| -> Result<Option<i64>, String> {
        raw.filter(|t| !t.is_empty())
            .map(|t| t.parse::<i64>().map_err(|_| format!("bad {name} {t}")))
            .transpose()
    };
    let mission_id = opt_i64("mission", mission)?
        .map(|id| {
            (id > 0)
                .then_some(id)
                .ok_or_else(|| format!("mission must be a positive integer, not {id}"))
        })
        .transpose()?;
    Ok(ReconciliationQuery {
        watermark_event_id: opt_i64("watermark_event_id", watermark_event_id)?,
        watermark_ms: opt_i64("watermark_ms", watermark_ms)?,
        allocation,
        task_id: opt_i64("task", task)?,
        mission_id,
        ..ReconciliationQuery::default()
    })
}

pub(crate) fn summary(store: &PostgresStore, name: &str, length_ms: i64) -> Result<Value, String> {
    let until_ms = store.database_now_ms().map_err(|e| e.to_string())?;
    let since_ms = until_ms.saturating_sub(length_ms);
    let mut answer = store
        .cost_summary(since_ms, until_ms)
        .map_err(|e| e.to_string())?;
    if let Value::Object(map) = &mut answer {
        map.insert("window".into(), json!(name));
        map.insert("since_ms".into(), json!(since_ms));
        map.insert("until_ms".into(), json!(until_ms));
    }
    Ok(answer)
}

pub(crate) fn dollars(usd: f64) -> String {
    let cents = (usd * 100.0).round() / 100.0;
    if usd > 0.0 && cents == 0.0 {
        "<$0.01".to_string()
    } else {
        format!("${cents:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::{build_billing_tiers, dollars, reconciliation_query, trend_step, window_of};
    use serde_json::json;

    #[test]
    fn cost_windows_trend_dollars_and_reconciliation_query_contract() {
        assert_eq!(
            (trend_step(86_400_000), trend_step(7 * 86_400_000)),
            (3_600_000, 86_400_000)
        );
        assert_eq!(window_of(None), Ok(("24h", 86_400_000)));
        assert_eq!(window_of(Some("")), Ok(("24h", 86_400_000)));
        assert_eq!(window_of(Some("7d")), Ok(("7d", 604_800_000)));
        assert!(window_of(Some("30d")).is_err());

        for (v, s) in [
            (0.9355, "$0.94"),
            (0.5, "$0.50"),
            (0.001, "<$0.01"),
            (0.0, "$0.00"),
        ] {
            assert_eq!(dollars(v), s);
        }

        assert_eq!(
            reconciliation_query(None, Some("42"), None, None, None)
                .unwrap()
                .mission_id,
            Some(42)
        );
        assert_eq!(
            reconciliation_query(None, Some(""), None, None, None)
                .unwrap()
                .mission_id,
            None
        );
        for bad in ["0", "-3", "abc", "1.5"] {
            assert!(
                reconciliation_query(None, Some(bad), None, None, None).is_err(),
                "{bad}"
            );
        }

        let models = json!([
            { "model": "claude-opus-4-6", "usd": 10.0, "tokens": { "input": 100, "output": 20, "cache_write": 0, "cache_read": 0 } },
            { "model": "model_api/seed-serving", "usd": 4.0, "tokens": { "input": 50, "output": 10, "cache_write": 0, "cache_read": 0 } }
        ]);
        let mut node_rows = json!([
            { "source": "claude", "model": "deepseek/deepseek-flash", "messages": 3, "usd": 0.5, "tokens": { "input": 200, "output": 40, "cache_write": 0, "cache_read": 0 } },
            { "source": "astergate_ext", "model": "gpt-6.3-astra", "messages": 2, "usd": 9.0, "tokens": { "input": 500, "output": 50, "cache_write": 0, "cache_read": 0 } }
        ]);
        let tiers = build_billing_tiers(&models, &mut node_rows, None);
        assert_eq!(node_rows[0]["tier"], "payg_api");
        assert_eq!(node_rows[1]["tier"], "external_key");
        assert_eq!(tiers["fixed_subscription"]["retail_equiv_usd"], 10.0);
        assert_eq!(tiers["internal_free"]["usd"], 0.0);
        assert_eq!(tiers["payg_api"]["estimated_usd"], 0.5);
        assert_eq!(tiers["payg_api"]["messages"], 3);
        assert_eq!(tiers["external_key"]["retail_equiv_usd"], 9.0);
        assert_eq!(tiers["external_key"]["messages"], 2);
        assert_eq!(tiers["owner_cash_estimated_usd"], 0.5);

        let scoped = build_billing_tiers(&models, &mut node_rows, Some(42));
        assert_eq!(node_rows[0]["tier"], "payg_api");
        assert_eq!(node_rows[1]["tier"], "external_key");
        assert_eq!(scoped["fixed_subscription"]["retail_equiv_usd"], 10.0);
        assert_eq!(scoped["payg_api"]["estimated_usd"], 0.0);
        assert_eq!(scoped["payg_api"]["messages"], 0);
        assert_eq!(scoped["external_key"]["retail_equiv_usd"], 0.0);
        assert_eq!(scoped["external_key"]["messages"], 0);
        assert_eq!(scoped["owner_cash_estimated_usd"], 0.0);
    }
}
