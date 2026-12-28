//! `status`, `fleet`, and `tail`: read-only views of the fleet log and tasks.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_core::id::SessionId;

use crate::Flags;
use crate::config::{open_store, print_pretty};

pub(crate) const STATUS_USAGE: &str = "usage: spawn status [--json] [--all]\n      \
                                       (single-command overview of active fleet sessions, open tasks, and\n       \
                                       uncleared alerts; the human table is the default and its heading\n       \
                                       summarizes the live session count, while stable JSON is selected with\n       \
                                       --json and every JSON session row carries its true `live` bool;\n       \
                                       --all also lists ended sessions, each with `live: false`)";

pub(crate) const FLEET_USAGE: &str = "usage: spawn fleet\n      \
                                      (every session the login may read, with its judgement, as JSON)";

pub(crate) const TAIL_USAGE: &str = "usage: spawn tail --session <session id> [--events N]\n      \
                                     (one session's latest judgement, newest events, judgements and\n       \
                                     commands, as JSON; --events: 1 to 200, default 20)";

pub(crate) const TRACE_USAGE: &str = "usage: spawn trace --task <id> [--json]\n       spawn trace --summary [--since <90s|30m|2h|1d|ms>] [--json]\n      (read-only task causal trace: sessions, remote jobs, retries,\n       failovers, gate/rework stages, model/gate/queue time, and\n       tokens/USD with explicit unpriced and missing-data counts; --summary\n       aggregates the latest failure/cancellation record per task into\n       gate_rejected, host_fault, timeout, superseded, manual_cancel, and\n       unknown causes, with explicit missing-evidence counts; default --since: 24h)";

const MAX_TASK_TITLE_CHARS: usize = 120;
const MAX_ALERT_TEXT_CHARS: usize = 200;

pub(crate) fn status(flags: &Flags) -> Result<i32, String> {
    if let Some(unknown) = flags.names().next() {
        return Err(format!("unknown flag --{unknown}\n{STATUS_USAGE}"));
    }
    let store = open_store()?;
    let fleet = store.fleet_json().map_err(|e| e.to_string())?;
    let missions = store.mission_board(50).map_err(|e| e.to_string())?;
    let alerts = store.alerts(i64::MAX).map_err(|e| e.to_string())?;
    let now = store.now_ms().map_err(|e| e.to_string())?;
    let report = build_status_report(&fleet, &missions, &alerts, now, flags.switch("all"));
    if flags.switch("json") {
        print_pretty(&report);
    } else {
        print!("{}", format_status_table(&report));
    }
    Ok(0)
}

pub(crate) fn fleet(flags: &Flags) -> Result<i32, String> {
    flags
        .reject_unknown(&[])
        .map_err(|e| format!("{e}\n{FLEET_USAGE}"))?;
    let store = open_store()?;
    let mut fleet = store.fleet_json().map_err(|e| e.to_string())?;
    let host_env = store.host_envelope().unwrap_or(Value::Null);
    let open_waits = store.admission_open_waits().unwrap_or_else(|_| json!([]));
    crate::envelope::enrich_fleet(&mut fleet, &host_env, &open_waits);
    print_pretty(&fleet);
    Ok(0)
}

pub(crate) fn tail(flags: &Flags) -> Result<i32, String> {
    flags
        .reject_unknown(&["session", "events"])
        .map_err(|e| format!("{e}\n{TAIL_USAGE}"))?;
    let store = open_store()?;
    let session = SessionId::new(flags.required("session")?).map_err(|e| e.to_string())?;
    let events = flags
        .get("events")
        .and_then(|t| t.parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 200);
    let tail = store
        .tail_json(&session, events)
        .map_err(|e| e.to_string())?;
    print_pretty(&tail);
    Ok(0)
}

fn parse_trace_task_id(flags: &Flags) -> Result<i64, String> {
    if let Some(unknown) = flags.names().find(|name| *name != "task") {
        return Err(format!("unknown flag --{unknown}\n{TRACE_USAGE}"));
    }
    flags
        .required("task")?
        .parse::<i64>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| format!("--task must be a positive integer\n{TRACE_USAGE}"))
}

pub(crate) fn trace(flags: &Flags) -> Result<i32, String> {
    if flags.switch("summary") {
        if flags.get("task").is_some() {
            return Err(format!(
                "--task and --summary are mutually exclusive\n{TRACE_USAGE}"
            ));
        }
        if let Some(unknown) = flags.names().find(|name| *name != "since") {
            return Err(format!("unknown flag --{unknown}\n{TRACE_USAGE}"));
        }
        let since_text = flags.get("since").unwrap_or_else(|| "24h".to_string());
        let span_ms = crate::alerts::parse_span(&since_text)
            .filter(|ms| *ms > 0)
            .ok_or_else(|| {
                format!("--since must be a positive span (90s, 30m, 2h, 1d) or ms\n{TRACE_USAGE}")
            })?;
        let store = open_store()?;
        let until_ms = store.now_ms().map_err(|e| e.to_string())?;
        let since_ms = until_ms.saturating_sub(span_ms);
        let evidence = store
            .task_failure_evidence(since_ms, until_ms)
            .map_err(|e| e.to_string())?;
        let report = build_failure_summary(&evidence, since_ms, until_ms);
        if flags.switch("json") {
            print_pretty(&report);
        } else {
            print!("{}", format_failure_summary(&report));
        }
        return Ok(0);
    }
    if flags.get("since").is_some() {
        return Err(format!("--since requires --summary\n{TRACE_USAGE}"));
    }
    let task_id = parse_trace_task_id(flags)?;
    let store = open_store()?;
    let report = store
        .task_trace(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task {task_id} not found"))?;
    if flags.switch("json") {
        print_pretty(&report);
    } else {
        print!("{}", format_trace_table(&report));
    }
    Ok(0)
}

const ROOT_CAUSES: [&str; 6] = [
    "gate_rejected",
    "host_fault",
    "timeout",
    "superseded",
    "manual_cancel",
    "unknown",
];

fn nonempty_text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn is_timeout_reason(reason: &str) -> bool {
    ["timeout", "timed out", "deadline exceeded"]
        .iter()
        .any(|needle| reason.contains(needle))
}

fn failure_bucket(event: &Value) -> &'static str {
    let kind = event["type"].as_str().unwrap_or("");
    let verdict = event["verdict"].as_str().unwrap_or("");
    let class = event["class"].as_str().unwrap_or("");
    let reason = event["reason"].as_str().unwrap_or("").to_ascii_lowercase();
    let successor = !event["reissued_as"].is_null() || !event["reassigned_as"].is_null();
    let superseded_reason = [
        "superseded",
        "newer main",
        "newer task",
        "reissued as",
        "reassigned as",
    ]
    .iter()
    .any(|needle| reason.contains(needle));
    if verdict == "stale" || class == "superseded" || successor || superseded_reason {
        return "superseded";
    }
    if matches!(verdict, "rejected" | "conflict" | "incompatible") {
        return "gate_rejected";
    }
    if matches!(verdict, "host_fault" | "no_room" | "aborted") || class == "infrastructure" {
        return if is_timeout_reason(&reason) {
            "timeout"
        } else {
            "host_fault"
        };
    }
    if matches!(kind, "task.aborted" | "task.cancelled" | "task.over_budget") {
        if is_timeout_reason(&reason) {
            return "timeout";
        }
        if reason.contains("host fault")
            || reason.contains("host_fault")
            || reason.contains("infrastructure failure")
            || reason.contains("runner failed")
        {
            return "host_fault";
        }
        let yielded = event["yielded"].as_bool().unwrap_or(false);
        let manual_reason = reason.contains("manual")
            || reason.contains("owner requested")
            || reason.contains("user requested");
        if kind == "task.cancelled"
            && !yielded
            && (nonempty_text(&event["by"]).is_some() || manual_reason)
        {
            return "manual_cancel";
        }
    }
    "unknown"
}

fn upsert_failure_task(tasks: &mut BTreeMap<i64, Value>, row: &Value) {
    let Some(task_id) = row["task_id"].as_i64() else {
        return;
    };
    let entry = tasks.entry(task_id).or_insert_with(|| {
        json!({
            "task_id": task_id,
            "mission_id": Value::Null,
            "state": Value::Null,
            "updated_at_ms": Value::Null,
            "latest_event": Value::Null,
        })
    });
    for field in ["mission_id", "state", "updated_at_ms"] {
        if !row[field].is_null() {
            entry[field] = row[field].clone();
        }
    }
    let Some(event_id) = row["event"]["id"].as_i64() else {
        return;
    };
    let replace = entry["latest_event"]["id"]
        .as_i64()
        .is_none_or(|previous| event_id >= previous);
    if replace {
        entry["latest_event"] = row["event"].clone();
    }
}

fn build_failure_summary(evidence: &Value, since_ms: i64, until_ms: i64) -> Value {
    let events = evidence["events"].as_array();
    let cancelled = evidence["cancelled_tasks"].as_array();
    let empty = Vec::new();
    let events = events.unwrap_or(&empty);
    let cancelled = cancelled.unwrap_or(&empty);
    let mut tasks = BTreeMap::new();
    let mut missing_task_id = 0_u64;
    let mut missing_mission_task = 0_u64;
    for row in events {
        if row["task_id"].as_i64().is_none() {
            missing_task_id += 1;
            continue;
        }
        if row["mission_task_id"].is_null() {
            missing_mission_task += 1;
        }
        upsert_failure_task(&mut tasks, row);
    }
    for row in cancelled {
        upsert_failure_task(&mut tasks, row);
    }

    let mut buckets: BTreeMap<String, u64> = ROOT_CAUSES
        .iter()
        .map(|bucket| ((*bucket).to_string(), 0))
        .collect();
    let mut cancelled_without_event = 0_u64;
    let mut without_cause_detail = 0_u64;
    let mut unclassified = 0_u64;
    let mut rows = Vec::with_capacity(tasks.len());
    for (task_id, task) in tasks {
        let event = &task["latest_event"];
        let bucket = if event.is_null() {
            cancelled_without_event += 1;
            without_cause_detail += 1;
            "unknown"
        } else {
            let has_detail = ["verdict", "reason", "by"]
                .iter()
                .any(|field| nonempty_text(&event[field]).is_some());
            if !has_detail {
                without_cause_detail += 1;
            }
            failure_bucket(event)
        };
        *buckets.entry(bucket.to_string()).or_insert(0) += 1;
        if bucket == "unknown" {
            unclassified += 1;
        }
        rows.push(json!({
            "task_id": task_id,
            "mission_id": task["mission_id"],
            "state": task["state"],
            "updated_at_ms": task["updated_at_ms"],
            "bucket": bucket,
            "event_id": event["id"],
            "event_at_ms": event["at_ms"],
            "event_type": event["type"],
            "verdict": event["verdict"],
            "reason": event["reason"],
            "by": event["by"],
        }));
    }
    json!({
        "schema_version": 1,
        "window": {"since_ms": since_ms, "until_ms": until_ms},
        "basis": "latest_matching_failure_or_cancellation_event_per_task",
        "totals": {
            "tasks": rows.len(),
            "matching_events": events.len(),
            "cancelled_task_rows": cancelled.len(),
        },
        "buckets": buckets,
        "missing": {
            "events_without_task_id": missing_task_id,
            "events_without_mission_task": missing_mission_task,
            "cancelled_tasks_without_event": cancelled_without_event,
            "tasks_without_cause_detail": without_cause_detail,
            "unclassified_tasks": unclassified,
        },
        "tasks": rows,
    })
}

fn format_failure_summary(report: &Value) -> String {
    let mut out = String::new();
    let window = &report["window"];
    let totals = &report["totals"];
    let _ = writeln!(
        out,
        "SPAWN TRACE SUMMARY since={} until={} tasks={} events={}",
        window["since_ms"], window["until_ms"], totals["tasks"], totals["matching_events"]
    );
    for bucket in ROOT_CAUSES {
        let _ = writeln!(out, "  {bucket:<14} {}", report["buckets"][bucket]);
    }
    let missing = &report["missing"];
    let _ = writeln!(
        out,
        "MISSING events_without_task_id={} events_without_mission_task={} \
         cancelled_tasks_without_event={} tasks_without_cause_detail={} unclassified={}",
        missing["events_without_task_id"],
        missing["events_without_mission_task"],
        missing["cancelled_tasks_without_event"],
        missing["tasks_without_cause_detail"],
        missing["unclassified_tasks"]
    );
    for task in report["tasks"].as_array().into_iter().flatten() {
        let reason = task["reason"]
            .as_str()
            .map(|text| format!(" reason={}", collapse_single_line(text, 160)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  T{} mission={} state={} {} event={}{reason}",
            task["task_id"], task["mission_id"], task["state"], task["bucket"], task["event_id"]
        );
    }
    out
}

fn is_open_task_state(state: &str, mission_has_gate: bool) -> bool {
    matches!(
        state,
        "assigned" | "delivered" | "reported" | "revise" | "landing"
    ) || (state == "accepted" && mission_has_gate)
}

fn collapse_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut clipped: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect();
    clipped.push_str("...");
    clipped
}

fn collect_sessions(fleet: &Value, include_ended: bool) -> (u64, u64, u64, Vec<Value>) {
    let rows = fleet.as_array().map_or(&[][..], Vec::as_slice);
    let (mut attention_count, mut live_count) = (0_u64, 0_u64);
    let mut projected_rows: Vec<(String, String, Value)> = Vec::new();
    for row in rows {
        let live = row["live"].as_bool().unwrap_or(false);
        let attention = row["attention"].as_bool().unwrap_or(false);
        if live {
            live_count = live_count.saturating_add(1);
            if attention {
                attention_count = attention_count.saturating_add(1);
            }
        }
        if !include_ended && !live {
            continue;
        }
        let agent_id = row["agent_id"].as_str().unwrap_or("").to_string();
        let session_id = row["session_id"].as_str().unwrap_or("").to_string();
        let projected = json!({
            "session_id": session_id, "agent_id": agent_id,
            "state": row["state"].as_str().unwrap_or("UNKNOWN"), "live": live,
            "engine": row.get("engine").and_then(Value::as_str), "attention": attention,
            "last_event_at_ms": row.get("last_event_at_ms").and_then(Value::as_i64),
        });
        projected_rows.push((agent_id, session_id, projected));
    }
    projected_rows.sort_by(|l, r| l.0.cmp(&r.0).then_with(|| l.1.cmp(&r.1)));
    let total = u64::try_from(rows.len()).unwrap_or(u64::MAX);
    (
        total,
        attention_count,
        live_count,
        projected_rows.into_iter().map(|(_, _, v)| v).collect(),
    )
}

fn collect_open_tasks(missions: &Value) -> Vec<Value> {
    let mut items: Vec<(i64, i64, Value)> = Vec::new();
    for mission in missions["missions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
    {
        let Some(mission_id) = mission["id"].as_i64() else {
            continue;
        };
        let has_gate = !mission["gate"].is_null();
        for task in mission["tasks"].as_array().map_or(&[][..], Vec::as_slice) {
            let Some(id) = task["id"].as_i64() else {
                continue;
            };
            let state = task["state"].as_str().unwrap_or("");
            if !is_open_task_state(state, has_gate) {
                continue;
            }
            let first = task["brief"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("-");
            items.push((
                mission_id,
                id,
                json!({
                    "id": id, "mission_id": mission_id, "state": state,
                    "kind": task.get("kind").and_then(Value::as_str),
                    "agent_id": task.get("agent_id").and_then(Value::as_str),
                    "session_id": task.get("session_id").and_then(Value::as_str),
                    "difficulty": task.get("difficulty").and_then(Value::as_str),
                    "preset_id": task.get("preset_id").and_then(Value::as_str),
                    "served_model": task.get("served_model").and_then(Value::as_str),
                    "title": collapse_single_line(first, MAX_TASK_TITLE_CHARS),
                    "updated_at_ms": task.get("updated_at_ms").and_then(Value::as_i64),
                }),
            ));
        }
    }
    items.sort_by_key(|(m, id, _)| (*m, *id));
    items.into_iter().map(|(_, _, v)| v).collect()
}

fn collect_open_alerts(alerts: &Value) -> Vec<Value> {
    let mut items: Vec<(i64, String, Value)> = Vec::new();
    for alert in alerts.as_array().map_or(&[][..], Vec::as_slice) {
        if alert["state"].as_str() != Some("open") {
            continue;
        }
        let key = alert["key"].as_str().unwrap_or("").to_string();
        let fired = alert.get("fired_at_ms").and_then(Value::as_i64);
        items.push((
            fired.unwrap_or(0),
            key.clone(),
            json!({
                "key": key, "kind": alert["kind"].as_str().unwrap_or("unknown"),
                "subject": alert["subject"].as_str().unwrap_or("-"), "state": "open",
                "fired_at_ms": fired,
                "text": collapse_single_line(alert["text"].as_str().unwrap_or("-"), MAX_ALERT_TEXT_CHARS),
            }),
        ));
    }
    items.sort_by(|l, r| l.0.cmp(&r.0).then_with(|| l.1.cmp(&r.1)));
    items.into_iter().map(|(_, _, v)| v).collect()
}

pub(crate) fn build_status_report(
    fleet: &Value,
    missions: &Value,
    alerts: &Value,
    generated_at_ms: i64,
    include_ended: bool,
) -> Value {
    let (sessions_total, sessions_attention, sessions_live, sessions) =
        collect_sessions(fleet, include_ended);
    let tasks = collect_open_tasks(missions);
    let open_alerts = collect_open_alerts(alerts);
    json!({
        "schema_version": 1, "generated_at_ms": generated_at_ms,
        "summary": {
            "sessions_total": sessions_total, "sessions_live": sessions_live,
            "sessions_attention": sessions_attention,
            "open_tasks": u64::try_from(tasks.len()).unwrap_or(u64::MAX),
            "open_alerts": u64::try_from(open_alerts.len()).unwrap_or(u64::MAX),
        },
        "sessions": sessions, "tasks": tasks, "alerts": open_alerts,
    })
}

fn render_section(
    out: &mut String,
    title: &str,
    header: &str,
    rows: &[Value],
    fmt_row: impl Fn(&mut String, &Value),
) {
    let _ = writeln!(out, "\n{title}");
    if rows.is_empty() {
        out.push_str("  (none)\n");
        return;
    }
    let _ = writeln!(out, "{header}");
    for row in rows {
        fmt_row(out, row);
    }
}

pub(crate) fn format_status_table(report: &Value) -> String {
    let s = &report["summary"];
    let (live, total, att, open_t, open_a) = (
        s["sessions_live"].as_u64().unwrap_or(0),
        s["sessions_total"].as_u64().unwrap_or(0),
        s["sessions_attention"].as_u64().unwrap_or(0),
        s["open_tasks"].as_u64().unwrap_or(0),
        s["open_alerts"].as_u64().unwrap_or(0),
    );
    let mut out = String::new();
    let _ = writeln!(
        out,
        "SPAWN STATUS  sessions: {live} live ({total} total, {att} attention)  tasks: {open_t} open  alerts: {open_a} open"
    );
    let slice = |k: &str| report[k].as_array().map_or(&[][..], Vec::as_slice);
    render_section(
        &mut out,
        &format!("SESSIONS ({live} live)"),
        &format!(
            "  {:<24} {:<28} {:<10} {:<8} ATTN",
            "AGENT", "SESSION", "STATE", "ENGINE"
        ),
        slice("sessions"),
        |o, r| {
            let attn = if r["attention"].as_bool() == Some(true) {
                "yes"
            } else {
                "no"
            };
            let _ = writeln!(
                o,
                "  {:<24} {:<28} {:<10} {:<8} {attn}",
                r["agent_id"].as_str().unwrap_or("-"),
                r["session_id"].as_str().unwrap_or("-"),
                r["state"].as_str().unwrap_or("UNKNOWN"),
                r["engine"].as_str().unwrap_or("-"),
            );
        },
    );
    render_section(
        &mut out,
        &format!("OPEN TASKS ({open_t})"),
        &format!(
            "  {:<6} {:<5} {:<10} {:<4} {:<20} TITLE",
            "TASK", "MIS", "STATE", "DIFF", "WORKER"
        ),
        slice("tasks"),
        |o, t| {
            let _ = writeln!(
                o,
                "  {:<6} {:<5} {:<10} {:<4} {:<20} {}",
                format!("T{}", t["id"].as_i64().unwrap_or(0)),
                format!("M{}", t["mission_id"].as_i64().unwrap_or(0)),
                t["state"].as_str().unwrap_or("-"),
                t["difficulty"].as_str().unwrap_or("-"),
                t["agent_id"].as_str().unwrap_or("-"),
                t["title"].as_str().unwrap_or("-"),
            );
        },
    );
    render_section(
        &mut out,
        &format!("OPEN ALERTS ({open_a})"),
        &format!("  {:<22} {:<20} TEXT", "KIND", "SUBJECT"),
        slice("alerts"),
        |o, a| {
            let _ = writeln!(
                o,
                "  {:<22} {:<20} {}",
                a["kind"].as_str().unwrap_or("-"),
                a["subject"].as_str().unwrap_or("-"),
                a["text"].as_str().unwrap_or("-"),
            );
        },
    );
    out
}

fn format_duration_ms(ms: i64) -> String {
    fn scaled(ms: i64, unit: i64, suffix: &str) -> String {
        let tenths = ms.saturating_mul(10) / unit;
        format!("{}.{}{}", tenths / 10, tenths % 10, suffix)
    }
    if ms >= 60_000 {
        scaled(ms, 60_000, "m")
    } else if ms >= 1_000 {
        scaled(ms, 1_000, "s")
    } else {
        format!("{ms}ms")
    }
}

fn opt_dur(v: &Value, base: Option<i64>) -> String {
    v.as_i64().map_or_else(
        || "-".to_string(),
        |ms| format_duration_ms(base.map_or(ms, |b| ms.saturating_sub(b))),
    )
}

fn str_or<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("-")
}

fn trace_cost(cost: &Value) -> String {
    let unpriced = cost["unpriced_tokens"].as_u64().unwrap_or(0);
    let messages = cost["messages"].as_u64().unwrap_or(0);
    match (cost["usd"].as_f64(), unpriced, messages) {
        (None, 0, 0) => "no usage".to_string(),
        (None, tokens, _) if tokens > 0 => format!("unpriced ({tokens} tokens)"),
        (None, _, _) => "USD unavailable".to_string(),
        (Some(usd), 0, _) => format!("${usd:.4}"),
        (Some(usd), tokens, _) => format!("${usd:.4} known + {tokens} unpriced tokens"),
    }
}

fn trace_recovery_summary(event: &Value) -> String {
    let kind = event["kind"].as_str().unwrap_or("unknown");
    let job = event["new_job_id"]
        .as_str()
        .or_else(|| event["fallback_job_id"].as_str())
        .or_else(|| event["record"]["job_id"].as_str())
        .unwrap_or("-");
    match kind {
        "retry_scheduled" => format!(
            "retry #{} job {} next={} fault={}",
            event["record"]["attempt"].as_u64().unwrap_or(0),
            job,
            event["next_retry_at_ms"].as_i64().unwrap_or(0),
            str_or(&event["fault"], "kind")
        ),
        "wake_consumed" => format!("wake #{} -> {job}", event["wake_seq"].as_u64().unwrap_or(0)),
        _ => format!("{kind} job {job}"),
    }
}

fn write_trace_summary(out: &mut String, report: &Value) {
    let (task, cost, missing) = (&report["task"], &report["cost"], &report["missing"]);
    let model = task["model_label"]
        .as_str()
        .or_else(|| task["model"].as_str())
        .unwrap_or("-");
    let _ = writeln!(
        out,
        "SPAWN TRACE T{} M{} {}  preset={} model={model} revisions={} rejections={} gated={}",
        task["id"].as_i64().unwrap_or(0),
        task["mission_id"].as_i64().unwrap_or(0),
        str_or(task, "state"),
        str_or(task, "preset_id"),
        task["revisions"].as_i64().unwrap_or(0),
        task["quality_rejections"].as_i64().unwrap_or(0),
        task["gated"].as_bool().unwrap_or(false),
    );
    let _ = writeln!(
        out,
        "TIME model {}  gate {}  queue {}",
        opt_dur(&report["time"]["model_ms"], None),
        opt_dur(&report["time"]["gate_ms"], None),
        opt_dur(&report["time"]["queue_ms"], None),
    );
    let _ = writeln!(
        out,
        "COST {}  messages={} priced={} unpriced={}",
        trace_cost(cost),
        cost["messages"].as_u64().unwrap_or(0),
        cost["priced_messages"].as_u64().unwrap_or(0),
        cost["unpriced_messages"].as_u64().unwrap_or(0),
    );
    let counts = [
        "jobs_without_lease",
        "terminal_jobs_without_finish",
        "jobs_without_usage",
        "cost_rows_linked_by_execution",
        "recovery_events_unparsed",
    ]
    .map(|k| format!("{k}={}", missing[k].as_u64().unwrap_or(0)))
    .join(" ");
    let _ = writeln!(out, "MISSING {counts}");
}

pub(crate) fn format_trace_table(report: &Value) -> String {
    let created = Some(report["task"]["created_at_ms"].as_i64().unwrap_or(0));
    let mut out = String::new();
    write_trace_summary(&mut out, report);
    let slice = |key: &str| report[key].as_array().map_or(&[][..], Vec::as_slice);

    render_section(
        &mut out,
        "SESSIONS",
        "  SESSION                      OFFSET     OBS        EXECUTIONS",
        slice("sessions"),
        |o, s| {
            let execs = s["executions"]
                .as_array()
                .map(|r| {
                    r.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let _ = writeln!(
                o,
                "  {:<28} {:<10} {:<10} {execs}",
                str_or(s, "session_id"),
                opt_dur(&s["first_at_ms"], created),
                s["observations"].as_u64().unwrap_or(0),
            );
        },
    );
    render_section(
        &mut out,
        "JOBS",
        "  JOB                  KIND   STATE        MODEL            NODE       QUEUE/RUN",
        slice("jobs"),
        |o, j| {
            let _ = writeln!(
                o,
                "  {:<20} {:<6} {:<12} {:<16} {:<10} {}/{}",
                str_or(j, "job_id"),
                str_or(j, "kind"),
                str_or(j, "state"),
                str_or(j, "model"),
                str_or(j, "node_id"),
                opt_dur(&j["queue_ms"], None),
                opt_dur(&j["run_ms"], None),
            );
        },
    );
    render_section(
        &mut out,
        "RECOVERY / RETRY / FAILOVER EDGES",
        "  OFFSET     EVENT",
        slice("recovery"),
        |o, e| {
            let _ = writeln!(
                o,
                "  {:<10} {}",
                opt_dur(&e["recorded_at_ms"], created),
                trace_recovery_summary(e),
            );
        },
    );
    let gate_edges: Vec<Value> = slice("stages")
        .iter()
        .filter(|s| {
            matches!(
                s["stage"].as_str(),
                Some("gated" | "reviewed" | "restarted" | "reassigned" | "reissued")
            )
        })
        .cloned()
        .collect();
    render_section(
        &mut out,
        "GATE / REWORK EDGES",
        "  OFFSET     STAGE          VERDICT",
        &gate_edges,
        |o, s| {
            let _ = writeln!(
                o,
                "  {:<10} {:<14} {:<10}",
                opt_dur(&s["at_ms"], created),
                str_or(s, "stage"),
                str_or(s, "verdict"),
            );
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{Flags, build_status_report, format_status_table, status};

    #[test]
    fn status_rejects_unknown_flag_before_opening_store() {
        let flags = Flags::parse(&["--bogus".into(), "1".into()]).expect("valid flag syntax");
        let err = status(&flags).expect_err("unknown flag must fail");
        assert!(
            err.contains("--bogus") && err.contains("spawn status [--json]"),
            "{err}"
        );
    }

    #[test]
    fn empty_status_report_has_stable_schema_and_renders_none_sections() {
        let report =
            build_status_report(&json!([]), &json!({"missions": []}), &json!([]), 42, false);
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["generated_at_ms"], 42);
        assert_eq!(
            report["summary"],
            json!({"sessions_total": 0, "sessions_live": 0, "sessions_attention": 0,
                   "open_tasks": 0, "open_alerts": 0})
        );
        assert_eq!(report["sessions"], json!([]));
        assert_eq!(report["tasks"], json!([]));
        assert_eq!(report["alerts"], json!([]));

        let rendered = format_status_table(&report);
        for want in [
            "0 live (0 total, 0 attention)",
            "SESSIONS (0 live)\n  (none)",
            "OPEN TASKS (0)\n  (none)",
            "OPEN ALERTS (0)\n  (none)",
        ] {
            assert!(rendered.contains(want), "{want} in {rendered}");
        }
    }

    fn sample_inputs() -> (Value, Value, Value) {
        let fleet = json!([
            {"session_id": "session_stopped", "agent_id": "agent_worker_1", "state": "WAITING",
             "live": false, "engine": "claude", "attention": true, "last_event_at_ms": 10,
             "launch": {"secret_env": "must-not-appear"},
             "judgement": {"evidence": "must-not-appear"}},
            {"session_id": "session_sup_live", "agent_id": "agent_supervisor", "state": "WORKING",
             "live": true, "engine": "claude", "attention": false, "last_event_at_ms": 200,
             "launch": {"model": "claude-sonnet"}},
            {"session_id": "session_worker_b", "agent_id": "agent_worker_b", "state": "BLOCKED",
             "live": true, "engine": "agy", "attention": true, "last_event_at_ms": 300}
        ]);
        let missions = json!({"missions": [
            {"id": 2, "gate": "/repo/scenarios", "tasks": [
                {"id": 12, "state": "delivered", "kind": "ephemeral", "agent_id": "agent_worker_b",
                 "session_id": "session_worker_b", "difficulty": "l2", "preset_id": "topdown-l2-neon",
                 "served_model": "gemini-3-pro", "brief": "First line title\nSecond line details",
                 "updated_at_ms": 500},
                {"id": 11, "state": "accepted", "kind": "ephemeral",
                 "brief": "Accepted awaiting gate", "updated_at_ms": 400},
                {"id": 10, "state": "landed", "brief": "Done task", "updated_at_ms": 300}
            ]},
            {"id": 1, "gate": null, "tasks": [
                {"id": 9, "state": "accepted", "brief": "Ungated accepted is terminal", "updated_at_ms": 200},
                {"id": 8, "state": "cancelled", "brief": "Cancelled task", "updated_at_ms": 100}
            ]}
        ]});
        let alerts = json!([
            {"key": "k-open", "kind": "controller_behind", "subject": "mission #2", "state": "open",
             "fired_at_ms": 900, "text": "Controller behind\non main",
             "evidence": {"token": "must-not-appear"}},
            {"key": "k-cleared", "kind": "memory_low", "subject": "host", "state": "cleared",
             "fired_at_ms": 800, "text": "Old cleared alert"},
            {"key": "k-notice", "kind": "task_state", "subject": "task #12", "state": "notice",
             "fired_at_ms": 950, "text": "Notice is not open alert"}
        ]);
        (fleet, missions, alerts)
    }

    #[test]
    fn status_report_filters_live_open_items_and_strips_sensitive_fields() {
        let (fleet, missions, alerts) = sample_inputs();
        let report = build_status_report(&fleet, &missions, &alerts, 1_234_567, false);
        assert_eq!(
            report["summary"],
            json!({"sessions_total": 3, "sessions_live": 2, "sessions_attention": 1,
                   "open_tasks": 2, "open_alerts": 1})
        );

        let sessions = report["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["agent_id"], "agent_supervisor");
        assert_eq!(sessions[1]["agent_id"], "agent_worker_b");
        assert_eq!(
            (&sessions[0]["live"], &sessions[1]["live"]),
            (&json!(true), &json!(true))
        );
        assert!(sessions[0].get("launch").is_none() && sessions[0].get("judgement").is_none());

        let tasks = report["tasks"].as_array().expect("tasks array");
        assert_eq!(tasks.len(), 2);
        assert_eq!((&tasks[0]["id"], &tasks[1]["id"]), (&json!(11), &json!(12)));
        assert_eq!(tasks[1]["title"], "First line title");
        assert_eq!(tasks[1]["served_model"], "gemini-3-pro");

        let open_alerts = report["alerts"].as_array().expect("alerts array");
        assert_eq!(open_alerts.len(), 1);
        assert_eq!(open_alerts[0]["key"], "k-open");
        assert_eq!(open_alerts[0]["text"], "Controller behind on main");
        assert!(open_alerts[0].get("evidence").is_none());

        let table = format_status_table(&report);
        for want in ["session_sup_live", "First line title", "controller_behind"] {
            assert!(table.contains(want), "{table}");
        }
        assert!(
            !table.contains("must-not-appear") && !table.contains("session_stopped"),
            "{table}"
        );
    }

    #[test]
    fn status_report_all_includes_ended_sessions_with_true_live_bool() {
        let (fleet, missions, alerts) = sample_inputs();

        let default_report = build_status_report(&fleet, &missions, &alerts, 7, false);
        let default_sessions = default_report["sessions"].as_array().expect("sessions");
        assert_eq!(default_sessions.len(), 2);
        assert!(default_sessions.iter().all(|s| s["live"] == true));
        assert!(
            default_sessions
                .iter()
                .all(|s| s["session_id"] != "session_stopped")
        );

        let all_report = build_status_report(&fleet, &missions, &alerts, 7, true);
        assert_eq!(all_report["summary"]["sessions_total"], 3);
        assert_eq!(all_report["summary"]["sessions_live"], 2);
        assert_eq!(all_report["summary"]["sessions_attention"], 1);

        let sessions = all_report["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 3, "--all must include the ended session");
        assert_eq!(
            (&sessions[0]["session_id"], &sessions[0]["live"]),
            (&json!("session_sup_live"), &json!(true))
        );
        assert_eq!(sessions[1]["session_id"], "session_stopped");
        assert_eq!(sessions[1]["agent_id"], "agent_worker_1");
        assert_eq!(sessions[1]["state"], "WAITING");
        assert_eq!(
            sessions[1]["live"], false,
            "ended row must project live=false"
        );
        assert_eq!(sessions[1]["attention"], true);
        assert_eq!(
            (&sessions[2]["session_id"], &sessions[2]["live"]),
            (&json!("session_worker_b"), &json!(true))
        );

        let table = format_status_table(&all_report);
        for want in [
            "session_stopped",
            "SESSIONS (2 live)",
            "2 live (3 total, 1 attention)",
        ] {
            assert!(table.contains(want), "{table}");
        }
    }

    #[test]
    fn status_accepts_all_switch_in_flag_parser() {
        let flags =
            Flags::parse_with_switches(&["--json".into(), "--all".into()], &["json", "all"])
                .expect("flags");
        assert!(flags.switch("json") && flags.switch("all") && !flags.switch("bogus"));
        assert!(
            Flags::parse_with_switches(&["--all".into(), "stray".into()], &["json", "all"])
                .is_err()
        );
    }
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
mod trace_tests;
