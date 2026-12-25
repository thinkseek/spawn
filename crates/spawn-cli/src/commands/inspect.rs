//! `status`, `fleet`, and `tail`: read-only views of the fleet log and tasks.

use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_core::id::SessionId;

use crate::Flags;
use crate::config::open_store;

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

pub(crate) const TRACE_USAGE: &str = "usage: spawn trace --task <id> [--json]\n      \
                                      (read-only task causal trace: sessions, remote jobs, retries,\n       \
                                      failovers, gate/rework stages, model/gate/queue time, and\n       \
                                      tokens/USD with explicit unpriced and missing-data counts)";

const MAX_TASK_TITLE_CHARS: usize = 120;
const MAX_ALERT_TEXT_CHARS: usize = 200;

fn print_pretty(value: &Value, fallback: &str) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| fallback.to_string())
    );
}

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
        print_pretty(&report, "{}");
    } else {
        print!("{}", format_status_table(&report));
    }
    Ok(0)
}

pub(crate) fn fleet() -> Result<i32, String> {
    let store = open_store()?;
    let mut fleet = store.fleet_json().map_err(|e| e.to_string())?;
    let host_env = store.host_envelope().unwrap_or(Value::Null);
    let open_waits = store.admission_open_waits().unwrap_or_else(|_| json!([]));
    crate::envelope::enrich_fleet(&mut fleet, &host_env, &open_waits);
    print_pretty(&fleet, "[]");
    Ok(0)
}

pub(crate) fn tail(flags: &Flags) -> Result<i32, String> {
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
    print_pretty(&tail, "{}");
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
    let task_id = parse_trace_task_id(flags)?;
    let store = open_store()?;
    let report = store
        .task_trace(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task {task_id} not found"))?;
    if flags.switch("json") {
        print_pretty(&report, "{}");
    } else {
        print!("{}", format_trace_table(&report));
    }
    Ok(0)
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

fn trace_time(report: &Value, key: &str) -> String {
    report["time"][key]
        .as_i64()
        .map_or_else(|| "-".to_string(), format_duration_ms)
}

fn trace_cost(cost: &Value) -> String {
    let unpriced = cost["unpriced_tokens"].as_u64().unwrap_or(0);
    let messages = cost["messages"].as_u64().unwrap_or(0);
    let usd = cost["usd"].as_f64();
    match (usd, unpriced, messages) {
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
            event["fault"]["kind"].as_str().unwrap_or("-")
        ),
        "wake_consumed" => format!("wake #{} -> {job}", event["wake_seq"].as_u64().unwrap_or(0)),
        _ => format!("{kind} job {job}"),
    }
}

fn write_trace_summary(out: &mut String, report: &Value) {
    let task = &report["task"];
    let _ = writeln!(
        out,
        "SPAWN TRACE T{} M{} {}  preset={} model={} revisions={} rejections={} gated={}",
        task["id"].as_i64().unwrap_or(0),
        task["mission_id"].as_i64().unwrap_or(0),
        task["state"].as_str().unwrap_or("-"),
        task["preset_id"].as_str().unwrap_or("-"),
        task["model_label"]
            .as_str()
            .or_else(|| task["model"].as_str())
            .unwrap_or("-"),
        task["revisions"].as_i64().unwrap_or(0),
        task["quality_rejections"].as_i64().unwrap_or(0),
        task["gated"].as_bool().unwrap_or(false),
    );
    let _ = writeln!(
        out,
        "TIME model {}  gate {}  queue {}",
        trace_time(report, "model_ms"),
        trace_time(report, "gate_ms"),
        trace_time(report, "queue_ms"),
    );
    let cost = &report["cost"];
    let _ = writeln!(
        out,
        "COST {}  messages={} priced={} unpriced={}",
        trace_cost(cost),
        cost["messages"].as_u64().unwrap_or(0),
        cost["priced_messages"].as_u64().unwrap_or(0),
        cost["unpriced_messages"].as_u64().unwrap_or(0),
    );
    let missing = &report["missing"];
    let keys = [
        "jobs_without_lease",
        "terminal_jobs_without_finish",
        "jobs_without_usage",
        "cost_rows_linked_by_execution",
        "recovery_events_unparsed",
    ];
    let counts = keys
        .map(|key| format!("{key}={}", missing[key].as_u64().unwrap_or(0)))
        .join(" ");
    let _ = writeln!(out, "MISSING {counts}");
}

pub(crate) fn format_trace_table(report: &Value) -> String {
    let created = report["task"]["created_at_ms"].as_i64().unwrap_or(0);
    let mut out = String::new();
    write_trace_summary(&mut out, report);

    let slice = |key: &str| report[key].as_array().map_or(&[][..], Vec::as_slice);
    render_section(
        &mut out,
        "SESSIONS",
        "  {:<28} {:<10} {:<10} EXECUTIONS",
        slice("sessions"),
        |o, s| {
            let executions = s["executions"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let _ = writeln!(
                o,
                "  {:<28} {:<10} {:<10} {}",
                s["session_id"].as_str().unwrap_or("-"),
                s["first_at_ms"].as_i64().map_or_else(
                    || "-".to_string(),
                    |at| format_duration_ms(at.saturating_sub(created))
                ),
                s["observations"].as_u64().unwrap_or(0),
                executions
            );
        },
    );
    render_section(
        &mut out,
        "JOBS",
        "  {:<20} {:<6} {:<12} {:<16} {:<10} QUEUE/RUN",
        slice("jobs"),
        |o, j| {
            let _ = writeln!(
                o,
                "  {:<20} {:<6} {:<12} {:<16} {:<10} {}/{}",
                j["job_id"].as_str().unwrap_or("-"),
                j["kind"].as_str().unwrap_or("-"),
                j["state"].as_str().unwrap_or("-"),
                j["model"].as_str().unwrap_or("-"),
                j["node_id"].as_str().unwrap_or("-"),
                j["queue_ms"]
                    .as_i64()
                    .map_or_else(|| "-".to_string(), format_duration_ms),
                j["run_ms"]
                    .as_i64()
                    .map_or_else(|| "-".to_string(), format_duration_ms),
            );
        },
    );
    render_section(
        &mut out,
        "RECOVERY / RETRY / FAILOVER EDGES",
        "  {:<10} EVENT",
        slice("recovery"),
        |o, e| {
            let at = e["recorded_at_ms"].as_i64().map_or_else(
                || "-".to_string(),
                |at| format_duration_ms(at.saturating_sub(created)),
            );
            let _ = writeln!(o, "  {:<10} {}", at, trace_recovery_summary(e));
        },
    );
    let gate_edges: Vec<Value> = slice("stages")
        .iter()
        .filter(|stage| {
            matches!(
                stage["stage"].as_str(),
                Some("gated" | "reviewed" | "restarted" | "reassigned" | "reissued")
            )
        })
        .cloned()
        .collect();
    render_section(
        &mut out,
        "GATE / REWORK EDGES",
        "  {:<10} {:<14} {:<10}",
        &gate_edges,
        |o, s| {
            let at = s["at_ms"].as_i64().map_or_else(
                || "-".to_string(),
                |at| format_duration_ms(at.saturating_sub(created)),
            );
            let _ = writeln!(
                o,
                "  {:<10} {:<14} {:<10}",
                at,
                s["stage"].as_str().unwrap_or("-"),
                s["verdict"].as_str().unwrap_or("-"),
            );
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        Flags, build_status_report, format_status_table, format_trace_table, status, trace,
    };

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

    #[test]
    fn trace_rejects_unknown_flag_before_opening_store() {
        let flags = Flags::parse_with_switches(&["--bogus".into(), "1".into()], &["json"])
            .expect("valid flag syntax");
        let err = trace(&flags).expect_err("unknown flag must fail");
        assert!(
            err.contains("--bogus") && err.contains("spawn trace --task <id>"),
            "{err}"
        );
    }

    #[test]
    fn trace_parses_valid_task_flag_and_rejects_non_positive_or_extra_flags() {
        let ok =
            Flags::parse_with_switches(&["--task".into(), "42".into(), "--json".into()], &["json"])
                .expect("valid flags");
        assert_eq!(super::parse_trace_task_id(&ok), Ok(42));
        assert!(ok.switch("json"));

        for bad in ["0", "-5", "abc"] {
            let flags = Flags::parse_with_switches(&["--task".into(), bad.into()], &["json"])
                .expect("syntax");
            let err = trace(&flags).expect_err("non-positive task must fail");
            assert!(err.contains("positive integer"), "{bad}: {err}");
        }

        let extra = Flags::parse_with_switches(
            &["--task".into(), "7".into(), "--extra".into(), "1".into()],
            &["json"],
        )
        .expect("syntax");
        let err = trace(&extra).expect_err("extra flag must fail");
        assert!(err.contains("--extra"), "{err}");
    }

    #[test]
    fn trace_table_never_prints_zero_usd_for_unpriced_tokens() {
        let report = json!({
            "schema_version": 1,
            "task": {"id": 12, "mission_id": 3, "state": "delivered",
                     "preset_id": "p-a", "model_label": "model-a", "revisions": 1,
                     "quality_rejections": 1, "gated": true, "created_at_ms": 1_000},
            "time": {"model_ms": 3_000, "gate_ms": 4_000, "queue_ms": 2_000},
            "cost": {"usd": null, "messages": 2, "priced_messages": 0,
                     "unpriced_messages": 2, "unpriced_tokens": 123,
                     "tokens": {"input": 100, "output": 23}},
            "missing": {"jobs_without_lease": 1, "terminal_jobs_without_finish": 2,
                        "jobs_without_usage": 3, "cost_rows_linked_by_execution": 4,
                        "recovery_events_unparsed": 5},
            "sessions": [{"session_id": "session-a", "executions": ["exec_agent-00000001"],
                          "first_at_ms": 2_000, "observations": 7}],
            "jobs": [{"job_id": "agent-00000001", "kind": "agent", "state": "dead_letter",
                      "model": "model-a", "node_id": "n1", "queue_ms": 1_000, "run_ms": 3_000}],
            "recovery": [{"kind": "retry_scheduled", "recorded_at_ms": 5_000,
                          "next_retry_at_ms": 9_000, "fault": {"kind": "rate_limited"},
                          "record": {"attempt": 1, "job_id": "agent-00000001"}}],
            "stages": [{"stage": "gated", "verdict": "fail", "at_ms": 6_000},
                       {"stage": "reviewed", "verdict": "rejected", "at_ms": 7_000}]
        });
        let table = format_trace_table(&report);
        assert!(table.contains("unpriced (123 tokens)"), "{table}");
        assert!(!table.contains("$0.00"), "{table}");
        for want in [
            "model 3.0s",
            "gate 4.0s",
            "queue 2.0s",
            "session-a",
            "agent-00000001",
            "retry #1",
            "gated",
            "rejected",
            "jobs_without_lease=1",
            "recovery_events_unparsed=5",
        ] {
            assert!(table.contains(want), "{want} in {table}");
        }
    }

    #[test]
    fn trace_table_distinguishes_known_usd_from_unpriced_rows() {
        let cost = json!({"usd": 0.25, "unpriced_tokens": 90});
        assert_eq!(
            super::trace_cost(&cost),
            "$0.2500 known + 90 unpriced tokens"
        );
        assert_eq!(
            super::trace_cost(&json!({"usd": null, "unpriced_tokens": 0, "messages": 0})),
            "no usage"
        );
    }
}
