//! Private, read-only SWE trajectory JSONL export; outputs stay under `--out` (0700/0600).
use crate::Flags;
use crate::config::open_store;
use serde_json::{Value, json};
use spawn_postgres::swe_dataset::{cost_totals, cost_view, task_lineage};
use spawn_postgres::swe_redact::{Counts, redact_value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
pub(crate) const USAGE: &str = "usage: spawn dataset export --out <dir>\n      (redacted JSONL per finished task: goal, steps, commits, gates, rework, outcome, tokens/cost, model; writes swe-trajectories.jsonl + summary; flags: --since-ms N --until-ms N --limit N --max-steps N --max-text N --include-open)";
const STEP_EVENTS: &str = "command.accepted,command.finished,command.step,tool.started,tool.completed,tool.failed,turn.stopped,execution.started,execution.ended,artifact.committed,model.usage";
const FINISHED: &[&str] = &["landed", "accepted", "cancelled"];
struct Opts {
    out: PathBuf,
    since: Option<i64>,
    until: Option<i64>,
    limit: Option<i64>,
    open: bool,
    max_steps: usize,
    max_text: usize,
}
pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(USAGE.into());
    };
    if verb != "export" {
        return Err(format!(
            "unknown dataset verb `{verb}`; expected export\n{USAGE}"
        ));
    }
    let o = parse_opts(rest)?;
    let store = open_store()?;
    let tasks = store
        .swe_dataset_tasks(o.since, o.until, o.open, o.limit)
        .map_err(err)?;
    let stats = store
        .swe_dataset_state_counts(o.since, o.until)
        .map_err(err)?;
    let sessions: BTreeSet<String> = tasks.iter().flat_map(row_sids).collect();
    let session_ids: Vec<String> = sessions.iter().cloned().collect();
    let names: Vec<String> = STEP_EVENTS.split(',').map(str::to_string).collect();
    let steps_by_session = store
        .swe_dataset_steps(&session_ids, &names)
        .map_err(err)?
        .iter()
        .filter_map(|r| Some((r["session_id"].as_str()?.to_string(), r["steps"].clone())))
        .collect::<BTreeMap<_, _>>();
    let users: BTreeMap<String, Vec<i64>> = tasks
        .iter()
        .filter_map(|r| {
            r["task"]["session_id"]
                .as_str()
                .map(|s| (s.to_string(), num(&r["task"], "id")))
        })
        .fold(BTreeMap::new(), |mut m, (s, id)| {
            m.entry(s).or_default().push(id);
            m
        });
    let now = store.now_ms().map_err(err)?;
    let (mut redaction, mut missing, mut records) =
        (Counts::default(), empty_missing(), Vec::new());
    for row in &tasks {
        let record = shape(row, &steps_by_session, &users, &o, &mut missing);
        let (record, counts) = redact_value(record);
        redaction.merge(&counts);
        records.push(record);
    }
    let included = records.len() as u64;
    let total = stats["total"].as_u64().unwrap_or(included);
    let (tokens, cost_totals) = cost_totals(&records);
    missing["remote_jobs_in_ledger"] = json!(stats["remote_jobs_total"].as_u64().unwrap_or(0));
    let summary = json!({
        "schema_version": 1, "generated_at_ms": now,
        "source": {"current_user": stats["current_user"], "read_only": stats["transaction_read_only"].as_bool().unwrap_or(false),
            "tables": ["mission_tasks","spawn_events","spawn_cost_messages","spawn_remote_jobs"],
            "finished_states": FINISHED, "include_open": o.open, "limit": o.limit,
            "window": {"since_ms": o.since, "until_ms": o.until}, "sessions": sessions.len()},
        "records": included, "tasks_total_in_window": total,
        "tasks_excluded_open": if o.limit.is_some() { Value::Null } else { json!(total.saturating_sub(included)) },
        "task_states": stats["by_state"], "redaction_counts": redaction.to_json(),
        "missing_data": missing,
        "tokens_totals": tokens, "cost_totals": cost_totals,
        "note": "usd_total is null when any cost row lacks usd; tokens include unpriced rows. Line diff stats are not persisted; changed files are in commits[].files."
    });
    write_dataset(&o.out, &records, &summary)?;
    let cost = &summary["cost_totals"];
    let usd = match &cost["usd_total"] {
        Value::Number(n) => n.to_string(),
        _ => "unavailable (unpriced rows)".into(),
    };
    println!(
        "spawn dataset export: {} record(s) -> {}",
        summary["records"],
        o.out.display()
    );
    println!(
        "{}/swe-trajectories.jsonl + swe-summary.json",
        o.out.display()
    );
    println!("redactions: {}", summary["redaction_counts"]);
    println!(
        "missing: {} excluded_open={}",
        summary["missing_data"], summary["tasks_excluded_open"]
    );
    println!(
        "cost: usd={usd} priced={} unpriced_msgs={} unpriced_tokens={}",
        cost["usd_priced_messages"], cost["usd_unpriced_messages"], cost["usd_unpriced_tokens"]
    );
    Ok(0)
}
fn parse_opt<T: std::str::FromStr>(f: &Flags, n: &str, msg: &str) -> Result<Option<T>, String> {
    f.get(n)
        .map(|v| v.parse::<T>().map_err(|_| msg.to_string()))
        .transpose()
}
fn parse_opts(rest: &[String]) -> Result<Opts, String> {
    let f = Flags::parse_with_switches(rest, &["include-open"])?;
    for k in f.names() {
        if !matches!(
            k,
            "out" | "since-ms" | "until-ms" | "limit" | "max-steps" | "max-text"
        ) {
            return Err(format!("unknown flag --{k}\n{USAGE}"));
        }
    }
    let o = Opts {
        out: PathBuf::from(f.required("out")?),
        since: parse_opt(&f, "since-ms", "--since-ms must be integer ms")?,
        until: parse_opt(&f, "until-ms", "--until-ms must be integer ms")?,
        limit: parse_opt(&f, "limit", "--limit must be integer ms")?,
        open: f.switch("include-open"),
        max_steps: parse_opt(&f, "max-steps", "--max-steps must be integer")?.unwrap_or(1000),
        max_text: parse_opt(&f, "max-text", "--max-text must be integer")?.unwrap_or(20_000),
    };
    if o.max_steps == 0 || o.max_text < 64 {
        return Err("--max-steps >=1 and --max-text >=64".into());
    }
    Ok(o)
}
fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}
fn num(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}
fn array(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}
fn strings(v: &Value, limit: usize) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(limit)
        .map(str::to_string)
        .collect()
}
fn row_sids(row: &Value) -> BTreeSet<String> {
    let mut sids = BTreeSet::from([row["task"]["session_id"].as_str().unwrap_or("").to_string()]);
    sids.extend(
        array(&row["control"])
            .iter()
            .filter_map(|c| c["record"]["session_id"].as_str().map(str::to_string)),
    );
    sids.remove("");
    sids
}
fn clip(raw: Option<&str>, max: usize, tail: bool) -> (String, bool) {
    let Some(t) = raw else {
        return (String::new(), false);
    };
    let cs: Vec<char> = t.chars().collect();
    if cs.len() <= max {
        return (t.to_string(), false);
    }
    let mut s = if tail {
        "...".to_string()
    } else {
        String::new()
    };
    if tail {
        s.extend(cs.iter().skip(cs.len() - (max - 3)));
    } else {
        s.extend(cs.iter().take(max - 3));
        s.push_str("...");
    }
    (s, true)
}
fn bump(v: &mut Value, key: &str, n: i64) {
    v[key] = json!(num(v, key) + n);
}
fn empty_missing() -> Value {
    json!({
        "empty_goal": 0, "tasks_without_steps": 0, "tasks_with_truncated_steps": 0,
        "tasks_without_gate_record": 0, "tasks_without_cost_rows": 0, "tasks_with_unpriced_cost": 0,
        "tasks_without_report": 0, "tasks_without_commits": 0, "tasks_without_diff_stats": 0,
        "tasks_without_rework_edges": 0, "remote_jobs_in_ledger": 0, "remote_jobs_attached": 0
    })
}
fn shape(
    row: &Value,
    map: &BTreeMap<String, Value>,
    users: &BTreeMap<String, Vec<i64>>,
    o: &Opts,
    m: &mut Value,
) -> Value {
    let t = &row["task"];
    let (goal, gt) = clip(t["brief"].as_str(), o.max_text, false);
    bump(m, "empty_goal", i64::from(goal.trim().is_empty()));
    let control = array(&row["control"]);
    let (gates, reviews, rw, terminal_at) = control_view(&control);
    let (mut steps, shared) = steps_for(&row_sids(row), map, users);
    steps.sort_by_key(|a| num(a, "event_id"));
    let step_count = steps.len();
    let truncated = steps.len() > o.max_steps;
    steps.truncate(o.max_steps);
    bump(m, "tasks_with_truncated_steps", i64::from(truncated));
    bump(m, "tasks_without_steps", i64::from(steps.is_empty()));
    let commits = commits(&steps);
    bump(m, "tasks_without_commits", i64::from(commits.is_empty()));
    bump(m, "tasks_without_diff_stats", 1);
    let cost = cost_view(&row["cost"]);
    let msgs = num(&cost, "message_count");
    let unpriced = num(&cost, "unpriced_messages");
    bump(m, "tasks_without_cost_rows", i64::from(msgs == 0));
    bump(
        m,
        "tasks_with_unpriced_cost",
        i64::from(msgs > 0 && unpriced > 0),
    );
    let (report, rt) = clip(t["report"].as_str(), o.max_text, false);
    bump(
        m,
        "tasks_without_report",
        i64::from(report.trim().is_empty()),
    );
    let edges = task_lineage(t);
    let has_edge = !edges.as_array().is_some_and(Vec::is_empty)
        || num(t, "revisions") > 0
        || num(t, "quality_rejections") > 0
        || num(&rw, "rejected_reviews") > 0
        || num(&rw, "restarts") + num(&rw, "reroutes") + num(&rw, "steals") > 0;
    bump(m, "tasks_without_rework_edges", i64::from(!has_edge));
    let jobs = array(&row["remote_jobs"]);
    bump(
        m,
        "remote_jobs_attached",
        i64::try_from(jobs.len()).unwrap_or(i64::MAX),
    );
    bump(m, "tasks_without_gate_record", i64::from(gates.is_empty()));
    let closed = terminal_at
        .or_else(|| t["updated_at_ms"].as_i64())
        .unwrap_or(0);
    let reason = terminal_reason(&control);
    let flags = [
        ("no_steps", steps.is_empty()),
        ("no_gate_record", gates.is_empty()),
        ("no_cost_rows", msgs == 0),
        ("cost_unpriced", num(&cost, "unpriced_messages") > 0),
        ("no_report", report.trim().is_empty()),
        ("no_commits", commits.is_empty()),
        ("no_rework_edges", !has_edge),
    ]
    .into_iter()
    .filter(|(_, yes)| *yes)
    .map(|(f, _)| json!(f))
    .collect::<Vec<_>>();
    let state = t["state"].as_str().unwrap_or("unknown").to_string();
    json!({
        "schema_version": 1, "task_id": num(t, "id"), "mission_id": t["mission_id"], "kind": t["kind"],
        "state": state, "outcome": if state == "cancelled" { reason.clone().unwrap_or_else(|| "cancelled".into()) } else { state },
        "goal": goal, "goal_truncated": gt,
        "model": {"task_model": t["model"], "engine": t["engine"], "model_label": t["model_label"], "preset_id": t["preset_id"], "difficulty": t["difficulty"]},
        "created_at_ms": t["created_at_ms"], "closed_at_ms": if closed == 0 { Value::Null } else { json!(closed) },
        "reissue_of": t["reissue_of"], "continues": t["continues"], "reassign_of": t["reassign_of"],
        "revisions": t["revisions"], "quality_rejections": t["quality_rejections"],
        "rework": rw,
        "rework_edges": edges, "steps": steps, "steps_count": step_count, "steps_truncated": truncated, "shared_session": shared,
        "commits": commits, "base": t["base"], "candidate": t["candidate"], "diff_stats": Value::Null,
        "gates": gates, "reviews": reviews, "report": {"text": report, "truncated": rt},
        "terminal_reason": reason, "cost": cost, "remote_jobs": jobs, "missing": flags
    })
}
fn control_view(c: &[Value]) -> (Vec<Value>, Vec<Value>, Value, Option<i64>) {
    let (mut gates, mut reviews): (Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new());
    let mut rw = json!({"reviews":0,"rejected_reviews":0,"restarts":0,"reroutes":0,"steals":0});
    let mut terminal = None;
    for e in c {
        let (eid, at, r) = (num(e, "event_id"), num(e, "at_ms"), &e["record"]);
        match r["type"].as_str().unwrap_or("") {
            "task.gated" => {
                let (reason, _) = clip(r["reason"].as_str(), 1000, false);
                let (log, _) = clip(r["log"].as_str(), 4000, true);
                let passed = r["passed"]
                    .as_array()
                    .map_or(Value::Null, |a| json!(a.len()));
                gates.push(json!({"event_id": eid, "at_ms": at, "verdict": r["verdict"], "class": r["class"], "revision": r["revision"],
                    "scenarios_total": r["scenarios"], "scenarios_passed": passed, "reason": reason, "judging": r["judging"], "log_tail": log}));
            }
            "task.reviewed" => {
                bump(&mut rw, "reviews", 1);
                let ok = r["accepted"].as_bool().unwrap_or(false);
                bump(&mut rw, "rejected_reviews", i64::from(!ok));
                let (note, _) = clip(r["note"].as_str(), 1000, false);
                reviews.push(json!({"event_id": eid, "at_ms": at, "accepted": ok, "revision": r["revision"], "note": note}));
            }
            "task.restarted" => bump(&mut rw, "restarts", 1),
            "task.rerouted" => bump(&mut rw, "reroutes", 1),
            "task.stolen" => bump(&mut rw, "steals", 1),
            "task.landed" | "task.cancelled" | "task.aborted" => terminal = Some(at),
            _ => {}
        }
    }
    (gates, reviews, rw, terminal)
}
fn steps_for(
    sids: &BTreeSet<String>,
    map: &BTreeMap<String, Value>,
    users: &BTreeMap<String, Vec<i64>>,
) -> (Vec<Value>, bool) {
    let shared = sids
        .iter()
        .any(|s| users.get(s).is_some_and(|u| u.len() > 1));
    let mut out = Vec::new();
    for s in sids {
        if let Some(a) = map.get(s).and_then(Value::as_array) {
            out.extend(a.iter().map(project_step));
        }
    }
    (out, shared)
}
fn terminal_reason(c: &[Value]) -> Option<String> {
    c.iter().rev().find_map(|e| {
        let r = &e["record"];
        match r["type"].as_str()? {
            "task.cancelled" | "task.aborted" => r["reason"]
                .as_str()
                .or(r["note"].as_str())
                .map(str::to_string),
            _ => None,
        }
    })
}
fn project_step(step: &Value) -> Value {
    let name = step["name"].as_str().unwrap_or("unknown");
    let d = &step["detail"];
    let text = |k: &str| clip(d[k].as_str(), 2000, false).0;
    let detail = match name {
        "tool.started" => json!({"tool": d["tool_name"], "summary": text("summary")}),
        "tool.completed" => json!({"duration_ms": d["duration_ms"]}),
        "tool.failed" => json!({"error": text("error")}),
        "command.accepted" => json!({"command_id": d["command_id"]}),
        "command.finished" => {
            json!({"command_id": d["command_id"], "succeeded": d["succeeded"], "error": text("error")})
        }
        "command.step" => {
            json!({"command_id": d["command_id"], "step": d["step"], "workspace": d["workspace"]})
        }
        "turn.stopped" => {
            json!({"input_tokens": d["input_tokens"], "output_tokens": d["output_tokens"]})
        }
        "execution.started" => {
            json!({"command_id": d["command_id"], "engine": d["engine"], "workspace": d["workspace"], "model": d["launch"]["model"], "small_model": d["launch"]["small_model"]})
        }
        "execution.ended" => {
            json!({"exit_code": d["exit_code"], "cause": d["cause"], "signal": d["signal"]})
        }
        "artifact.committed" => {
            let files = strings(&d["files"], 50);
            let truncated = d["files"].as_array().is_some_and(|a| a.len() > 50);
            json!({"reason": d["reason"], "artifact": d["artifact"], "files": files, "files_truncated": truncated})
        }
        "model.usage" => {
            json!({"model": d["model"], "input_tokens": d["input_tokens"], "output_tokens": d["output_tokens"], "cache_read_tokens": d["cache_read_tokens"], "cache_write_tokens": d["cache_write_tokens"]})
        }
        _ => json!({}),
    };
    json!({"event_id": step["event_id"], "seq": step["seq"], "at_ms": step["at_ms"], "name": name, "detail": detail})
}
fn commits(steps: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for s in steps.iter().filter(|s| s["name"] == "artifact.committed") {
        let d = &s["detail"];
        let mut files = strings(&d["files"], 200);
        files.sort();
        files.dedup();
        out.push(json!({"at_ms": s["at_ms"], "project": d["artifact"]["project"], "branch": d["artifact"]["branch"],
            "commit": d["artifact"]["commit"], "files": files, "files_truncated": d["files_truncated"]}));
    }
    out.sort_by_key(|a| num(a, "at_ms"));
    out
}
fn private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC)
        .bits()
        .cast_signed();
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    f.write_all(content)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {e}", path.display()))
}
fn write_dataset(dir: &Path, records: &[Value], summary: &Value) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!("refuse non-directory or symlink {}", dir.display()));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("create {}: {e}", dir.display()))?;
            let meta =
                fs::symlink_metadata(dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("refuse non-directory or symlink {}", dir.display()));
            }
        }
        Err(e) => return Err(format!("stat {}: {e}", dir.display())),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
    let mut jsonl = String::new();
    for r in records {
        jsonl.push_str(&serde_json::to_string(r).map_err(err)?);
        jsonl.push('\n');
    }
    private_file(&dir.join("swe-trajectories.jsonl"), jsonl.as_bytes())?;
    let summary_json = serde_json::to_string_pretty(summary).map_err(err)?;
    private_file(&dir.join("swe-summary.json"), summary_json.as_bytes())
}
#[cfg(test)]
#[path = "swe_dataset_tests.rs"]
mod tests;
