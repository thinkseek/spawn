//! `spawn scorecard delivery` and `/api/scorecard/delivery`: read-only delivery outcome report.

use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_core::coord::{
    IntentDrift, delivery_conservation_metrics, evaluate_conservation_witnesses,
    format_intent_drift_summary, parse_intent_dsl,
};
use spawn_postgres::PostgresStore;

use super::time::format_rfc3339;
use super::{Failure, Query, When, parse_query, validate_query, window};

const USAGE: &str = "usage: spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]";
pub(crate) const DELIVERY_CONSERVATION_INTENT: &str =
    include_str!("../../../../spec/intent/delivery-conservation.intent");

pub(crate) fn evaluate_delivery_intent_drift(report: &Value) -> Vec<IntentDrift> {
    parse_intent_dsl(DELIVERY_CONSERVATION_INTENT)
        .map(|chain| {
            evaluate_conservation_witnesses(&chain, &delivery_conservation_metrics(report))
        })
        .unwrap_or_default()
}

pub(crate) fn measure_json(st: &PostgresStore, q: &Query, tasks: bool) -> Result<Value, Failure> {
    let (mission, since, until) = parse_query(q)?;
    let err = |e: spawn_core::port::StoreError| Failure::Record(e.to_string());
    let now = match (since, until) {
        (Some(When::At(_)), Some(When::At(_))) => 0,
        _ => st.database_now_ms().map_err(err)?,
    };
    let win = window(since, until, now)?;
    let mut out = st
        .delivery_outcome_report(win.since, win.until, mission)
        .map_err(err)?;
    let drifts = evaluate_delivery_intent_drift(&out);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("intent_drift".into(), json!(drifts));
        if tasks {
            let rows = st
                .delivery_outcome_tasks(win.since, win.until, mission)
                .map_err(err)?;
            obj.insert("tasks".into(), json!(rows));
        }
    }
    Ok(out)
}

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let (mut q, mut as_json, mut tasks, mut it) = (Query::default(), false, false, args.iter());
    while let Some(arg) = it.next() {
        let mut val = || {
            let v = it.next().filter(|s| !s.starts_with("--")).cloned();
            v.ok_or_else(|| format!("{arg} needs a value; {USAGE}"))
        };
        match arg.as_str() {
            "--json" => as_json = true,
            "--tasks" => tasks = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(0);
            }
            "--mission" => q.mission = Some(val()?),
            "--since" => q.since = Some(val()?),
            "--until" => q.until = Some(val()?),
            other => return Err(format!("unexpected argument {other}; {USAGE}")),
        }
    }
    validate_query(&q).map_err(|e| e.to_string())?;
    let val = measure_json(&crate::open_store()?, &q, tasks).map_err(|e| e.to_string())?;
    let out = if as_json {
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    } else {
        format_report(&val)
    };
    println!("{out}");
    Ok(0)
}

#[rustfmt::skip]
fn kv(val: &Value, unit: &str) -> String {
    let mut xs: Vec<_> = val.as_object().into_iter().flatten().collect();
    xs.sort_by_key(|(k, n)| (std::cmp::Reverse(n.as_u64()), *k));
    if xs.is_empty() { return "none".into(); }
    xs.into_iter().map(|(k, n)| format!("{k}={n}{unit}")).collect::<Vec<_>>().join(", ")
}

#[rustfmt::skip]
fn brief(val: &Value) -> String {
    if let Some(m) = val.as_object() {
        let xs: Vec<_> = m.iter().filter_map(|(k, v)| {
            let s = brief(v);
            (!matches!(s.as_str(), "0" | "0.0" | "none")).then(|| format!("{k}={s}"))
        }).collect();
        return if xs.is_empty() { "none".into() } else { xs.join(" ") };
    }
    val.to_string()
}

fn pct(val: &Value) -> String {
    val.as_f64()
        .map_or_else(|| "-".into(), |r| format!("{:.1}%", r * 100.0))
}

#[rustfmt::skip]
fn row(out: &mut String, lbl: &str, ov: &Value, tail: &str) {
    let dur = |k| ov[k].as_i64().map_or_else(|| "-".into(), super::span);
    let acc = format!("{}/{}", ov["accepted_tasks"], ov["closed_tasks"]);
    let (sr, hr, ar) = (pct(&ov["success_rate"]), pct(&ov["human_intervention_rate"]), pct(&ov["ambiguous_intervention_rate"]));
    let (p50, p95) = (dur("delivery_p50_ms"), dur("delivery_p95_ms"));
    let landed = ov["cost"]["landed_usd"].as_f64().unwrap_or(0.0);
    let line = format!("  {lbl:<18} {acc:>9} {sr:>7} {p50:>6}/{p95:<6} {hr:>8} {ar:>7} {landed:>9.4}  {tail}\n");
    out.push_str(&line);
}

#[rustfmt::skip]
pub(crate) fn format_report(rep: &Value) -> String {
    let (cov, ov) = (&rep["coverage"], &rep["overall"]);
    let sc = match rep["mission_id"].as_i64() { Some(id) => format!("mission #{id}"), None => "fleet".into() };
    let st = match cov["meets_target"].as_bool() { Some(true) => "OK >=95%", Some(false) => "BELOW 95%", None => "no tasks" };
    let (since, until) = (format_rfc3339(rep["since_ms"].as_i64().unwrap_or(0)), format_rfc3339(rep["until_ms"].as_i64().unwrap_or(0)));
    let mode = rep["window_mode"].as_str().unwrap_or("cohort_created");
    let mut out = format!("spawn delivery outcome ({sc}) {since} to {until} [window_mode={mode}]\n");
    let _ = writeln!(out, "coverage: {} ({}/{}; in_flight={}, unknown={}) [{}] {}", pct(&cov["coverage_rate"]), cov["classified_tasks"], cov["window_tasks"], cov["in_flight_tasks"], cov["unknown_tasks"], st, kv(&cov["gaps"], ""));
    out.push_str("\nscope               acc/clos    rate    p50/p95    human   ambig  landed$  detail\n");
    row(&mut out, "overall", ov, &format!("fail=[{}]", kv(&ov["failure_reasons"], "")));
    for it in rep["by_task_type"].as_array().into_iter().flatten() {
        row(&mut out, it["task_type"].as_str().unwrap_or("?"), it, &kv(&it["failure_reasons"], ""));
    }
    for it in rep["by_mission"].as_array().into_iter().flatten() {
        let lbl = format!("#{} {}", it["mission_id"], it["accept_mode"].as_str().unwrap_or("?"));
        let title: String = it["title"].as_str().unwrap_or("").chars().take(48).collect();
        row(&mut out, &lbl, it, &title);
    }
    for (label, val) in [
        ("axis1 wall_clock_ms", &ov["wall_clock_ms"]), ("axis2 compute_ms", &ov["compute_ms"]),
        ("axis2 queue_ms", &ov["queue_ms"]), ("axis2 job_counts", &ov["job_counts"]),
        ("axis3 cost", &ov["cost"]), ("axis4 events", &ov["events"]), ("axis5 actors", &ov["actors"]),
        ("axis6 activity_window", &rep["activity_window"]),
    ] {
        let _ = writeln!(out, "{label}: {}", brief(val));
    }
    let _ = writeln!(out, "conservation: wall_gap={} unclassified={}", ov["wall_gap_ms"], ov["unclassified_events"]);
    let drifts: Vec<IntentDrift> = serde_json::from_value(rep["intent_drift"].clone()).unwrap_or_else(|_| evaluate_delivery_intent_drift(rep));
    let _ = writeln!(out, "{}", format_intent_drift_summary(&drifts, 400));
    for tk in rep["tasks"].as_array().into_iter().flatten() {
        let (id, mid, tt, oc) = (&tk["task_id"], &tk["mission_id"], &tk["task_type"], &tk["outcome"]);
        let _ = writeln!(out, "  #{id} m#{mid} {tt} {oc} actors={} wall={}ms events={}", brief(&tk["actors"]), tk["wall_clock_ms"]["total_ms"], brief(&tk["events"]));
    }
    for note in rep["signal_limitations"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "  note: {}", note.as_str().unwrap_or(""));
    }
    out
}
