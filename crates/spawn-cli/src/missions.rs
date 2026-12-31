//! `spawn mission`, `spawn task`, and `spawn resident` CLI commands.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use spawn_core::event::ModelProfile;
use spawn_core::mission::WorkspaceKind;
use spawn_core::port::StoreError;
use spawn_core::shell::shell_quote;
use spawn_postgres::PostgresStore;

use crate::config::print_pretty as print;
use crate::sources::StrErr as _;
use crate::{Flags, open_store};

pub(crate) const USAGE: &str = "usage:
  spawn mission add --text <mission> [--kind code|media|factory|general] [--source <git repo path or URL>] [<settings>]
  spawn mission configure --id N [<settings>] [<clearing switches>]
      settings: --gate <dir> [--accept review|gate] [--minutes N] [--tool-calls N] [--daily-usd N] [--node-labels <l,...>]
                [--backlog <dir> --resident <name> [--workers N] [--features <file>] [--model default|cheap] [--preset <preset_id>] [--placement local|remote]]
      clearing: --no-gate --no-budget --no-minutes --no-tool-calls --no-daily-usd --no-objectives --no-workers --no-features --no-model --no-preset --no-placement --no-node-labels
  spawn mission objectives [--mission N]
  spawn mission pause --id N [--reason <text>]
  spawn mission resume --id N
  spawn mission resync-d6 --id N [--source <git repo path or URL>] [--root <workspace root>]
      (re-anchor the D6 main ref onto the source's current main after a non-fast-forward external move)
  spawn mission push --source <path> --commit <commit> [--repo <dir>] [--wait <seconds>] [--gated] [--urgent] [--reason <text>]
  spawn mission push --withdraw <request>
  spawn mission pushes --source <path> [--commit <hash or prefix>] [--limit N]
  spawn mission moved --source <path> --from <commit> --to <commit>
  spawn mission landing --source <path> [--deployed <commit>]
  spawn mission deployed --head <commit> --ok true|false --by landing|owner [--reason <text>]
  spawn mission hold --source <path> [--reason <text>]
  spawn mission release --source <path>
  spawn mission list [--limit N] [--json | --table]
  spawn mission show --id N [--root <workspace root>] [--json]
  spawn mission status --id N [--json]
      (also: spawn mission episodes [--mission N] [--strict] [--verify-parity] [--json])
  spawn mission close --id N --state done|dropped [--summary <text>]
  spawn task assign --mission N --kind ephemeral|resident --worker <label|resident> (--brief <text|-> | --brief-file <path>)
                    [--model default|cheap] [--engine <claude|agy|codex|gemini>] [--model-label <label>] [--again] [--pin]
                    [--difficulty l1|l2|l3] [--preset <preset_id>] [--policy auto|subscription-first|quality-first|speed-first]
                    [(--contract-file <path> | --feature <id> [--registry <path>]) [--cas-dir <dir>]] [--placement local|remote]
  spawn task accept --id N [--revision R] [--by <name>] [--signing-key <path>] [--cas-dir <dir>]
  spawn task reject --id N [--revision R] --note <what to fix>
  spawn task cancel --id N
  spawn task abort-landing --id N [--reason <text>]
  spawn task release --id N --reason <text> [--by <name>]
  spawn task restart --id N [--reason <text>]
  spawn task reassign --id N [--reason <text|-> | --reason-file <path>] [--cas-dir <dir>]
  spawn task steal --id N --to <resident> [--reason <text>]
  spawn task remote --id N [--engine claude] [--model M] [--attended-on <node>] [--timeout-s 14400] [--root <dir>]
  spawn task stages --id N
  spawn task commits <id> [--json]
  spawn task diff <id> [--stat]
  spawn task land <id> [--ff-only | --squash] [--dry-run] [--json]
  spawn task contract <id> [--contract-file <path>] [--cas-dir <dir>]
  spawn resident propose --name <name> --charter <text> [--pool <pool>]
  spawn resident approve --name <name>
  spawn resident retire --name <name>";

const HOLD_SECS_DEFAULT: i32 = 10_800;
const HOLD_SECS_MAX: i32 = 86_400;
const HOLD_REASON_CHARS: usize = 500;

const SETTING_FLAGS: [(&str, &str, Option<&str>); 13] = [
    ("gate", "gate", None),
    ("accept", "accept", None),
    ("minutes", "budget", Some("minutes")),
    ("tool-calls", "budget", Some("tool_calls")),
    ("daily-usd", "budget", Some("daily_usd")),
    ("backlog", "objectives", Some("backlog")),
    ("resident", "objectives", Some("resident")),
    ("workers", "objectives", Some("workers")),
    ("features", "objectives", Some("features")),
    ("model", "objectives", Some("model")),
    ("preset", "objectives", Some("preset")),
    ("placement", "objectives", Some("placement")),
    ("node-labels", "node_labels", None),
];

const CLEARING: [(&str, &str, Option<&str>); 12] = [
    ("no-gate", "gate", None),
    ("no-budget", "budget", None),
    ("no-minutes", "budget", Some("minutes")),
    ("no-tool-calls", "budget", Some("tool_calls")),
    ("no-daily-usd", "budget", Some("daily_usd")),
    ("no-objectives", "objectives", None),
    ("no-workers", "objectives", Some("workers")),
    ("no-features", "objectives", Some("features")),
    ("no-model", "objectives", Some("model")),
    ("no-preset", "objectives", Some("preset")),
    ("no-placement", "objectives", Some("placement")),
    ("no-node-labels", "node_labels", None),
];

fn hold_bound(text: Option<&str>) -> Result<i32, String> {
    let Some(text) = text else {
        return Ok(HOLD_SECS_DEFAULT);
    };
    text.parse::<i32>()
        .ok()
        .filter(|secs| (1..=HOLD_SECS_MAX).contains(secs))
        .ok_or_else(|| {
            format!(
                "SPAWN_SOURCE_HOLD_SECS is a whole number of seconds from 1 to {HOLD_SECS_MAX}, \
                 not '{text}'"
            )
        })
}

fn landing(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let source = text(flags, "source")?;
    crate::sources::MissionSource::parse(&source)?;
    let deployed = flags.get("deployed");
    if let Some(commit) = &deployed
        && !is_commit(commit)
    {
        return Err(format!("--deployed is a full commit id, not '{commit}'"));
    }
    let (_, main) = crate::sources::source_head(&source)?;
    let mut read = store
        .main_landing(&source, &main, deployed.as_deref())
        .se()?;
    if let Some(object) = read.as_object_mut() {
        object.insert("source".to_string(), json!(source));
        object.insert("main".to_string(), json!(main));
    }
    Ok(read)
}

/// `spawn mission resync-d6 --id N [--source <src>] [--root <dir>]`: re-anchor the
/// D6 project's `main` onto the source's current main after a non-fast-forward
/// external move (the manual counterpart of the integrator's `d6:main_resync`).
fn resync_d6(store: &Arc<PostgresStore>, flags: &Flags) -> Result<Value, String> {
    let id = id(flags, "id")?;
    let root = crate::config::workspace_root(flags)
        .ok_or_else(|| "--root or SPAWN_WORKSPACE_ROOT is required".to_string())?;
    let source = match flags.get("source") {
        Some(source) if !source.trim().is_empty() => source.clone(),
        _ => {
            let mission = store
                .mission_by_id(id)
                .se()?
                .ok_or_else(|| format!("mission #{id} not found"))?;
            mission["sources"]
                .as_array()
                .and_then(|sources| sources.first())
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("mission #{id} has no source; pass --source"))?
        }
    };
    crate::integrate::resync_source_main(store, Path::new(&root), &source)
}

fn deployed(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let head = text(flags, "head")?;
    if !is_commit(&head) {
        return Err(format!("--head is a full commit id, not '{head}'"));
    }
    let ok = match text(flags, "ok")?.as_str() {
        "true" => true,
        "false" => false,
        other => return Err(format!("--ok is true or false, not '{other}'")),
    };
    let by = text(flags, "by")?;
    if by != "landing" && by != "owner" {
        return Err(format!("--by is landing or owner, not '{by}'"));
    }
    let reason: String = flags
        .get("reason")
        .unwrap_or_default()
        .chars()
        .take(HOLD_REASON_CHARS)
        .collect();
    let event = store
        .deploy_record(&json!({
            "type": "deploy.finished", "ok": ok, "head": head, "by": by, "reason": reason
        }))
        .se()?;
    Ok(json!({ "event": event }))
}

fn is_commit(text: &str) -> bool {
    crate::sources::is_lower_hex(text, 40)
}

fn hold(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let source = text(flags, "source")?;
    let bound = hold_bound(crate::config::env_value("SPAWN_SOURCE_HOLD_SECS").as_deref())?;
    let reason = flags.get("reason");
    if let Some(reason) = &reason
        && reason.chars().count() > HOLD_REASON_CHARS
    {
        return Err(format!(
            "--reason is at most {HOLD_REASON_CHARS} characters, not {}",
            reason.chars().count()
        ));
    }
    let lock = store.source_hold_lock(&source).se()?;
    let (_, main) = crate::sources::source_head(&source)?;
    let held = store
        .source_hold(&source, &main, bound, reason.as_deref())
        .se()?;
    drop(lock);
    Ok(held)
}

fn stage_view(stage: &Value) -> Value {
    json!({
        "stage": stage["stage"],
        "verdict": stage["verdict"],
        "at_ms": stage["at_ms"],
        "took_ms": stage["took_ms"],
    })
}

fn gate_view(gate: &Value) -> Value {
    if gate.is_null() {
        return Value::Null;
    }
    json!({
        "verdict": gate["verdict"],
        "reason": gate["reason"],
        "metric": gate["metric"],
        "candidate": gate["candidate"],
        "at_ms": gate["at_ms"],
    })
}

fn delivered_task_diagnostics(
    task: &Value,
    task_id: i64,
    root: &Path,
    found: Option<&crate::deliver::TaskRow>,
    facts: Option<&crate::dispatch::Facts>,
    dispatcher_available: bool,
) -> Value {
    let key = found.map_or_else(
        || {
            format!(
                "deliver-{task_id}-{}",
                task["revisions"].as_i64().unwrap_or(0)
            )
        },
        crate::deliver::TaskRow::delivery_key,
    );
    let workspace = root.join(task["agent_id"].as_str().unwrap_or_default());
    let report_fs = json!({
        "path": workspace.join(crate::deliver::REPORT),
        "status": crate::deliver::report_status(&workspace, &key).as_str(),
    });
    if !dispatcher_available {
        return json!({
            "report_blocker": Value::Null,
            "facts_unavailable": "restricted login",
            "report": report_fs,
            "turn_ended": Value::Null,
            "turn_seq": Value::Null,
            "checkpoint": Value::Null,
            "observation": Value::Null,
            "observation_current": false,
        });
    }
    json!({
        "report_blocker": facts.map_or(Some("no session facts"), crate::dispatch::Facts::report_blocker),
        "report": report_fs,
        "turn_ended": facts.map(|f| f.turn_ended),
        "turn_seq": facts.and_then(|f| f.turn_seq),
        "checkpoint": facts.and_then(|f| f.checkpoint.as_deref()),
        "observation": facts.and_then(|f| f.observation.as_ref()).map(|o| o.state.key()),
        "observation_current": facts.is_some_and(|f| f.current_observation().is_some()),
    })
}

fn mission_task_view(
    task: &Value,
    root: &Path,
    dispatcher: Option<(&[crate::dispatch::Facts], &crate::deliver::Work)>,
    last_gates: Option<&Value>,
    now_ms: i64,
) -> Value {
    let task_id = task["id"].as_i64().unwrap_or_default();
    let state = task["state"].as_str().unwrap_or("unknown");
    let stages: Vec<Value> = task["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(stage_view)
        .collect();
    let mut view = json!({
        "id": task["id"], "kind": task["kind"], "agent_id": task["agent_id"],
        "session_id": task["session_id"], "status": state, "revisions": task["revisions"],
        "candidate": task["candidate"], "objective": task["objective"], "stages": stages,
    });
    let found = dispatcher.and_then(|(_, work)| work.tasks.iter().find(|r| r.id == task_id));
    let facts = dispatcher.and_then(|(rows, _)| {
        rows.iter()
            .find(|f| Some(f.session_id.as_str()) == task["session_id"].as_str())
    });
    let diagnostics = match state {
        "assigned" | "revise" => match dispatcher {
            Some((_, work)) => found.map(|row| {
                let status = crate::deliver::delivery_status(work, row, facts, now_ms);
                json!({"delivery": {"given_up": status.given_up, "line": status.line}})
            }),
            None => Some(json!({"delivery": {"unavailable": "restricted login"}})),
        },
        "delivered" => Some(delivered_task_diagnostics(
            task,
            task_id,
            root,
            found,
            facts,
            dispatcher.is_some(),
        )),
        "reported" | "accepted" | "landing" => {
            let latest_landing = stages
                .iter()
                .rev()
                .find(|s| s["stage"] == "landed")
                .cloned();
            let latest_gate = match last_gates {
                Some(gates) => gate_view(gates.get(task_id.to_string()).unwrap_or(&Value::Null)),
                None => stages
                    .iter()
                    .rev()
                    .find(|s| s["stage"] == "gated")
                    .cloned()
                    .unwrap_or(Value::Null),
            };
            let mut diag = json!({
                "latest_gate": latest_gate,
                "landing": { "candidate": task["candidate"], "latest": latest_landing },
            });
            if last_gates.is_none() {
                diag["gate_details_unavailable"] = json!("restricted login");
            }
            Some(diag)
        }
        _ => None,
    };
    if let Some(diagnostics) = diagnostics {
        view["diagnostics"] = diagnostics;
    }
    view
}

fn mission_view(
    mission: &Value,
    root: &Path,
    runner: &Path,
    dispatcher: Option<(&[crate::dispatch::Facts], &crate::deliver::Work)>,
    last_gates: Option<&Value>,
    now_ms: i64,
) -> Result<Value, String> {
    let configured = mission["sources"].clone();
    let resolved = configured
        .as_array()
        .and_then(|sources| sources.first())
        .and_then(Value::as_str);
    let mirror = crate::sources::mirror_path(root, resolved).se()?;
    let scenarios = mission["gate"].as_str();
    let backlog = mission["objectives"]["backlog"].as_str();
    let landing_kind = match resolved {
        None => "scratch",
        Some(s) if s.starts_with('/') && !s.contains("://") => "host-path",
        Some(_) => "remote",
    };
    let tasks: Vec<Value> = mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| mission_task_view(t, root, dispatcher, last_gates, now_ms))
        .collect();
    let quoted_mirror = shell_quote(&mirror.to_string_lossy());
    let (workspace_kind, _) =
        WorkspaceKind::parse_mission_text(mission["text"].as_str().unwrap_or_default());
    let profile = workspace_kind.profile();
    let mut checks = vec![
        format!("git --git-dir {quoted_mirror} rev-parse --verify refs/heads/main"),
        format!("git --git-dir {quoted_mirror} log -1 --oneline refs/heads/main"),
    ];
    if profile.expects_code_gate || scenarios.is_some() {
        let quoted_runner = shell_quote(&runner.to_string_lossy());
        checks.push(format!(
            "test -f {quoted_runner} && test -r {quoted_runner}"
        ));
    }
    if let Some(source) = resolved {
        let q = shell_quote(source);
        checks.push(format!(
            "git ls-remote --symref -- {q} HEAD refs/heads/main"
        ));
        checks.push(format!("spawn mission landing --source {q}"));
    }
    for dir in [scenarios, backlog].into_iter().flatten() {
        checks.push(format!("test -d {}", shell_quote(dir)));
    }
    checks.extend(
        tasks
            .iter()
            .filter(|t| {
                matches!(
                    t["status"].as_str(),
                    Some("assigned" | "revise" | "delivered" | "reported" | "accepted" | "landing")
                )
            })
            .map(|t| format!("spawn task stages --id {}", t["id"].as_i64().unwrap_or(0))),
    );
    Ok(json!({
        "mission": mission["id"],
        "state": mission["state"],
        "workspace": { "kind": workspace_kind.as_str(), "summary": profile.summary },
        "source": { "configured": configured, "resolved": resolved },
        "workspace_root": root,
        "mirror": { "path": mirror, "exists": mirror.exists() },
        "landing_repo": { "target": resolved, "kind": landing_kind },
        "gate": {
            "scenarios_dir": scenarios,
            "exists": scenarios.is_some_and(|p| Path::new(p).is_dir()),
            "runner": runner,
            "expects_code_gate": profile.expects_code_gate,
            "hint": profile.gate_hint,
        },
        "backlog": {
            "directory": backlog,
            "exists": backlog.is_some_and(|p| Path::new(p).is_dir()),
        },
        "tasks": tasks,
        "checks": checks,
    }))
}

fn show(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    use spawn_core::time::{Clock, SystemClock};
    let id = id(flags, "id")?;
    let root = crate::config::workspace_root(flags)
        .ok_or_else(|| "--root or SPAWN_WORKSPACE_ROOT is required".to_string())?;
    let runner = std::path::absolute(crate::env_or("SPAWN_GATE", "scripts/rsi/gate.sh"))
        .map_err(|e| format!("SPAWN_GATE: {e}"))?;
    let mission = store
        .mission_by_id(id)
        .se()?
        .ok_or_else(|| format!("mission #{id} not found"))?;
    let dispatcher = crate::dispatch::load_if_permitted(store, crate::deliver::Waits::default())?;
    let last_gates = match store.last_gates() {
        Ok(gates) => Some(gates),
        Err(StoreError::Rejected(_)) => None,
        Err(error) => return Err(error.to_string()),
    };
    let root_path = Path::new(&root);
    let now_ms = Clock::now(&SystemClock).0;
    let mut view = mission_view(
        &mission,
        root_path,
        &runner,
        dispatcher
            .as_ref()
            .map(|(rows, work)| (rows.as_slice(), work)),
        last_gates.as_ref(),
        now_ms,
    )?;
    view["workspace_backend"] = crate::config::WorkspaceSettings::peek(root_path);
    if let Ok(audit) = store.dispatch_audit_list(Some(id), None, 20) {
        view["dispatch_admission_audit"] = json!(audit);
    }
    if let Ok(Some(facts)) = store.mission_loop_health(id) {
        view["loop_health"] = build_loop_health(&facts, now_ms);
    }
    Ok(view)
}

const LOOP_HEALTH_WINDOW_S: i64 = 3600;

pub(crate) fn build_loop_health(facts: &Value, fallback_now_ms: i64) -> Value {
    let now_ms = facts
        .get("now_ms")
        .and_then(Value::as_i64)
        .unwrap_or(fallback_now_ms);
    let task_states = facts
        .get("task_states")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let total_tasks: i64 = task_states.values().filter_map(Value::as_i64).sum();
    let mut task_counts = serde_json::Map::new();
    for (state, count) in task_states {
        task_counts.insert(state, count);
    }
    task_counts.insert("total".to_string(), json!(total_tasks));

    let recent = facts.get("recent_gate_counts").unwrap_or(&Value::Null);
    let window_s = recent
        .get("window_ms")
        .and_then(Value::as_i64)
        .map_or(LOOP_HEALTH_WINDOW_S, |ms| ms / 1000);

    let oldest_waiting_task = facts
        .get("waiting_tasks")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|w| {
            let task_id = w.get("id").and_then(Value::as_i64)?;
            let state = w.get("state").and_then(Value::as_str)?;
            let since_ms = w.get("since_ms").and_then(Value::as_i64)?;
            let age_ms = now_ms.saturating_sub(since_ms).max(0);
            Some(json!({
                "task_id": task_id,
                "state": state,
                "age_ms": age_ms,
                "age_s": age_ms / 1000,
            }))
        });

    let active_gate_job = facts
        .get("active_gate_job")
        .filter(|v| !v.is_null())
        .and_then(|job| {
            let job_id = job.get("job_id").and_then(Value::as_str)?;
            let started_at_ms = job.get("started_at_ms").and_then(Value::as_i64)?;
            let age_ms = now_ms.saturating_sub(started_at_ms).max(0);
            Some(json!({
                "job_id": job_id,
                "task_id": job.get("task_id").cloned().unwrap_or(Value::Null),
                "state": job.get("state").cloned().unwrap_or(Value::Null),
                "node": job.get("node").cloned().unwrap_or(Value::Null),
                "age_ms": age_ms,
                "age_s": age_ms / 1000,
            }))
        });

    let last_landed = facts
        .get("last_landed")
        .filter(|v| !v.is_null())
        .and_then(|landed| {
            let commit = landed.get("commit").and_then(Value::as_str)?;
            let at_ms = landed.get("at_ms").and_then(Value::as_i64)?;
            let age_ms = now_ms.saturating_sub(at_ms).max(0);
            Some(json!({
                "commit": commit,
                "task_id": landed.get("task_id").cloned().unwrap_or(Value::Null),
                "at_ms": at_ms,
                "age_ms": age_ms,
                "age_s": age_ms / 1000,
            }))
        });

    let main_red = main_red_summary(facts, now_ms);

    json!({
        "task_counts": Value::Object(task_counts),
        "gate_aborts": {
            "recent": recent.get("aborts").and_then(Value::as_i64).unwrap_or(0),
            "total": facts.get("gate_aborts_total").and_then(Value::as_i64).unwrap_or(0),
            "window_s": window_s,
        },
        "host_faults": {
            "recent": recent.get("host_faults").and_then(Value::as_i64).unwrap_or(0),
            "total": facts.get("gate_host_faults_total").and_then(Value::as_i64).unwrap_or(0),
            "window_s": window_s,
        },
        "rejections": {
            "recent": recent.get("rejections").and_then(Value::as_i64).unwrap_or(0),
            "total": facts.get("gate_rejections_total").and_then(Value::as_i64).unwrap_or(0),
            "window_s": window_s,
        },
        "oldest_waiting_task": oldest_waiting_task,
        "active_gate_job": active_gate_job,
        "last_landed": last_landed,
        "main_red": main_red,
    })
}

fn main_red_summary(facts: &Value, now_ms: i64) -> Value {
    match facts.get("main_red").filter(|v| !v.is_null()) {
        Some(red) => {
            let since_ms = red.get("since_ms").and_then(Value::as_i64);
            let age_ms = since_ms.map(|s| now_ms.saturating_sub(s).max(0));
            json!({
                "active": true,
                "scenario": red.get("scenario").cloned().unwrap_or(Value::Null),
                "main": red.get("main").cloned().unwrap_or(Value::Null),
                "since_ms": since_ms,
                "age_ms": age_ms,
            })
        }
        None => json!({
            "active": false,
            "scenario": Value::Null,
            "main": Value::Null,
            "since_ms": Value::Null,
            "age_ms": Value::Null,
        }),
    }
}

fn status(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    use spawn_core::time::{Clock, SystemClock};
    let id = id(flags, "id")?;
    let facts = store
        .mission_loop_health(id)
        .se()?
        .ok_or_else(|| format!("mission #{id} not found"))?;
    let now_ms = Clock::now(&SystemClock).0;
    let loop_health = build_loop_health(&facts, now_ms);
    Ok(json!({
        "id": id,
        "state": facts.get("state").cloned().unwrap_or(Value::Null),
        "paused": facts.get("paused").cloned().unwrap_or(json!(false)),
        "halted": facts.get("halted").cloned().unwrap_or(Value::Null),
        "loop_health": loop_health,
    }))
}

fn id(flags: &Flags, name: &str) -> Result<i64, String> {
    let text = text(flags, name)?;
    text.parse()
        .map_err(|_| format!("--{name} must be a number, not {text}"))
}

fn text(flags: &Flags, name: &str) -> Result<String, String> {
    flags
        .get(name)
        .ok_or_else(|| format!("--{name} is required\n{USAGE}"))
}

fn resolve_text_or_file(
    flags: &Flags,
    value_flag: &str,
    file_flag: &str,
    stdin: &mut impl std::io::BufRead,
) -> Result<String, String> {
    match (flags.get(value_flag), flags.get(file_flag)) {
        (Some(_), Some(_)) => Err(format!(
            "use either --{value_flag} or --{file_flag}, not both\n{USAGE}"
        )),
        (None, Some(path)) => {
            let content = std::fs::read_to_string(&path)
                .map_err(|e| format!("read --{file_flag} {path}: {e}"))?;
            if content.trim().is_empty() {
                return Err(format!("{value_flag} file {path} is empty"));
            }
            Ok(content)
        }
        (Some(text), None) if text == "-" => {
            let mut content = String::new();
            stdin
                .read_to_string(&mut content)
                .map_err(|e| format!("read --{value_flag} - from stdin: {e}"))?;
            if content.trim().is_empty() {
                return Err(format!("--{value_flag} - read empty input from stdin"));
            }
            Ok(content)
        }
        (Some(text), None) if text.trim().is_empty() => {
            Err(format!("--{value_flag} must not be empty"))
        }
        (Some(text), None) => Ok(text),
        (None, None) => Err(format!(
            "--{value_flag} <text|-> or --{file_flag} <path> is required\n{USAGE}"
        )),
    }
}

fn resolve_optional_text_or_file(
    flags: &Flags,
    value_flag: &str,
    file_flag: &str,
    stdin: &mut impl std::io::BufRead,
) -> Result<Option<String>, String> {
    if flags.get(value_flag).is_none() && flags.get(file_flag).is_none() {
        return Ok(None);
    }
    resolve_text_or_file(flags, value_flag, file_flag, stdin).map(Some)
}

fn revision(flags: &Flags) -> Result<Option<i32>, String> {
    flags
        .get("revision")
        .map(|text| {
            text.parse()
                .map_err(|_| format!("--revision must be a number, not {text}"))
        })
        .transpose()
}

fn parse_model_opt(flags: &Flags) -> Result<Option<ModelProfile>, String> {
    flags
        .get("model")
        .map(|text| {
            ModelProfile::parse(&text)
                .ok_or_else(|| format!("--model is default or cheap, not {text}\n{USAGE}"))
        })
        .transpose()
}

fn model(flags: &Flags) -> Result<ModelProfile, String> {
    Ok(parse_model_opt(flags)?.unwrap_or(ModelProfile::Default))
}

fn direct_engine(flags: &Flags) -> Result<Option<String>, String> {
    let Some(raw) = flags.get("engine") else {
        return Ok(None);
    };
    let known = spawn_core::driver::drivers()
        .iter()
        .map(|d| d.id())
        .collect::<Vec<_>>()
        .join(", ");
    let driver = spawn_core::driver::driver(raw.trim())
        .ok_or_else(|| format!("--engine must be a registered engine ({known}), not {raw:?}"))?;
    Ok(Some(driver.id().to_string()))
}

fn direct_model_label(flags: &Flags, engine: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = flags.get("model-label") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || !spawn_core::command::is_model_label(trimmed) {
        return Err(format!(
            "--model-label {raw:?} is not a valid engine model label"
        ));
    }
    match engine {
        Some(e) if e == spawn_core::driver::DEFAULT => {
            Err("claude uses --model default|cheap and takes no --model-label".to_string())
        }
        None => Err("--model-label requires --engine (e.g. --engine agy)".to_string()),
        Some(_) => Ok(Some(trimmed.to_string())),
    }
}

mod assignment;
mod configure;
mod task_land;

use assignment::accept;
#[cfg(test)]
pub(crate) use assignment::assign_with_options;
pub(crate) use assignment::{
    CatalogRoute, ReworkReroute, assign, assign_placing, assign_with_reader, continuation_route,
    quality_reroute, reject, route_notes, route_unflagged,
};
use configure::{
    Settings, change, directory, format_mission_board_table, list_objectives, parse_setting_i64,
    split_mission, split_with, task_remote_cmd,
};
pub(crate) use configure::{absolute_directory, node_labels, preset_flag};
pub(crate) use task_land::TempDirGuard;
#[cfg(test)]
use task_land::{
    LandMode, ResolvedTaskRefs, TaskLandArgs, TaskRepo, TaskRepoContext, execute_task_land,
    list_commits_ahead, load_task_repo, materialize_review_repo, parse_task_commits_args,
    parse_task_diff_args, parse_task_land_args, resolve_preserved_ref, resolve_task_refs,
    run_git_raw,
};
use task_land::{task_commits_cmd, task_diff_cmd, task_land_cmd};
#[cfg(test)]
#[path = "missions_tests.rs"]
mod audit_tests;
fn mission_flags(verb: &str) -> Vec<&'static str> {
    let list = match verb {
        "add" => {
            "text kind source gate accept minutes tool-calls daily-usd backlog resident workers features model preset placement node-labels"
        }
        "configure" => {
            "id gate accept minutes tool-calls daily-usd backlog resident workers features model preset placement node-labels no-gate no-budget no-minutes no-tool-calls no-daily-usd no-objectives no-workers no-features no-model no-preset no-placement no-node-labels"
        }
        "objectives" => "mission",
        "pause" => "id reason",
        "resume" => "id",
        "resync-d6" => "id source root",
        "push" => "source commit repo wait reason gated urgent withdraw",
        "pushes" => "source commit limit",
        "moved" => "source from to",
        "landing" => "source deployed",
        "deployed" => "head ok by reason",
        "hold" => "source reason",
        "release" => "source",
        "episodes" => "mission strict verify-parity json",
        "show" => "id root json",
        "status" => "id json",
        "list" => "limit json table",
        "close" => "id state summary",
        _ => "",
    };
    list.split_whitespace().collect()
}

fn task_flags(verb: &str) -> Vec<&'static str> {
    let list = match verb {
        "assign" => {
            "mission kind worker brief brief-file model engine model-label again pin difficulty preset policy urgency contract-file feature registry cas-dir placement"
        }
        "accept" => "id revision by signing-key cas-dir",
        "reject" => "id revision note",
        "cancel" | "stages" => "id",
        "abort-landing" => "id reason",
        "release" => "id reason by",
        "restart" => "id reason root",
        "reassign" => "id reason reason-file cas-dir",
        "steal" => "id to reason",
        "media" => "mission id task file kind title caption rel-path",
        _ => "",
    };
    list.split_whitespace().collect()
}

pub(crate) fn mission(rest: &[String]) -> Result<i32, String> {
    let (verb, flags) = split_mission(rest)?;
    flags
        .reject_unknown(&mission_flags(verb))
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let store = Arc::new(open_store()?);
    match verb {
        "add" => print(&json!({ "mission": add(&store, &flags)? })),
        "configure" => {
            let mission = id(&flags, "id")?;
            let change = change(&flags)?;
            print(&store.mission_reconfigure(mission, &change).se()?);
        }
        "pause" => print(&pause(&store, &flags)?),
        "resume" => {
            let mission = id(&flags, "id")?;
            store.mission_resume(mission).se()?;
            print(&json!({ "mission": mission, "resumed": true }));
        }
        "resync-d6" => print(&resync_d6(&store, &flags)?),
        "push" => return push(&store, &flags),
        "pushes" => print(&pushes(&store, &flags)?),
        "moved" => print(&moved(&store, &flags)?),
        "landing" => print(&landing(&store, &flags)?),
        "deployed" => print(&deployed(&store, &flags)?),
        "hold" => print(&hold(&store, &flags)?),
        "release" => print(&store.source_release(&text(&flags, "source")?).se()?),
        "objectives" => print(&list_objectives(&store, &flags)?),
        "episodes" => return episodes_cmd(&store, &flags),
        "show" => print(&show(&store, &flags)?),
        "status" => print(&status(&store, &flags)?),
        "list" => {
            if flags.switch("json") && flags.switch("table") {
                return Err("use either --json or --table, not both".to_string());
            }
            let limit = flags
                .get("limit")
                .and_then(|t| t.parse().ok())
                .unwrap_or(20);
            let board = store.mission_board(limit).se()?;
            if flags.switch("table") {
                println!("{}", format_mission_board_table(&board));
            } else {
                print(&board);
            }
        }
        "close" => {
            let mission = id(&flags, "id")?;
            store
                .mission_close(
                    mission,
                    &text(&flags, "state")?,
                    &flags.get("summary").unwrap_or_default(),
                )
                .se()?;
            print(&json!({ "mission": mission, "closed": true }));
        }
        _ => return Err(USAGE.to_string()),
    }
    Ok(0)
}

fn build_episodes_cli_payload(
    mission_id: Option<i64>,
    strict: bool,
    episodes: &[spawn_core::control::TaskEpisode],
    summary: &Value,
    parity: Option<(bool, &[Value])>,
) -> Value {
    let mut payload = json!({
        "mission": mission_id,
        "strict": strict,
        "episodes": episodes,
        "summary": summary,
        "warnings": summary["warnings"].as_u64().unwrap_or(0),
    });
    if let Some((parity_ok, drifts)) = parity {
        payload["parity_ok"] = json!(parity_ok);
        payload["drift_count"] = json!(drifts.len());
        payload["drifts"] = json!(drifts);
    }
    payload
}

fn format_episodes_text(
    episodes: &[spawn_core::control::TaskEpisode],
    summary: &Value,
    parity: Option<(bool, &[Value])>,
) -> String {
    let n = |k: &str| summary[k].as_u64().unwrap_or(0);
    let mut lines = vec![format!(
        "episodes: total={} landed={} accepted={} in_flight={} rejected={} cancelled={} aborted={} over_budget={} rework={} reroutes={} reviews={} gates={} warnings={}",
        n("total"),
        n("landed"),
        n("accepted"),
        n("in_flight"),
        n("rejected"),
        n("cancelled"),
        n("aborted"),
        n("over_budget"),
        n("total_rework"),
        n("total_reroutes"),
        n("review_sync_points"),
        n("gate_verdicts"),
        n("warnings"),
    )];
    for ep in episodes {
        lines.push(format!(
            "  task=#{} mission=#{} state={} outcome={:?} diff={} preset={} rework={} rej={} reroutes={} reviews={} gates={}",
            ep.task_id,
            ep.mission_id,
            ep.state.as_str(),
            ep.outcome,
            ep.difficulty.as_str(),
            ep.preset_id.as_deref().unwrap_or("-"),
            ep.rework,
            ep.quality_rejections,
            ep.reroutes,
            ep.review_sync_points.len(),
            ep.gate_verdicts.len(),
        ));
    }
    if let Some((parity_ok, drifts)) = parity {
        if parity_ok {
            lines.push(format!(
                "parity: OK ({} task(s) matched mission_tasks)",
                episodes.len()
            ));
        } else {
            lines.push(format!("parity: DRIFT ({} mismatch(es)):", drifts.len()));
            for d in drifts {
                lines.push(format!(
                    "  task=#{} mission=#{} field={} replayed={} sql={}",
                    d["task_id"],
                    d["mission_id"],
                    d["field"].as_str().unwrap_or("?"),
                    d["replayed"],
                    d["sql"]
                ));
            }
        }
    }
    lines.join("\n")
}

fn episodes_cmd(store: &PostgresStore, flags: &Flags) -> Result<i32, String> {
    let mission_id = parse_setting_i64(flags, "mission", true)?;
    let (strict, verify_parity, as_json) = (
        flags.switch("strict"),
        flags.switch("verify-parity"),
        flags.switch("json"),
    );
    let (episodes, summary, parity) = if verify_parity {
        let (ep, sum, ok, drifts) = store.episode_parity_report(mission_id, strict).se()?;
        (ep, sum, Some((ok, drifts)))
    } else {
        let (ep, sum) = match crate::coord_store::cas::ContextCas::locate(None)
            .and_then(|dir| crate::coord_store::cas::ContextCas::open(&dir))
        {
            Ok(cas) => {
                let (ep, sum, _) = store
                    .replay_episodes_cached(mission_id, strict, &cas)
                    .se()?;
                (ep, sum)
            }
            Err(_) => store.replay_episodes(mission_id, strict).se()?,
        };
        (ep, sum, None)
    };
    let parity_ref = parity.as_ref().map(|(ok, d)| (*ok, d.as_slice()));
    if as_json {
        print(&build_episodes_cli_payload(
            mission_id, strict, &episodes, &summary, parity_ref,
        ));
    } else {
        println!("{}", format_episodes_text(&episodes, &summary, parity_ref));
    }
    Ok(parity.map_or(0, |(ok, _)| i32::from(!ok)))
}

fn add(store: &PostgresStore, flags: &Flags) -> Result<i64, String> {
    let kind = match flags.get("kind") {
        Some(raw) => raw
            .trim()
            .parse::<WorkspaceKind>()
            .map_err(|e| format!("--kind {e}"))?,
        None => WorkspaceKind::Code,
    };
    let raw_text = text(flags, "text")?;
    let body = WorkspaceKind::strip_workspace_tags(&raw_text);
    if body.trim().is_empty() {
        return Err("a mission needs text".to_string());
    }
    let stored_text = kind.encode_mission_text(body);
    let sources = match flags.get("source") {
        Some(source) => json!([crate::sources::MissionSource::parse(&source)?.as_str()]),
        None => json!([]),
    };
    if let Some(source) = sources.get(0).and_then(Value::as_str) {
        refuse_source_with_unresolved_head(source)?;
    }
    let settings = Settings::from(flags)?;
    if settings.gate.is_some()
        && sources
            .get(0)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.starts_with('/'))
    {
        return Err(
            "a gate lands only on a source that is a directory on this host; agents' \
             branches never reach a remote one"
                .to_string(),
        );
    }
    if settings.given {
        store.mission_add_configured(
            &stored_text,
            &sources,
            &json!({
                "gate": settings.gate, "accept": settings.accept, "budget": settings.budget,
                "objectives": settings.objectives, "node_labels": settings.node_labels,
            }),
        )
    } else {
        store.mission_add(&stored_text, &sources, "human")
    }
    .se()
}

fn refuse_source_with_unresolved_head(source: &str) -> Result<(), String> {
    if !source.starts_with('/') {
        return Ok(());
    }
    let Ok(listing) = crate::sources::git(&["ls-remote", "--symref", "--", source]) else {
        return Ok(());
    };
    let (mut head_resolves, mut head_names, mut branches) = (false, None, Vec::new());
    for (left, name) in listing.lines().filter_map(|l| l.split_once('\t')) {
        if let Some(target) = left.strip_prefix("ref: ") {
            if name == "HEAD" {
                head_names = Some(target.to_string());
            }
        } else if name == "HEAD" {
            head_resolves = true;
        } else if name.starts_with("refs/heads/") {
            branches.push(name.to_string());
        }
    }
    if head_resolves || branches.is_empty() {
        return Ok(());
    }
    let suggested = if branches.iter().any(|b| b == "refs/heads/main") {
        "refs/heads/main"
    } else {
        &branches[0]
    };
    let head_names = head_names.or_else(|| {
        crate::sources::git(&["-C", source, "symbolic-ref", "--quiet", "HEAD"])
            .ok()
            .filter(|t| !t.is_empty())
    });
    let names = head_names.map_or_else(String::new, |t| format!(" ({t})"));
    Err(format!(
        "{source}: its HEAD{names} names no commit, though it has branches \
         ({}), so no task could start from it; point HEAD at an existing branch: \
         git -C {source} symbolic-ref HEAD {suggested}",
        branches.join(", ")
    ))
}

fn moved(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let source = text(flags, "source")?;
    crate::sources::MissionSource::parse(&source)?;
    let recorded = |name: &str| -> Result<String, String> {
        let commit = text(flags, name)?;
        if is_commit(&commit) {
            Ok(commit)
        } else {
            Err(format!("--{name} is a full commit id, not '{commit}'"))
        }
    };
    let (from_recorded, to_recorded) = (recorded("from")?, recorded("to")?);
    let resolve = |name: &str, commit: String| -> Result<String, String> {
        let resolved = crate::commit_now::commit_now(store, Path::new(&source), &commit)
            .se()?
            .id_or_why(&format!("--{name}"), &commit)?;
        if is_commit(&resolved) {
            Ok(resolved)
        } else {
            Err(format!("--{name} resolved to a non-commit id '{resolved}'"))
        }
    };
    let (from, to) = (resolve("from", from_recorded)?, resolve("to", to_recorded)?);
    let forward = crate::sources::controller_git()
        .args([
            "--git-dir",
            &source,
            "merge-base",
            "--is-ancestor",
            &from,
            &to,
        ])
        .status()
        .map_err(|e| format!("git: {e}"))?;
    if !forward.success() {
        return Err(format!("{to} does not descend from {from} in {source}"));
    }
    let missions = store.source_moved(&source, &from, &to).se()?;
    Ok(json!({ "source": source, "to": to, "missions": missions }))
}

fn pause(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let mission = id(flags, "id")?;
    let reason = flags.get("reason");
    if reason
        .as_deref()
        .is_some_and(|t| t.chars().count() > HOLD_REASON_CHARS)
    {
        return Err(format!(
            "--reason is at most {HOLD_REASON_CHARS} characters"
        ));
    }
    let event = store.mission_pause(mission, reason.as_deref()).se()?;
    Ok(json!({ "mission": mission, "paused": { "event_id": event, "reason": reason } }))
}

fn pushes(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let source = text(flags, "source")?;
    crate::sources::MissionSource::parse(&source)?;
    let commit = flags
        .get("commit")
        .map(|c| {
            if c.is_empty() || c.len() > 64 || !c.chars().all(|ch| ch.is_ascii_hexdigit()) {
                Err(format!(
                    "--commit is a commit hash or a prefix of one, not {c:?}"
                ))
            } else {
                Ok(c.to_ascii_lowercase())
            }
        })
        .transpose()?;
    let limit = match flags.get("limit") {
        None => 20,
        Some(text) => match text.parse::<i64>() {
            Ok(limit) if (1..=1000).contains(&limit) => limit,
            _ => return Err(format!("--limit is 1 to 1000, not {text}")),
        },
    };
    store.source_pushes(&source, commit.as_deref(), limit).se()
}

const PUSH_WAIT_MAX_SECS: u64 = 86_400;

fn push_deadline(flags: &Flags) -> Result<Option<std::time::Instant>, String> {
    let Some(text) = flags.get("wait") else {
        return Ok(None);
    };
    let seconds = text
        .parse::<u64>()
        .ok()
        .filter(|&s| s <= PUSH_WAIT_MAX_SECS)
        .ok_or_else(|| format!("--wait is 0 to {PUSH_WAIT_MAX_SECS} seconds, not {text}"))?;
    std::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(seconds))
        .map(Some)
        .ok_or_else(|| format!("--wait {seconds} is too far ahead"))
}

fn push(store: &PostgresStore, flags: &Flags) -> Result<i32, String> {
    if let Some(request) = withdrawn(flags)? {
        let outcome = crate::integrate::owner::withdraw(store, request)?;
        print(&json!({ "request": request, "state": "refused", "outcome": outcome }));
        return Ok(0);
    }
    let source = text(flags, "source")?;
    crate::sources::MissionSource::parse(&source)?;
    if !source.starts_with('/') {
        return Err(format!(
            "its source {source} is remote: agents' branches reach only a directory on this \
             host, so nothing lands on it"
        ));
    }
    let wanted = text(flags, "commit")?;
    let deadline = push_deadline(flags)?;
    let repo = match directory(flags, "repo")? {
        Some(repo) => repo,
        None => std::env::current_dir()
            .map_err(|e| format!("the current directory: {e}"))?
            .display()
            .to_string(),
    };
    let how = spawn_postgres::PushRequest {
        gated: flags.switch("gated"),
        urgent: flags.switch("urgent"),
        reason: flags.get("reason").filter(|r| !r.trim().is_empty()),
    };
    let (commit, in_repo) = resolve_push_commit(&source, &repo, &wanted)?;
    let reference = crate::integrate::owner::owner_ref(&commit);
    let request = store
        .source_push_request(&source, &commit, &reference, &how)
        .se()?;
    if let Err(why) = materialize_in_source(&source, &repo, &commit, &reference, in_repo) {
        return Err(match crate::integrate::owner::withdraw(store, request) {
            Ok(_) => format!("{why}; pending request {request} withdrawn"),
            Err(rollback) => format!("{why}; withdrawing pending request {request}: {rollback}"),
        });
    }
    let mut answer = json!({ "request": request, "source": source, "commit": commit });
    let Some(deadline) = deadline else {
        print(&answer);
        return Ok(0);
    };
    let outcome = loop {
        let outcome = store.source_push_outcome(request).se()?;
        if outcome.is_some() || std::time::Instant::now() >= deadline {
            break outcome;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    };
    let (state, code) = match outcome
        .as_ref()
        .and_then(|r| r.get("type"))
        .and_then(Value::as_str)
    {
        Some("source.moved") => ("applied", 0),
        Some(_) => ("refused", 1),
        None => ("pending", 3),
    };
    answer["state"] = json!(state);
    answer["outcome"] = outcome.unwrap_or(Value::Null);
    print(&answer);
    Ok(code)
}

fn withdrawn(flags: &Flags) -> Result<Option<i64>, String> {
    if flags.get("withdraw").is_none() {
        return Ok(None);
    }
    let mut others: Vec<String> = ["source", "commit", "repo", "wait", "reason"]
        .into_iter()
        .filter(|name| flags.get(name).is_some())
        .chain(
            ["gated", "urgent"]
                .into_iter()
                .filter(|name| flags.switch(name)),
        )
        .map(|name| format!("--{name}"))
        .collect();
    others.sort();
    if !others.is_empty() {
        return Err(format!(
            "--withdraw <request> goes alone: it withdraws a pending request and takes no other \
             flag of a push (given: {}); nothing is withdrawn",
            others.join(", ")
        ));
    }
    id(flags, "withdraw").map(Some)
}

fn rev_parse_commit_at(place: &[&str], rev: &str) -> Result<Option<String>, String> {
    let output = crate::sources::controller_git()
        .args(place)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ])
        .output()
        .map_err(|e| format!("run git rev-parse: {e}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(is_commit(&sha).then_some(sha))
}

fn resolve_push_commit(source: &str, repo: &str, wanted: &str) -> Result<(String, bool), String> {
    if let Some(commit) = rev_parse_commit_at(&["-C", repo], wanted).ok().flatten() {
        return Ok((commit, true));
    }
    match rev_parse_commit_at(&["--git-dir", source], wanted)
        .ok()
        .flatten()
    {
        Some(commit) => Ok((commit, false)),
        None => Err(format!(
            "{wanted} is not a commit in {repo} nor in the source {source}"
        )),
    }
}

fn materialize_in_source(
    source: &str,
    repo: &str,
    commit: &str,
    reference: &str,
    in_repo: bool,
) -> Result<(), String> {
    crate::sources::reject_local_push_hooks(source)?;
    if in_repo {
        crate::sources::reject_local_network_config(repo)?;
        let refspec = format!("{commit}:{reference}");
        let pushed = crate::sources::controller_git()
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-C",
                repo,
                "push",
                "--quiet",
                "--",
                source,
                &refspec,
            ])
            .output()
            .map_err(|e| format!("run git push: {e}"))?;
        if !pushed.status.success() {
            return Err(format!(
                "git push of {commit} to {source} ({reference}): {}",
                String::from_utf8_lossy(&pushed.stderr).trim()
            ));
        }
        return Ok(());
    }
    crate::sources::git(&[
        "-c",
        "core.hooksPath=/dev/null",
        "--git-dir",
        source,
        "update-ref",
        reference,
        commit,
    ])
    .se()?;
    Ok(())
}

fn abort_landing(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    for name in flags.names() {
        if !matches!(name, "id" | "reason") {
            return Err(format!("unknown flag --{name}\n{USAGE}"));
        }
    }
    let task = id(flags, "id")?;
    let reason = flags.get("reason");
    store.task_abort_landing(task, reason.as_deref()).se()?;
    Ok(json!({ "task": task, "aborted_landing": true, "reason": reason }))
}

fn task_restart(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let root = crate::config::workspace_root(flags).map(PathBuf::from);
    task_restart_with_root(store, task, flags.get("reason").as_deref(), root)
}

fn task_restart_with_root(
    store: &PostgresStore,
    task: i64,
    reason: Option<&str>,
    root: Option<PathBuf>,
) -> Result<Value, String> {
    if root.is_none() {
        ensure_redispatch_root(store, task)?;
    }
    let answer = store.task_restart(task, reason).se()?;
    if !answer
        .get("redispatch")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(answer);
    }
    let Some(root) = root else {
        return Ok(with_redispatch_error(
            answer,
            "--root or SPAWN_WORKSPACE_ROOT is required to re-dispatch the dead remote task",
        ));
    };
    match crate::agent_jobs::redispatch_dead_restart(
        store,
        &root,
        &answer,
        &crate::config::env_value,
    ) {
        Ok(dispatched) => Ok(dispatched),
        Err(why) => Ok(with_redispatch_error(answer, &why)),
    }
}

fn ensure_redispatch_root(store: &PostgresStore, task: i64) -> Result<(), String> {
    use spawn_postgres::RemoteJobKind;
    use spawn_postgres::RemoteJobState::{Cancelled, Completed, DeadLetter, FallbackLocal};
    let Some(facts) = store.task_remote_facts(task).se()? else {
        return Ok(());
    };
    let Some(job_id) = facts["remote_job"]
        .as_str()
        .filter(|_| facts["state"] == "delivered")
    else {
        return Ok(());
    };
    let Some(job) = store.remote_job(job_id).se()? else {
        return Ok(());
    };
    if job.kind == RemoteJobKind::Agent
        && matches!(
            job.state(),
            DeadLetter | Completed | Cancelled | FallbackLocal
        )
    {
        return Err(
            "--root or SPAWN_WORKSPACE_ROOT is required to re-dispatch the dead remote task"
                .to_string(),
        );
    }
    Ok(())
}

fn with_redispatch_error(mut answer: Value, why: &str) -> Value {
    answer["redispatch_error"] = json!(why);
    answer
}

/// `spawn task reassign`: the successor is created with the predecessor's
/// contract atomically, and the answer carries its contract view.
fn task_reassign_cmd(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let reason = resolve_optional_text_or_file(flags, "reason", "reason-file", &mut lock)?;
    let mut answer = store.task_reassign(task, reason.as_deref()).se()?;
    let Some(new_task) = answer.get("task").and_then(Value::as_i64) else {
        return Ok(answer);
    };
    // The contract is committed in the same transaction as the reassign. A
    // failure while rendering its view must not turn that successful commit
    // into a command error that invites a duplicate reassign.
    match reassign_contract_view(store, flags, new_task) {
        Ok(Some(mut contract)) => {
            if let Some(event) = answer
                .as_object_mut()
                .and_then(|map| map.remove("contract_event"))
            {
                contract["event"] = event;
            }
            if let Some(digest) = answer
                .as_object_mut()
                .and_then(|map| map.remove("contract_digest"))
            {
                contract["digest"] = digest;
            }
            answer["contract"] = contract;
        }
        Ok(None) => {
            if let Some(map) = answer.as_object_mut() {
                map.remove("contract_event");
                map.remove("contract_digest");
            }
        }
        Err(why) => {
            answer["contract_view_error"] = json!(why);
        }
    }
    Ok(answer)
}

/// Read the contract the atomic reassign recorded for successor `task` and
/// put/pin its context bytes in the local store for dispatch. The database
/// record is the source of truth; a CAS problem only warns because the
/// reassign is already committed and dispatch fails closed on a missing
/// bundle.
fn reassign_contract_view(
    store: &PostgresStore,
    flags: &Flags,
    task: i64,
) -> Result<Option<Value>, String> {
    let Some(held) = store
        .task_contract_held(task)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let mut view = json!({
        "revision": held.revision,
        "digest": held.digest.to_string(),
        "bundle": held.contract.context.bundle.to_string(),
        "base": held.contract.base.commit.as_str(),
    });
    let pinned = crate::coord_cli::revision::open_cas(flags).and_then(|cas| {
        let mut digests = vec![cas.put(&held.contract)?, held.contract.context.bundle];
        for invariant in &held.contract.invariants {
            if let spawn_core::coord::Invariant::ProtectedPathsUntouched { list } = invariant {
                digests.push(*list);
            }
        }
        cas.pin_task(task, &digests)
    });
    if let Err(why) = pinned {
        view["context_store"] = json!(format!(
            "not kept ({why}); run `spawn task contract {task}` to put and pin it again"
        ));
    }
    Ok(Some(view))
}

pub(crate) fn task(rest: &[String]) -> Result<i32, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "commits" => return task_commits_cmd(tail),
        "diff" => return task_diff_cmd(tail),
        "land" => return task_land_cmd(tail),
        "contract" => return crate::coord_cli::task_contract_command(tail),
        "remote" => return task_remote_cmd(tail),
        "assign" | "accept" | "reject" | "cancel" | "abort-landing" | "release" | "restart"
        | "reassign" | "steal" | "stages" | "media" => {}
        other => return Err(format!("unknown task subcommand '{other}'\n{USAGE}")),
    }
    let (verb, flags) = split_with(rest, |v| {
        if v == "assign" {
            &["again", "pin"]
        } else {
            &[]
        }
    })?;
    flags
        .reject_unknown(&task_flags(verb))
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let store = open_store()?;
    match verb {
        "assign" => {
            match crate::coord_cli::ContractFile::from_assign_flags_with_store(&store, &flags)? {
                None => print(&assign(&store, &flags)?),
                Some(file) => print(&crate::coord_cli::assign_contracted(
                    &store,
                    &rest[1..],
                    flags,
                    &file,
                    |flags, place| assign_placing(&store, flags, place),
                )?),
            }
        }
        "accept" => print(&accept(&store, &flags)?),
        "reject" => print(&reject(&store, &flags)?),
        "cancel" => {
            let task = id(&flags, "id")?;
            store.task_cancel(task).se()?;
            print(&json!({ "task": task, "cancelled": true }));
        }
        "abort-landing" => print(&abort_landing(&store, &flags)?),
        "release" => {
            let task = id(&flags, "id")?;
            let by = flags
                .get("by")
                .or_else(|| crate::config::env_value("USER"))
                .filter(|b| !b.trim().is_empty())
                .ok_or("--by NAME is required when USER is unset")?;
            print(
                &store
                    .task_release(task, &by, &text(&flags, "reason")?)
                    .se()?,
            );
        }
        "restart" => print(&task_restart(&store, &flags)?),
        "reassign" => print(&task_reassign_cmd(&store, &flags)?),
        "steal" => {
            let task = id(&flags, "id")?;
            let moved = store
                .task_steal(
                    task,
                    &text(&flags, "to")?,
                    "human",
                    flags.get("reason").as_deref(),
                )
                .map_err(|e| format!("task steal: {}", refusal(&e)))?;
            print(&moved);
        }
        "stages" => print(&store.task_stages(id(&flags, "id")?).se()?),
        "media" => print(&task_media(&store, &flags)?),
        _ => return Err(USAGE.to_string()),
    }
    Ok(0)
}

fn task_media(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let mission = id(flags, "mission")?;
    let task = flags
        .get("id")
        .or_else(|| flags.get("task"))
        .map(|raw| {
            raw.parse::<i64>()
                .map_err(|_| format!("invalid task id: {raw}"))
        })
        .transpose()?;
    let file = PathBuf::from(text(flags, "file")?);
    let kind_opt = flags.get("kind");
    let title_opt = flags.get("title");
    let caption_opt = flags.get("caption");
    let rel_path_opt = flags.get("rel-path");
    crate::serve::deliverables::attach_media_file(
        store,
        &crate::serve::deliverables::AttachMedia {
            mission_id: mission,
            task_id: task,
            file: &file,
            kind: kind_opt.as_deref().unwrap_or("screenshot"),
            title: title_opt.as_deref(),
            caption: caption_opt.as_deref().unwrap_or(""),
            rel_path: rel_path_opt.as_deref(),
        },
    )
}

fn refusal(error: &StoreError) -> String {
    let text = match error {
        StoreError::Backend(t)
        | StoreError::Rejected(t)
        | StoreError::BackendRetry { message: t, .. } => t.trim_end(),
        other => return other.to_string(),
    };
    match text.rsplit_once(" (") {
        Some((msg, code))
            if code.len() == 6
                && code.ends_with(')')
                && code[..5].bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            msg.to_string()
        }
        _ => text.to_string(),
    }
}

pub(crate) fn resident(rest: &[String]) -> Result<i32, String> {
    let (verb, flags) = split_with(rest, |_| &[])?;
    let allowed: &[&str] = match verb {
        "propose" => &["name", "charter", "pool"],
        "approve" | "retire" => &["name"],
        _ => &[],
    };
    flags
        .reject_unknown(allowed)
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let store = open_store()?;
    let name = text(&flags, "name")?;
    match verb {
        "propose" => store
            .resident_propose_in(
                &name,
                &text(&flags, "charter")?,
                flags.get("pool").as_deref(),
            )
            .se()?,
        "approve" => store.resident_approve(&name).se()?,
        "retire" => store.resident_retire(&name).se()?,
        _ => return Err(USAGE.to_string()),
    }
    print(&json!({ "resident": name, verb: true }));
    Ok(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use serde_json::json;

    use super::{change, hold_bound, split_mission, withdrawn};

    use crate::Flags;

    #[test]
    fn direct_engine_accepts_every_registered_driver_including_gemini_and_rejects_unknown() {
        for engine in ["claude", "agy", "codex", "gemini"] {
            let flags =
                Flags::parse(&["--engine".to_string(), engine.to_string()]).expect("flags parse");
            assert_eq!(
                super::direct_engine(&flags).expect("registered engine"),
                Some(engine.to_string())
            );
        }
        let absent = Flags::parse(&[]).expect("flags parse");
        assert_eq!(super::direct_engine(&absent).expect("no engine"), None);

        let bad =
            Flags::parse(&["--engine".to_string(), "geminix".to_string()]).expect("flags parse");
        let error = super::direct_engine(&bad).expect_err("unknown engine rejected");
        assert!(error.contains("claude, agy, codex, gemini"), "{error}");
        assert!(error.contains(r#"not "geminix""#), "{error}");
    }

    /// `configure`'s flags, its clearing switches taking no value.
    fn configure(words: &[&str]) -> Result<serde_json::Value, String> {
        let words: Vec<String> = ["configure"]
            .iter()
            .chain(words)
            .map(ToString::to_string)
            .collect();
        let (_, flags) = split_mission(&words)?;
        change(&flags)
    }

    /// `--node-labels` on configure replaces the mission's labels, canonical
    /// (sorted, distinct); `--no-node-labels` clears them; a label outside
    /// the grammar, an empty item and a 17th label are refused, as is a
    /// switch beside the value.
    #[test]
    fn configure_sets_clears_and_checks_node_labels() {
        assert_eq!(
            configure(&["--id", "4", "--node-labels", " linux,data:langlogic,linux "]),
            Ok(json!({"node_labels": ["data:langlogic", "linux"]}))
        );
        assert_eq!(
            configure(&["--id", "4", "--no-node-labels"]),
            Ok(json!({"node_labels": null}))
        );
        let seventeen = (0..17)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join(",");
        for bad in [
            "",
            "a,,b",
            "Linux",
            "-linux",
            "a b",
            &"x".repeat(65),
            &seventeen,
        ] {
            let refused = configure(&["--id", "4", "--node-labels", bad]).expect_err(bad);
            assert!(refused.contains("--node-labels"), "{bad}: {refused}");
        }
        let conflict =
            configure(&["--id", "4", "--node-labels", "linux", "--no-node-labels"]).unwrap_err();
        assert!(conflict.contains("same setting"), "{conflict}");
        // `mission add` carries them with or without a gate.
        let words: Vec<String> = ["add", "--text", "t", "--node-labels", "x86_64,linux"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let (_, flags) = split_mission(&words).expect("flags");
        let settings = super::Settings::from(&flags).expect("labels alone");
        assert!(settings.given);
        assert_eq!(settings.node_labels, ["linux", "x86_64"]);
    }

    #[test]
    fn configure_sets_clears_and_validates_preset() {
        assert_eq!(
            configure(&["--id", "19", "--preset", " kimi-k3-flash "]),
            Ok(json!({"objectives": {"preset": "kimi-k3-flash"}}))
        );
        assert_eq!(
            configure(&["--id", "19", "--no-preset"]),
            Ok(json!({"objectives": {"preset": null}}))
        );
        for bad in ["", "   ", "bad preset", "a/b", &"p".repeat(129)] {
            let err = configure(&["--id", "19", "--preset", bad]).expect_err(bad);
            assert!(err.contains("--preset"), "{bad}: {err}");
        }
        let conflict =
            configure(&["--id", "19", "--preset", "kimi-k3-flash", "--no-preset"]).unwrap_err();
        assert!(conflict.contains("same setting"), "{conflict}");
        let model_conflict = configure(&[
            "--id",
            "19",
            "--preset",
            "kimi-k3-flash",
            "--model",
            "cheap",
        ])
        .unwrap_err();
        assert!(model_conflict.contains("--model"), "{model_conflict}");
    }

    #[test]
    fn mission_status_parses_json_as_boolean_switch() {
        let to_args = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        let args_only = to_args(&["status", "--json"]);
        let (verb, flags) = split_mission(&args_only).expect("status --json");
        assert_eq!(verb, "status");
        assert!(flags.switch("json"));
        flags
            .reject_unknown(&super::mission_flags(verb))
            .expect("json allowed on status");

        let (_, with_id) =
            split_mission(&to_args(&["status", "--id", "42", "--json"])).expect("--id --json");
        assert_eq!(with_id.get("id").as_deref(), Some("42"));
        assert!(with_id.switch("json"));

        let (_, json_first) =
            split_mission(&to_args(&["status", "--json", "--id", "42"])).expect("--json --id");
        assert_eq!(json_first.get("id").as_deref(), Some("42"));
        assert!(json_first.switch("json"));

        let err = split_mission(&to_args(&["status", "--json", "true"]))
            .expect_err("--json must reject value argument");
        assert!(err.contains("--json takes no value"), "{err}");
    }

    #[test]
    fn configure_refuses_an_unknown_flag_or_a_switch_with_a_value_for_its_setting() {
        for (words, said) in [
            (
                vec!["--id", "4", "--toolcalls", "600"],
                "has no --toolcalls",
            ),
            (vec!["--id", "4", "--clear", "gate"], "has no --clear"),
            (
                vec!["--id", "4", "--minutes", "5", "--no-budget"],
                "same setting",
            ),
            (
                vec!["--id", "4", "--minutes", "5", "--no-minutes"],
                "same setting",
            ),
            (
                vec!["--id", "4", "--gate", "/", "--no-gate"],
                "same setting",
            ),
            (
                vec!["--id", "4", "--workers", "2", "--no-objectives"],
                "same setting",
            ),
            (
                vec!["--id", "4", "--resident", "r", "--no-objectives"],
                "same setting",
            ),
            (
                vec!["--id", "4", "--workers", "2", "--no-workers"],
                "same setting",
            ),
        ] {
            let refused = configure(&words).expect_err(said);
            assert!(refused.contains(said), "{words:?}: {refused}");
        }
        // A switch and a value for different keys of one setting go together.
        assert_eq!(
            configure(&["--id", "4", "--workers", "2", "--no-minutes"]),
            Ok(json!({"objectives": {"workers": 2}, "budget": {"minutes": null}}))
        );
    }

    #[test]
    fn a_holds_bound_is_one_second_to_a_day_three_hours_by_default() {
        assert_eq!(hold_bound(None), Ok(10_800));
        assert_eq!(hold_bound(Some("1")), Ok(1));
        assert_eq!(hold_bound(Some("20")), Ok(20));
        assert_eq!(hold_bound(Some("86400")), Ok(86_400));
        for bad in ["0", "-5", "86401", "3h", " 20", "1.5", "99999999999"] {
            let refused = hold_bound(Some(bad)).expect_err(bad);
            assert!(
                refused.contains("SPAWN_SOURCE_HOLD_SECS") && refused.contains(bad),
                "{bad}: {refused}"
            );
        }
    }

    fn flags(words: &[&str]) -> Flags {
        let words: Vec<String> = words.iter().map(ToString::to_string).collect();
        Flags::parse(&words).expect("valid flags")
    }

    /// `spawn mission push --withdraw` goes alone: with any other flag of a
    /// push it is an error that names them, never a withdrawal that
    /// ignored them.
    #[test]
    fn withdraw_takes_no_other_flag_of_a_push() {
        let push = |words: &[&str]| {
            let mut words: Vec<String> = words.iter().map(ToString::to_string).collect();
            words.insert(0, "push".to_string());
            withdrawn(&split_mission(&words).expect("flags").1)
        };
        assert_eq!(push(&["--source", "/s", "--commit", "abc"]), Ok(None));
        assert_eq!(push(&["--withdraw", "42"]), Ok(Some(42)));
        assert_eq!(
            push(&["--withdraw", "x"]),
            Err("--withdraw must be a number, not x".to_string())
        );
        for other in [
            &["--source", "/s"][..],
            &["--commit", "abc"],
            &["--repo", "/r"],
            &["--wait", "5"],
            &["--reason", "why"],
            &["--gated"],
            &["--urgent"],
        ] {
            let refused = push(&[&["--withdraw", "42"], other].concat()).expect_err("refused");
            assert!(
                refused.starts_with("--withdraw <request> goes alone")
                    && refused.contains(&format!("(given: {})", other[0])),
                "{refused}"
            );
        }
        assert!(
            push(&["--urgent", "--withdraw", "42", "--wait", "5", "--gated"])
                .expect_err("refused")
                .contains("(given: --gated, --urgent, --wait)")
        );
    }

    #[test]
    fn resolve_text_or_file_handles_inline_stdin_file_and_rejects_bad_inputs() {
        use std::io::Cursor;
        let resolve = |args: &[&str], input: &[u8]| {
            super::resolve_text_or_file(
                &flags(args),
                "brief",
                "brief-file",
                &mut Cursor::new(input),
            )
        };
        let resolve_opt = |args: &[&str], input: &[u8]| {
            super::resolve_optional_text_or_file(
                &flags(args),
                "reason",
                "reason-file",
                &mut Cursor::new(input),
            )
        };

        // 1. --brief <inline>
        assert_eq!(resolve(&["--brief", "Fix typo"], b"").unwrap(), "Fix typo");

        // 2. --brief - from stdin with multiline & special characters verbatim
        let special =
            "Line 1: $HOME `whoami` $(id) \"quotes\" 'single'\nLine 2: 重大决策 & chmod\n";
        assert_eq!(
            resolve(&["--brief", "-"], special.as_bytes()).unwrap(),
            special
        );

        // 3. --brief-file <path> with >8KB long UTF-8 text verbatim
        let tmp = std::env::temp_dir().join(format!("spawn-brief-test-{}.md", std::process::id()));
        let long_brief = format!(
            "# Brief\n{}{}",
            "架构设计与安全校验 --flag=\"val\" $VAR\n",
            "x".repeat(9000)
        );
        std::fs::write(&tmp, &long_brief).unwrap();
        let tmp_str = tmp.to_string_lossy().to_string();
        assert_eq!(
            resolve(&["--brief-file", &tmp_str], b"").unwrap(),
            long_brief
        );

        // 4. Reject mutually exclusive flags & missing/empty inputs
        for (args, input, needle) in [
            (
                vec!["--brief", "a", "--brief-file", &tmp_str],
                &b""[..],
                "not both",
            ),
            (vec![], &b""[..], "is required"),
            (vec!["--brief", "-"], &b"   \n"[..], "empty input"),
        ] {
            let err = resolve(&args, input).unwrap_err();
            assert!(err.contains(needle), "{args:?}: {err}");
        }
        assert!(
            resolve(
                &["--brief-file", "/nonexistent/spawn-brief-missing.md"],
                b""
            )
            .is_err()
        );
        std::fs::write(&tmp, "   \n\t  ").unwrap();
        assert!(
            resolve(&["--brief-file", &tmp_str], b"")
                .unwrap_err()
                .contains("is empty")
        );
        let _ = std::fs::remove_file(&tmp);

        // 6. Optional --reason / --reason-file for reassign
        assert_eq!(resolve_opt(&[], b"").unwrap(), None);
        assert_eq!(
            resolve_opt(&["--reason", "-"], b"worker stalled on OOM")
                .unwrap()
                .as_deref(),
            Some("worker stalled on OOM")
        );
        assert!(resolve_opt(&["--reason", "x", "--reason-file", "/tmp/r.txt"], b"").is_err());
    }

    fn sample_parity_episodes() -> Vec<spawn_core::control::TaskEpisode> {
        use spawn_core::control::{ControlRecord, replay_task_episodes};
        let events: Vec<_> = [
            json!({
                "type": "mission.added",
                "id": 10,
                "text": "ship",
                "origin": "human",
                "sources": []
            }),
            json!({
                "type": "task.assigned", "id": 50, "mission_id": 10, "kind": "ephemeral",
                "agent_id": "agent_w_50", "session_id": "session_w_50", "brief": "fix parser",
                "model": "cheap", "difficulty": "l1", "preset_id": "cheap-l1"
            }),
            json!({"type": "task.delivered", "id": 50, "command_id": 7}),
            json!({"type": "task.reported", "id": 50, "report": "draft"}),
            json!({
                "type": "task.reviewed",
                "id": 50,
                "accepted": false,
                "note": "edge case",
                "revision": 0,
            }),
            json!({
                "type": "task.rerouted", "id": 50, "preset_id": "neon-l2",
                "model": "default", "from_preset_id": "cheap-l1", "revision": 1
            }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, v)| {
            let seq = i64::try_from(i + 1).unwrap();
            (
                seq,
                999 + seq,
                ControlRecord::from_value_strict(&v).unwrap(),
            )
        })
        .collect();
        replay_task_episodes(&events)
    }

    #[test]
    fn episodes_parity_matches_and_detects_every_field_drift() {
        let episodes = sample_parity_episodes();
        let matching_row = json!({
            "id": 50,
            "mission_id": 10,
            "state": "revise",
            "revisions": 1,
            "quality_rejections": 1,
            "difficulty": 1,
            "preset_id": "neon-l2",
            "first_preset_id": "cheap-l1",
            "model": "default",
            "agent_id": "agent_w_50",
            "session_id": "session_w_50",
        });

        let (ok, drifts) = spawn_postgres::PostgresStore::compare_episode_parity(
            &episodes,
            std::slice::from_ref(&matching_row),
        );
        assert!(ok, "expected parity match, got {drifts:?}");
        assert!(drifts.is_empty());

        let summary = json!({
            "total": 1,
            "landed": 0,
            "accepted": 0,
            "rejected": 0,
            "cancelled": 0,
            "aborted": 0,
            "over_budget": 0,
            "in_flight": 1,
            "total_rework": 1,
            "total_reroutes": 1,
            "review_sync_points": 1,
            "gate_verdicts": 0,
            "warnings": 0,
        });
        let ok_payload = super::build_episodes_cli_payload(
            Some(10),
            true,
            &episodes,
            &summary,
            Some((ok, &drifts)),
        );
        assert_eq!(ok_payload["parity_ok"], json!(true));
        assert_eq!(ok_payload["drift_count"], json!(0));
        let ok_text = super::format_episodes_text(&episodes, &summary, Some((ok, &drifts)));
        assert!(ok_text.contains("parity: OK (1 task(s) matched mission_tasks)"));

        for (sql_key, drift_field, bad_val) in [
            ("state", "state", json!("delivered")),
            ("revisions", "rework", json!(9)),
            ("quality_rejections", "quality_rejections", json!(0)),
            ("difficulty", "difficulty", json!(3)),
            ("preset_id", "preset_id", json!("other-preset")),
            ("first_preset_id", "first_preset_id", json!(null)),
            ("model", "model", json!("cheap")),
            ("agent_id", "agent_id", json!("agent_other")),
            ("session_id", "session_id", json!("session_other")),
        ] {
            let mut mutated = matching_row.clone();
            mutated[sql_key] = bad_val;
            let (is_ok, field_drifts) =
                spawn_postgres::PostgresStore::compare_episode_parity(&episodes, &[mutated]);
            assert!(!is_ok, "expected drift on {sql_key}");
            assert_eq!(field_drifts.len(), 1);
            assert_eq!(field_drifts[0]["field"], json!(drift_field));
            let drift_text =
                super::format_episodes_text(&episodes, &summary, Some((is_ok, &field_drifts)));
            assert!(drift_text.contains("parity: DRIFT (1 mismatch(es))"));
            assert!(drift_text.contains(&format!("field={drift_field}")));
        }

        let (missing_sql_ok, missing_sql_drifts) =
            spawn_postgres::PostgresStore::compare_episode_parity(&episodes, &[]);
        assert!(!missing_sql_ok);
        assert_eq!(missing_sql_drifts[0]["field"], json!("sql_row"));

        let extra_row = json!({
            "id": 999,
            "mission_id": 10,
            "state": "assigned",
            "revisions": 0,
            "quality_rejections": 0,
            "difficulty": 2,
            "preset_id": null,
            "first_preset_id": null,
            "model": "default",
            "agent_id": "agent_w_999",
            "session_id": "session_w_999",
        });
        let (extra_ok, extra_drifts) = spawn_postgres::PostgresStore::compare_episode_parity(
            &episodes,
            &[matching_row, extra_row],
        );
        assert!(!extra_ok);
        assert_eq!(extra_drifts[0]["field"], json!("episode"));
        assert_eq!(extra_drifts[0]["task_id"], json!(999));
    }
}

#[cfg(test)]
mod database_tests {
    #![allow(clippy::disallowed_methods)]
    use std::io::Cursor;

    use serde_json::json;

    use spawn_postgres::testing::TestSchema;

    use crate::Flags;

    fn flags(words: &[&str]) -> Flags {
        Flags::parse_with_switches(
            &words.iter().map(ToString::to_string).collect::<Vec<_>>(),
            &["again", "pin"],
        )
        .unwrap()
    }

    /// P2: `--placement` reaches the store on every assignment path and is
    /// answered; the store's refusal of a sourceless remote task is said.
    #[test]
    fn assign_placement_is_recorded_answered_and_refused_without_a_source() {
        let schema = TestSchema::new("cli_missions_placement");
        let store = schema.store();
        let sourced = store
            .mission_add("Placed", &json!(["/srv/acme"]), "human")
            .unwrap();
        let bare = store.mission_add("Bare", &json!([]), "human").unwrap();
        let assign = |mission: i64, extra: &[&str]| {
            let mission = mission.to_string();
            let mut words = vec![
                "--mission",
                &mission,
                "--kind",
                "ephemeral",
                "--worker",
                "w",
            ];
            words.extend_from_slice(extra);
            super::assign_with_reader(&store, &flags(&words), &mut Cursor::new(b""))
        };
        let routed = assign(
            sourced,
            &["--brief", "remote review", "--placement", "remote"],
        );
        let routed = routed.expect("placed on a node");
        assert_eq!(routed["placement"], json!("remote"));
        let direct = assign(
            sourced,
            &[
                "--brief",
                "direct",
                "--model",
                "cheap",
                "--placement",
                "local",
            ],
        )
        .expect("placed here");
        assert_eq!(direct["placement"], json!("local"));
        let rows = store.delivery_rows().unwrap();
        for (answer, placement) in [(&routed, "remote"), (&direct, "local")] {
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == answer["task"])
                .unwrap();
            assert_eq!(row["placement"], json!(placement), "{row}");
        }
        let error = assign(bare, &["--brief", "nowhere", "--placement", "remote"])
            .expect_err("a remote task needs a source");
        assert!(error.contains("has no source"), "{error}");
    }

    #[test]
    fn parse_task_commits_diff_and_land_args_validate_correctly() {
        let commits = super::parse_task_commits_args(&["42".to_string(), "--json".to_string()])
            .expect("commits positional");
        assert_eq!(commits.task_id, 42);
        assert!(commits.json);

        let diff = super::parse_task_diff_args(&[
            "--id".to_string(),
            "7".to_string(),
            "--stat".to_string(),
        ])
        .expect("diff --id");
        assert_eq!(diff.task_id, 7);
        assert!(diff.stat);

        let land_default = super::parse_task_land_args(&["9".to_string()]).expect("default land");
        assert_eq!(land_default.mode, super::LandMode::FfOnly);
        assert!(!land_default.dry_run);
        assert!(!land_default.json);

        let land_squash = super::parse_task_land_args(&[
            "9".to_string(),
            "--squash".to_string(),
            "--dry-run".to_string(),
            "--json".to_string(),
        ])
        .expect("squash dry run");
        assert_eq!(land_squash.mode, super::LandMode::Squash);
        assert!(land_squash.dry_run);
        assert!(land_squash.json);

        let conflict = super::parse_task_land_args(&[
            "9".to_string(),
            "--ff-only".to_string(),
            "--squash".to_string(),
        ])
        .expect_err("ff-only + squash must fail");
        assert!(conflict.contains("not both"), "{conflict}");

        assert!(super::parse_task_commits_args(&[]).is_err());
        assert!(super::parse_task_commits_args(&["0".to_string()]).is_err());
        assert!(super::parse_task_diff_args(&["5".to_string(), "--bogus".to_string()]).is_err());
    }

    #[test]
    fn resolve_preserved_ref_prefers_task_head_then_worker_head_then_spawn_branch() {
        let dir = super::TempDirGuard::create("spawn-task-ref-order").expect("temp dir");
        let bare = dir.path.join("mission.git");
        let work = dir.path.join("work");
        let run_test_git = |cwd: Option<&std::path::Path>, args: &[&str]| -> String {
            let mut cmd = spawn_host::test_git_command();
            if let Some(path) = cwd {
                cmd.arg("-C").arg(path);
            }
            let out = cmd.args(args).output().expect("run test git");
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_test_git(None, &["init", "--bare", bare.to_str().expect("utf8")]);
        run_test_git(
            None,
            &[
                "clone",
                bare.to_str().expect("utf8"),
                work.to_str().expect("utf8"),
            ],
        );
        run_test_git(Some(&work), &["checkout", "-B", "main"]);
        std::fs::write(work.join("README.md"), "base\n").expect("write");
        run_test_git(Some(&work), &["add", "README.md"]);
        run_test_git(Some(&work), &["commit", "-m", "base"]);
        run_test_git(Some(&work), &["push", "origin", "main:refs/heads/main"]);

        let push_commit = |file: &str, body: &str, msg: &str, refspec: &str| -> String {
            std::fs::write(work.join(file), body).expect("write");
            run_test_git(Some(&work), &["add", file]);
            run_test_git(Some(&work), &["commit", "-m", msg]);
            let sha = run_test_git(Some(&work), &["rev-parse", "HEAD"]);
            run_test_git(
                Some(&work),
                &["push", "origin", &format!("{sha}:{refspec}")],
            );
            sha
        };

        for (file, body, msg, refname) in [
            (
                "a.txt",
                "branch\n",
                "branch commit",
                "refs/heads/spawn/agent_w1",
            ),
            (
                "b.txt",
                "worker\n",
                "worker head",
                "refs/spawn/workers/agent_w1/head",
            ),
            ("c.txt", "task\n", "task head", "refs/spawn/tasks/7/head"),
        ] {
            let sha = push_commit(file, body, msg, refname);
            assert_eq!(
                super::resolve_preserved_ref(&bare, 7, "agent_w1").expect(refname),
                (refname.to_string(), sha)
            );
        }

        let missing =
            super::resolve_preserved_ref(&bare, 99, "agent_none").expect_err("missing ref");
        assert!(missing.contains("refs/spawn/tasks/99/head"), "{missing}");
    }

    #[test]
    fn missions_rs_has_zero_spawn_host_git_references() {
        let src = include_str!("missions.rs");
        let forbidden = format!("spawn_host{}git", "::");
        assert!(
            !src.contains(&forbidden),
            "missions.rs must not reference {forbidden}"
        );
    }

    struct D6ReviewFixture {
        harness: TestD6Harness,
        project: String,
        task_id: i64,
        task_ref: String,
        base_pub: spawn_host::PublishedSnapshot,
        task_pub: spawn_host::PublishedSnapshot,
        ctx: super::TaskRepoContext,
        resolved: super::ResolvedTaskRefs,
    }

    impl D6ReviewFixture {
        fn new(schema_name: &str, dir_prefix: &str) -> Self {
            let harness = TestD6Harness::new(schema_name, dir_prefix, true);
            // Intentional non-existent source repo path on disk (pure D6 mode).
            let project = harness
                .guard
                .path
                .join("pure-d6-source.git")
                .to_string_lossy()
                .into_owned();
            let base_pub = harness.publish_main(
                &project,
                &[(b"hello.txt", b"base line\n")],
                1_700_000_000_000,
                "initial base commit",
            );
            let mission_id = gated_mission(&harness.store, "D6 task inspection mission", &project);
            let task_id = harness
                .store
                .task_assign(
                    mission_id,
                    "ephemeral",
                    "agent_d6",
                    "d6 change brief",
                    "default",
                )
                .expect("task assign");
            let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, "head");
            let task_pub = harness.publish_branch(
                &project,
                &task_ref,
                &[(b"hello.txt", b"updated line\nsecond line\n")],
                std::slice::from_ref(&base_pub.snapshot),
                1_700_000_100_000,
                "implement d6 change",
            );
            let ctx = super::load_task_repo(&harness.store, task_id, Some(&harness.root_str))
                .expect("load d6 ctx");
            let resolved = super::resolve_task_refs(&harness.store, &ctx).expect("resolve d6 refs");
            Self {
                harness,
                project,
                task_id,
                task_ref,
                base_pub,
                task_pub,
                ctx,
                resolved,
            }
        }

        fn assert_commits_and_diff(&self) {
            assert!(matches!(self.ctx.repo, super::TaskRepo::D6Ledger { .. }));
            assert!(self.ctx.is_landable());
            let described = self.ctx.repo.describe();
            assert!(described.starts_with("D6 ledger project "), "{described}");
            assert!(self.resolved.base_snapshot.is_some());
            assert!(self.resolved.head_snapshot.is_some());
            assert_eq!(self.resolved.resolved_ref, self.task_ref);
            assert_eq!(self.resolved.base_sha, self.base_pub.git_oid.to_hex());
            assert_eq!(self.resolved.head_sha, self.task_pub.git_oid.to_hex());

            let (_review_guard, review_dir) = super::materialize_review_repo(
                &self.harness.store,
                &self.ctx,
                &self.resolved,
                Some(&self.harness.cas_dir),
            )
            .expect("materialize d6 review repo");
            let commits = super::list_commits_ahead(
                &review_dir,
                &self.resolved.base_sha,
                &self.resolved.head_sha,
            )
            .expect("list d6 commits ahead");
            assert_eq!(commits.len(), 1);
            assert_eq!(commits[0].sha, self.task_pub.git_oid.to_hex());
            assert_eq!(commits[0].subject, "implement d6 change");

            let range = format!("{}...{}", self.resolved.base_sha, self.resolved.head_sha);
            let diff = super::run_git_raw(
                &review_dir,
                &["diff", "--no-ext-diff", &range, "--"],
                "diff",
            )
            .expect("d6 diff");
            assert!(diff.contains("+updated line"), "{diff}");
        }

        fn execute_land(&self, mode: super::LandMode, dry_run: bool) -> Result<(), String> {
            super::execute_task_land(
                &self.harness.store,
                &super::TaskLandArgs {
                    task_id: self.task_id,
                    mode,
                    dry_run,
                    json: false,
                    root: Some(self.harness.root_str.clone()),
                },
                Some(&self.harness.cas_dir),
            )
        }

        fn publish_integrate_candidate(&self) -> spawn_host::PublishedSnapshot {
            publish_tree_commit(
                &self.harness.cas,
                &self.harness.ledger,
                &PublishSpec {
                    project: &self.project,
                    kind: spawn_host::D6RefKind::Branch,
                    ref_name: "refs/heads/integrate-candidate",
                    files: &[(b"hello.txt", b"updated line\nsecond line\n")],
                    parents: &[
                        self.base_pub.snapshot.clone(),
                        self.task_pub.snapshot.clone(),
                    ],
                    at_ms: 1_700_000_200_000,
                    msg: "integrate candidate",
                },
            )
        }
    }

    #[test]
    fn d6_integrate_two_parent_candidate_lands_ff_only() {
        let f = D6ReviewFixture::new("missions_d6_integrate_ff", "missions-d6-integrate-ff");
        let cand = f.publish_integrate_candidate();
        assert_ne!(cand.git_oid, f.task_pub.git_oid);
        record_task_gate_acceptance(
            &f.harness.store,
            f.task_id,
            &f.base_pub.git_oid.to_hex(),
            &cand.git_oid.to_hex(),
            &f.project,
        );
        f.execute_land(super::LandMode::FfOnly, false)
            .expect("two-parent integrate candidate ff-only land succeeds");
        assert_eq!(
            latest_main_ref_snapshot(&f.harness.store, &f.project),
            cand.snapshot.to_string()
        );
    }

    #[test]
    fn d6_integrate_two_parent_candidate_lands_squash() {
        let f = D6ReviewFixture::new("missions_d6_integrate_sq", "missions-d6-integrate-sq");
        let cand = f.publish_integrate_candidate();
        assert_ne!(cand.git_oid, f.task_pub.git_oid);
        record_task_gate_acceptance(
            &f.harness.store,
            f.task_id,
            &f.base_pub.git_oid.to_hex(),
            &cand.git_oid.to_hex(),
            &f.project,
        );
        f.execute_land(super::LandMode::Squash, false)
            .expect("two-parent integrate candidate squash land succeeds");
        assert_eq!(
            latest_main_ref_snapshot(&f.harness.store, &f.project),
            cand.snapshot.to_string()
        );
    }

    #[test]
    fn d6_unaccepted_or_mismatched_candidate_lands_fail_closed() {
        let expect_main_unchanged = |f: &D6ReviewFixture, label: &str| {
            assert_eq!(
                latest_main_ref_snapshot(&f.harness.store, &f.project),
                f.base_pub.snapshot.to_string(),
                "{label}"
            );
        };

        let f = D6ReviewFixture::new("missions_d6_unaccepted", "missions-d6-unaccepted");
        for mode in [super::LandMode::FfOnly, super::LandMode::Squash] {
            for dry_run in [false, true] {
                let err = f
                    .execute_land(mode, dry_run)
                    .expect_err("unaccepted D6 task land must refuse");
                assert!(err.contains("no accepted gate verdict"), "{err}");
            }
            expect_main_unchanged(&f, "unaccepted candidate moved D6 main");
        }

        let wrong_tree = D6ReviewFixture::new("missions_d6_wrong_tree", "missions-d6-wrong-tree");
        let tampered = publish_tree_commit(
            &wrong_tree.harness.cas,
            &wrong_tree.harness.ledger,
            &PublishSpec {
                project: &wrong_tree.project,
                kind: spawn_host::D6RefKind::Branch,
                ref_name: "refs/heads/integrate-wrong-tree",
                files: &[(b"hello.txt", b"tampered line\n")],
                parents: &[
                    wrong_tree.base_pub.snapshot.clone(),
                    wrong_tree.task_pub.snapshot.clone(),
                ],
                at_ms: 1_700_000_300_000,
                msg: "wrong tree integrate candidate",
            },
        );
        record_task_gate_acceptance(
            &wrong_tree.harness.store,
            wrong_tree.task_id,
            &wrong_tree.base_pub.git_oid.to_hex(),
            &tampered.git_oid.to_hex(),
            &wrong_tree.project,
        );
        let err = wrong_tree
            .execute_land(super::LandMode::Squash, false)
            .expect_err("wrong-tree D6 squash land must refuse");
        assert!(
            err.contains("does not match expected squashed tree"),
            "{err}"
        );
        expect_main_unchanged(&wrong_tree, "wrong-tree candidate moved D6 main");

        let wrong_base = D6ReviewFixture::new("missions_d6_wrong_base", "missions-d6-wrong-base");
        let unrelated = wrong_base.harness.publish_branch(
            &wrong_base.project,
            "refs/heads/unrelated-root",
            &[(b"hello.txt", b"unrelated root\n")],
            &[],
            1_700_000_400_000,
            "unrelated root",
        );
        let off_base = publish_tree_commit(
            &wrong_base.harness.cas,
            &wrong_base.harness.ledger,
            &PublishSpec {
                project: &wrong_base.project,
                kind: spawn_host::D6RefKind::Branch,
                ref_name: "refs/heads/integrate-wrong-base",
                files: &[(b"hello.txt", b"updated line\nsecond line\n")],
                parents: std::slice::from_ref(&unrelated.snapshot),
                at_ms: 1_700_000_500_000,
                msg: "wrong base integrate candidate",
            },
        );
        record_task_gate_acceptance(
            &wrong_base.harness.store,
            wrong_base.task_id,
            &wrong_base.base_pub.git_oid.to_hex(),
            &off_base.git_oid.to_hex(),
            &wrong_base.project,
        );
        for (mode, needle) in [
            (
                super::LandMode::FfOnly,
                "does not descend from current main",
            ),
            (
                super::LandMode::Squash,
                "do not descend from expected base snapshot",
            ),
        ] {
            let err = wrong_base
                .execute_land(mode, false)
                .expect_err("wrong-base D6 candidate land must refuse");
            assert!(err.contains(needle), "{err}");
            expect_main_unchanged(&wrong_base, "wrong-base candidate moved D6 main");
        }
    }

    #[test]
    fn d6_task_commits_diff_and_land_work_against_pg_and_cas() {
        let f = D6ReviewFixture::new("missions_d6_review", "missions-d6-review");
        f.assert_commits_and_diff();

        record_task_gate_acceptance(
            &f.harness.store,
            f.task_id,
            &f.base_pub.git_oid.to_hex(),
            &f.task_pub.git_oid.to_hex(),
            &f.project,
        );
        f.execute_land(super::LandMode::FfOnly, false)
            .expect("live d6 ff-only task land succeeds");

        assert_eq!(
            latest_main_ref_snapshot(&f.harness.store, &f.project),
            f.task_pub.snapshot.to_string()
        );
        let logs = f
            .harness
            .store
            .list_ref_log_for_project(&f.project, 100)
            .expect("list ref log");
        assert!(
            logs.iter().any(|row| row.project == f.project
                && row.name == "main"
                && row.old_snapshot.as_deref() == Some(f.base_pub.snapshot.to_string().as_str())
                && row.new_snapshot == f.task_pub.snapshot.to_string()),
            "missing D6 land entry in ref log: {logs:?}"
        );

        let repeat_err = f
            .execute_land(super::LandMode::FfOnly, false)
            .expect_err("re-landing already landed task must report nothing to land");
        assert!(repeat_err.contains("nothing to land"), "{repeat_err}");
    }

    #[test]
    fn task_repo_landability_and_description_match_adt() {
        let local = |p: &str, bare: bool| super::TaskRepo::LocalGit {
            git_dir: std::path::PathBuf::from(p),
            bare,
        };
        let d6 = |p: &str| super::TaskRepo::D6Ledger { project: p.into() };
        for (repo, source, landable, desc, has_git_dir) in [
            (
                local("/tmp/origin.git", true),
                None,
                true,
                Some("local repository /tmp/origin.git"),
                true,
            ),
            (
                local("/tmp/work", false),
                Some("/tmp/work"),
                false,
                None,
                true,
            ),
            (
                local("/tmp/mirror.git", true),
                Some("https://github.com/org/repo.git"),
                false,
                None,
                true,
            ),
            (
                d6("default"),
                None,
                true,
                Some("D6 ledger project \"default\""),
                false,
            ),
            (
                d6("https://github.com/org/repo.git"),
                Some("https://github.com/org/repo.git"),
                false,
                Some("D6 ledger project \"https://github.com/org/repo.git\""),
                false,
            ),
        ] {
            let ctx = super::TaskRepoContext {
                task_id: 1,
                mission_id: 1,
                agent_id: "w_1".into(),
                brief: "test".into(),
                candidate: None,
                repo,
                root: None,
                source: source.map(str::to_string),
            };
            assert_eq!(ctx.is_landable(), landable);
            assert_eq!(ctx.repo.local_git_dir().is_some(), has_git_dir);
            if let Some(expected) = desc {
                assert_eq!(ctx.repo.describe(), expected);
            }
        }
    }

    /// Mission `text` on `project`, with a gate: only a gated mission's
    /// task takes a gate's acceptance (spawn_integrator_record).
    fn gated_mission(store: &spawn_postgres::PostgresStore, text: &str, project: &str) -> i64 {
        let mission = store
            .mission_add(text, &json!([project]), "human")
            .expect("mission add");
        store
            .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
            .expect("a gate");
        mission
    }

    fn record_task_gate_acceptance(
        store: &spawn_postgres::PostgresStore,
        task_id: i64,
        base_oid: &str,
        candidate_oid: &str,
        project: &str,
    ) {
        store.task_delivered(task_id, 1).expect("delivered");
        assert!(store.task_reported(task_id, "done").expect("reported"));
        store
            .integrator_record(&json!({
                "type": "task.gated",
                "id": task_id,
                "revision": 0,
                "verdict": "accepted",
                "base": base_oid,
                "candidate": candidate_oid,
                "project": project,
            }))
            .expect("accepted verdict");
    }

    struct PublishSpec<'a> {
        project: &'a str,
        kind: spawn_host::D6RefKind,
        ref_name: &'a str,
        files: &'a [(&'a [u8], &'a [u8])],
        parents: &'a [spawn_cas::Digest],
        at_ms: i64,
        msg: &'a str,
    }

    fn publish_tree_commit(
        cas: &spawn_host::CasMerkleStore,
        ledger: &crate::sources::PostgresRefLedger,
        spec: &PublishSpec<'_>,
    ) -> spawn_host::PublishedSnapshot {
        use spawn_cas::{Tree, TreeEntry, TreeEntryKind};
        use spawn_host::{PublishRequest, format_commit_body};

        let mut entries = Vec::with_capacity(spec.files.len());
        for (name, bytes) in spec.files {
            let (blob, len) = cas.put_bytes_blob(bytes).expect("blob");
            entries.push(TreeEntry {
                kind: TreeEntryKind::File,
                name: name.to_vec(),
                id: blob.as_bytes(),
                size: len,
            });
        }
        let tree = cas
            .put_tree_cached(&Tree::from_entries(entries).expect("tree"))
            .expect("put tree");
        let ts_secs = spec.at_ms / 1000;
        let author = format!("Spawn Test <test@spawn.local> {ts_secs} +0000");
        let body = format_commit_body(&author, &author, &format!("{}\n", spec.msg));
        cas.publish_snapshot(
            ledger,
            &PublishRequest {
                project: spec.project,
                ref_name: spec.ref_name,
                kind: spec.kind,
                expected_ref: None,
                tree: &tree,
                parents: spec.parents,
                commit_body: &body,
                created_at_ms: spec.at_ms,
                reason: spec.msg,
                landing_task_id: None,
            },
        )
        .expect("publish snapshot")
    }

    struct TestD6Harness {
        _schema: spawn_postgres::testing::TestSchema,
        store: std::sync::Arc<spawn_postgres::PostgresStore>,
        guard: super::TempDirGuard,
        root_str: String,
        cas_dir: std::path::PathBuf,
        cas: spawn_host::CasMerkleStore,
        ledger: crate::sources::PostgresRefLedger,
    }

    impl TestD6Harness {
        fn new(schema_name: &str, dir_prefix: &str, mark_d6: bool) -> Self {
            let schema = spawn_postgres::testing::TestSchema::new(schema_name);
            let store = std::sync::Arc::new(schema.store());
            let guard = super::TempDirGuard::create(dir_prefix).expect("temp dir");
            let root = guard.path.join("ws-root");
            std::fs::create_dir_all(&root).expect("create root");
            if mark_d6 {
                std::fs::write(root.join(".spawn-backend"), "d6\n").expect("backend marker");
            }
            let root_str = root.to_string_lossy().into_owned();
            let cas_dir = root.join(".cas");
            let cas = spawn_host::CasMerkleStore::open(&cas_dir).expect("open cas");
            let ledger = crate::sources::PostgresRefLedger::new(std::sync::Arc::clone(&store));
            Self {
                _schema: schema,
                store,
                guard,
                root_str,
                cas_dir,
                cas,
                ledger,
            }
        }

        fn publish_main(
            &self,
            project: &str,
            files: &[(&[u8], &[u8])],
            at_ms: i64,
            msg: &str,
        ) -> spawn_host::PublishedSnapshot {
            publish_tree_commit(
                &self.cas,
                &self.ledger,
                &PublishSpec {
                    project,
                    kind: spawn_host::D6RefKind::Main,
                    ref_name: "main",
                    files,
                    parents: &[],
                    at_ms,
                    msg,
                },
            )
        }

        fn publish_branch(
            &self,
            project: &str,
            ref_name: &str,
            files: &[(&[u8], &[u8])],
            parents: &[spawn_cas::Digest],
            at_ms: i64,
            msg: &str,
        ) -> spawn_host::PublishedSnapshot {
            publish_tree_commit(
                &self.cas,
                &self.ledger,
                &PublishSpec {
                    project,
                    kind: spawn_host::D6RefKind::Branch,
                    ref_name,
                    files,
                    parents,
                    at_ms,
                    msg,
                },
            )
        }
    }

    fn latest_main_ref_snapshot(store: &spawn_postgres::PostgresStore, project: &str) -> String {
        store
            .list_refs(Some(project))
            .expect("list refs")
            .into_iter()
            .find(|r| matches!(r.kind, spawn_postgres::RefKind::Main))
            .expect("main present")
            .snapshot
    }

    // --- RSI task #1823: reassign carries the predecessor's contract ---

    const REASSIGN_SOURCE: &str = "/srv/spawn-reassign-contract";

    /// Mission, assigned task and (when `contracted`) its revision-1 contract,
    /// then a `delivered` predecessor ready to reassign.
    fn reassign_fixture(
        store: &spawn_postgres::PostgresStore,
        contracted: bool,
    ) -> (i64, i64, Option<spawn_core::coord::TaskContract>) {
        let mission = store
            .mission_add(
                "Reassign continues the work",
                &json!([REASSIGN_SOURCE]),
                "human",
            )
            .expect("mission");
        let task = store
            .task_assign(mission, "ephemeral", "worker", "brief", "default")
            .expect("task");
        let contract = if contracted {
            use spawn_core::coord::{Acceptance, BaseRef, LeaseMode, NonEmpty, Text};
            use spawn_postgres::testing::coord;
            let mut contract = coord::contract(
                task,
                mission,
                REASSIGN_SOURCE,
                1,
                &[
                    coord::lease("docs/feature-map/registry.json", LeaseMode::Shared),
                    coord::lease("scripts/check.sh", LeaseMode::Exclusive),
                ],
            );
            contract.acceptance = NonEmpty::new(vec![Acceptance::Scenario {
                name: Text::new("check-media").expect("scenario name"),
            }])
            .expect("one acceptance scenario");
            contract.goal =
                Text::new("Deliver check-media under the carried contract").expect("goal");
            contract.base = BaseRef {
                commit: spawn_core::id::CommitId::new("41699a5acc02ca24e993bb28d4217a1cc493f22c")
                    .expect("base commit"),
                snapshot: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .parse()
                    .expect("base snapshot"),
            };
            store.task_contract(&contract).expect("contract recorded");
            Some(contract)
        } else {
            None
        };
        store.task_delivered(task, 1).expect("task delivered");
        (mission, task, contract)
    }

    fn admin_client(schema: &TestSchema) -> postgres::Client {
        let mut client =
            postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("select test schema");
        client
    }

    #[test]
    fn reassign_carries_contract_with_own_event_digest_and_leases() {
        use spawn_core::coord::Canonical;

        let schema = TestSchema::new("reassign_carry_contract");
        let store = schema.store();
        let (mission, old, original) = reassign_fixture(&store, true);
        let original = original.expect("the predecessor is contracted");

        let answer = super::task_reassign_cmd(&store, &flags(&["--id", &old.to_string()]))
            .expect("reassign command");
        let successor = answer["task"].as_i64().expect("successor task id");
        assert_ne!(successor, old);

        // The CLI answer nests the successor's own contract record.
        let view = answer.get("contract").expect("contract view");
        assert_eq!(view["revision"], json!(1));
        let view_event = view["event"].as_i64().expect("event id");
        assert!(view_event > 0);
        assert!(
            view["digest"]
                .as_str()
                .is_some_and(|d| d.starts_with("sha256:"))
        );
        assert_eq!(
            view["base"],
            json!("41699a5acc02ca24e993bb28d4217a1cc493f22c")
        );

        // The successor holds a fresh revision-1 copy of the predecessor's
        // acceptance, leases, base, invariants, goal and context.
        let held = store
            .task_contract_held(successor)
            .expect("read contract")
            .expect("successor has a contract");
        assert_eq!(held.revision, 1);
        assert_eq!(held.contract.task, successor);
        assert_eq!(held.contract.revision, 1);
        assert_eq!(held.contract.mission, mission);
        assert_eq!(held.contract.source.as_str(), REASSIGN_SOURCE);
        assert_eq!(held.contract.acceptance, original.acceptance);
        assert_eq!(held.contract.leases, original.leases);
        assert_eq!(held.contract.base, original.base);
        assert_eq!(held.contract.goal, original.goal);
        assert_eq!(held.contract.invariants, original.invariants);
        assert_eq!(held.contract.context, original.context);
        assert_eq!(held.contract.split_from, None);
        assert_eq!(held.contract.digest().expect("rebuilt digest"), held.digest);
        assert_eq!(
            held.digest.to_string(),
            view["digest"].as_str().expect("digest")
        );

        // Its own task.contracted event and coord_contracts row, and the
        // leases moved off the cancelled predecessor.
        let mut admin = admin_client(&schema);
        let contract_row = admin
            .query_one(
                "select event, digest, revision from coord_contracts where task = $1",
                &[&successor],
            )
            .expect("successor contract row");
        let event_id: i64 = contract_row.get(0);
        let digest: String = contract_row.get(1);
        let revision: i32 = contract_row.get(2);
        assert_eq!(revision, 1);
        assert_eq!(digest, held.digest.to_string());
        assert_eq!(event_id, view["event"].as_i64().expect("event id"));
        let contracted_events: i64 = admin
            .query_one(
                "select count(*) from spawn_events e
                  where e.event_name = 'control.recorded'
                    and e.kind->'detail'->'record'->>'type' = 'task.contracted'
                    and (e.kind->'detail'->'record'->>'id')::bigint = $1",
                &[&successor],
            )
            .expect("event count")
            .get(0);
        assert_eq!(contracted_events, 1);

        let successor_row = admin
            .query_one(
                "select state, reassign_of from mission_tasks where id = $1",
                &[&successor],
            )
            .expect("successor row");
        let state: String = successor_row.get(0);
        let reassign_of: Option<i64> = successor_row.get(1);
        assert_eq!(state, "assigned");
        assert_eq!(reassign_of, Some(old));
        let old_state: String = admin
            .query_one("select state from mission_tasks where id = $1", &[&old])
            .expect("predecessor row")
            .get(0);
        assert_eq!(old_state, "cancelled");

        let successor_leases: i64 = admin
            .query_one(
                "select count(*) from coord_leases where task = $1",
                &[&successor],
            )
            .expect("successor leases")
            .get(0);
        assert_eq!(successor_leases, 2);
        let old_leases: i64 = admin
            .query_one("select count(*) from coord_leases where task = $1", &[&old])
            .expect("predecessor leases")
            .get(0);
        assert_eq!(old_leases, 0);
    }

    #[test]
    fn reassign_without_contract_stays_contractless() {
        let schema = TestSchema::new("reassign_without_contract");
        let store = schema.store();
        let (_mission, old, _) = reassign_fixture(&store, false);

        let answer = super::task_reassign_cmd(&store, &flags(&["--id", &old.to_string()]))
            .expect("reassign");
        let successor = answer["task"].as_i64().expect("successor id");
        assert!(answer.get("contract").is_none());
        assert!(store.task_contract_held(successor).expect("read").is_none());
        assert!(store.task_contract_held(old).expect("read old").is_none());
    }

    #[test]
    fn reassigned_contracted_task_refuses_empty_prose_report() {
        let schema = TestSchema::new("reassign_empty_report");
        let store = schema.store();
        let (_mission, old, _) = reassign_fixture(&store, true);

        let answer = store.task_reassign(old, None).expect("reassign");
        let successor = answer["task"].as_i64().expect("successor id");
        store
            .task_delivered(successor, 2)
            .expect("successor delivered");
        let mut admin = admin_client(&schema);
        let state: String = admin
            .query_one(
                "select state from mission_tasks where id = $1",
                &[&successor],
            )
            .expect("successor state")
            .get(0);
        assert_eq!(state, "delivered");

        let error = store
            .task_reported(successor, "")
            .expect_err("an empty report is prose and must be refused");
        let message = error.to_string();
        assert!(message.contains("has contract"), "{message}");
        assert!(message.contains("never prose"), "{message}");
    }

    #[test]
    fn build_loop_health_aggregates_fixture_facts() {
        let now_ms = 1_700_000_120_000_i64;
        let facts = json!({
            "now_ms": now_ms,
            "mission_id": 1,
            "state": "active",
            "paused": false,
            "halted": null,
            "gate_aborts_total": 7,
            "gate_host_faults_total": 4,
            "gate_rejections_total": 11,
            "task_states": {
                "assigned": 2,
                "reported": 1,
                "revise": 1,
                "landed": 5
            },
            "waiting_tasks": [
                { "id": 101, "state": "reported", "since_ms": now_ms - 95_000 },
                { "id": 102, "state": "assigned", "since_ms": now_ms - 10_000 }
            ],
            "recent_gate_counts": {
                "window_ms": 3_600_000,
                "aborts": 2,
                "host_faults": 1,
                "rejections": 3
            },
            "active_gate_job": {
                "job_id": "gate-101-0",
                "task_id": 101,
                "state": "leased",
                "node": "n252",
                "started_at_ms": now_ms - 45_000
            },
            "last_landed": {
                "commit": "28d6b01155cc",
                "task_id": 99,
                "at_ms": now_ms - 300_000
            },
            "main_red": {
                "scenario": "check-web.sh",
                "main": "28d6b01155cc",
                "since_ms": now_ms - 600_000,
                "last_red_ms": now_ms - 60_000
            }
        });

        let health = super::build_loop_health(&facts, now_ms);
        assert_eq!(health["task_counts"]["assigned"], 2);
        assert_eq!(health["task_counts"]["reported"], 1);
        assert_eq!(health["task_counts"]["landed"], 5);
        assert_eq!(health["task_counts"]["total"], 9);
        assert_eq!(
            health["gate_aborts"],
            json!({"recent": 2, "total": 7, "window_s": 3600})
        );
        assert_eq!(
            health["host_faults"],
            json!({"recent": 1, "total": 4, "window_s": 3600})
        );
        assert_eq!(
            health["rejections"],
            json!({"recent": 3, "total": 11, "window_s": 3600})
        );
        assert_eq!(
            health["oldest_waiting_task"],
            json!({"task_id": 101, "state": "reported", "age_ms": 95_000, "age_s": 95})
        );
        assert_eq!(
            health["active_gate_job"],
            json!({"job_id": "gate-101-0", "task_id": 101, "state": "leased", "node": "n252", "age_ms": 45_000, "age_s": 45})
        );
        assert_eq!(
            health["last_landed"],
            json!({"commit": "28d6b01155cc", "task_id": 99, "at_ms": now_ms - 300_000, "age_ms": 300_000, "age_s": 300})
        );
        assert_eq!(health["main_red"]["active"], true);
        assert_eq!(health["main_red"]["scenario"], "check-web.sh");
        assert_eq!(health["main_red"]["age_ms"], 600_000);
    }

    #[test]
    fn build_loop_health_handles_empty_optional_fields() {
        let now_ms = 1_700_000_000_000_i64;
        let facts = json!({
            "now_ms": now_ms,
            "task_states": {},
            "waiting_tasks": [],
            "recent_gate_counts": { "window_ms": 3_600_000, "aborts": 0, "host_faults": 0, "rejections": 0 },
            "active_gate_job": null,
            "last_landed": null,
            "main_red": null
        });
        let health = super::build_loop_health(&facts, now_ms);
        assert_eq!(health["task_counts"]["total"], 0);
        assert!(health["oldest_waiting_task"].is_null());
        assert!(health["active_gate_job"].is_null());
        assert!(health["last_landed"].is_null());
        assert_eq!(health["main_red"]["active"], false);
    }
}
