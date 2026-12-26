//! `spawn scorecard delivery` and `/api/scorecard/delivery`: read-only delivery outcome report.

use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_postgres::{PostgresStore, summarize_delivery_outcomes};

use super::time::format_rfc3339;
use super::{Failure, Query, When, parse_query, validate_query, window};

const USAGE: &str = "usage: spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]";

pub(crate) fn measure_json(st: &PostgresStore, q: &Query, tasks: bool) -> Result<Value, Failure> {
    let (mission, since, until) = parse_query(q)?;
    let err = |e: spawn_core::port::StoreError| Failure::Record(e.to_string());
    let now = match (since, until) {
        (Some(When::At(_)), Some(When::At(_))) => 0,
        _ => st.database_now_ms().map_err(err)?,
    };
    let win = window(since, until, now)?;
    let rows = st.delivery_outcome_tasks(win.since, win.until, mission);
    let rows = rows.map_err(err)?;
    let mut out = summarize_delivery_outcomes(win.since, win.until, mission, &rows);
    if tasks && let Some(obj) = out.as_object_mut() {
        obj.insert("tasks".into(), json!(rows));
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

fn kv(val: &Value, unit: &str) -> String {
    let mut xs: Vec<_> = val.as_object().into_iter().flatten().collect();
    xs.sort_by_key(|(k, n)| (std::cmp::Reverse(n.as_u64()), *k));
    if xs.is_empty() {
        return "none".into();
    }
    let ps: Vec<_> = xs
        .into_iter()
        .map(|(k, n)| format!("{k}={n}{unit}"))
        .collect();
    ps.join(", ")
}

fn pct(val: &Value) -> String {
    val.as_f64()
        .map_or_else(|| "-".into(), |r| format!("{:.1}%", r * 100.0))
}

fn row(out: &mut String, lbl: &str, ov: &Value, tail: &str) {
    let dur = |k| ov[k].as_i64().map_or_else(|| "-".into(), super::span);
    let acc = format!("{}/{}", ov["accepted_tasks"], ov["closed_tasks"]);
    let (sr, ir) = (
        pct(&ov["success_rate"]),
        pct(&ov["human_intervention_rate"]),
    );
    let (p50, p95) = (dur("delivery_p50_ms"), dur("delivery_p95_ms"));
    let wt = dur("system_wasted_ms");
    let line = format!("  {lbl:<18} {acc:>9} {sr:>7} {p50:>6}/{p95:<6} {ir:>8} {wt:>8}  {tail}\n");
    out.push_str(&line);
}

pub(crate) fn format_report(rep: &Value) -> String {
    let (cov, ov) = (&rep["coverage"], &rep["overall"]);
    let sc = match rep["mission_id"].as_i64() {
        Some(id) => format!("mission #{id}"),
        None => "fleet".into(),
    };
    let st = match cov["meets_target"].as_bool() {
        Some(true) => "OK >=95%",
        Some(false) => "BELOW 95%",
        None => "no tasks",
    };
    let since = format_rfc3339(rep["since_ms"].as_i64().unwrap_or(0));
    let until = format_rfc3339(rep["until_ms"].as_i64().unwrap_or(0));
    let (cr, gp) = (pct(&cov["coverage_rate"]), kv(&cov["gaps"], ""));
    let (cls, win) = (&cov["classified_tasks"], &cov["window_tasks"]);
    let (inf, unk) = (&cov["in_flight_tasks"], &cov["unknown_tasks"]);
    let mut out = format!("spawn delivery outcome ({sc}) {since} to {until}\n");
    let hdr = format!("coverage: {cr} ({cls}/{win}; in_flight={inf}, unknown={unk}) [{st}] {gp}\n");
    out.push_str(&hdr);
    out.push_str("\nscope               acc/clos    rate    p50/p95     inter   wasted  detail\n");
    let iv = kv(&ov["interventions_by_signal"], "");
    let fl = kv(&ov["failure_reasons"], "");
    let fr = kv(&ov["system_wasted_by_bucket_secs"], "s");
    let tail = format!(
        "auto={} iv={iv} fail=[{fl}] fric=[{fr}]",
        ov["autonomous_accepted_tasks"]
    );
    row(&mut out, "overall", ov, &tail);
    for it in rep["by_task_type"].as_array().into_iter().flatten() {
        let lbl = it["task_type"].as_str().unwrap_or("?");
        row(&mut out, lbl, it, &kv(&it["failure_reasons"], ""));
    }
    for it in rep["by_mission"].as_array().into_iter().flatten() {
        let lbl = format!(
            "#{} {}",
            it["mission_id"],
            it["accept_mode"].as_str().unwrap_or("?")
        );
        let title: String = it["title"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(48)
            .collect();
        row(&mut out, &lbl, it, &title);
    }
    for tk in rep["tasks"].as_array().into_iter().flatten() {
        let (id, mid, tt) = (&tk["task_id"], &tk["mission_id"], &tk["task_type"]);
        let (oc, tiv) = (&tk["outcome"], kv(&tk["interventions"], ""));
        let ws = tk["system_wasted_ms"].as_u64().unwrap_or(0) / 1000;
        let _ = writeln!(out, "  #{id} m#{mid} {tt} {oc} iv=[{tiv}] wasted={ws}s");
    }
    for note in rep["signal_limitations"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "  note: {}", note.as_str().unwrap_or(""));
    }
    out
}
