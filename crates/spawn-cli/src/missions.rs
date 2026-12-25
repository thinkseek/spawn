//! `spawn mission`, `spawn task`, and `spawn resident` CLI commands.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use spawn_core::event::ModelProfile;
use spawn_core::grading::{
    DifficultyClassification, GradedPreset, RoutingDecision, RoutingError, TaskDifficulty,
    classify_difficulty, route_preset_at, route_preset_balanced_at, route_with_reprobe_balanced,
};
use spawn_core::mission::WorkspaceKind;
use spawn_core::port::StoreError;
use spawn_postgres::{Assignment, PostgresStore};

use crate::sources::StrErr as _;
use crate::sources::{d6_project_candidates, load_d6_project_refs};
use crate::{Flags, open_store};

pub(crate) const USAGE: &str = "usage:
  spawn mission add --text <mission> [--kind code|media|factory|general] [--source <git repo path or URL>] [<settings>]
  spawn mission configure --id N [<settings>] [<clearing switches>]
      settings: --gate <dir> [--accept review|gate] [--minutes N] [--tool-calls N] [--daily-usd N] [--node-labels <l,...>]
                [--backlog <dir> --resident <name> [--workers N] [--features <file>] [--model default|cheap] [--placement local|remote]]
      clearing: --no-gate --no-budget --no-minutes --no-tool-calls --no-daily-usd --no-objectives --no-workers --no-features --no-model --no-placement --no-node-labels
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
  spawn task split <parent-task-id> --split-file <path> [--parent-budget <u64>] [--cas-dir <dir>]
  spawn resident propose --name <name> --charter <text> [--pool <pool>]
  spawn resident approve --name <name>
  spawn resident retire --name <name>";

const HOLD_SECS_DEFAULT: i32 = 10_800;
const HOLD_SECS_MAX: i32 = 86_400;
const HOLD_REASON_CHARS: usize = 500;

const SETTING_FLAGS: [(&str, &str, Option<&str>); 12] = [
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
    ("placement", "objectives", Some("placement")),
    ("node-labels", "node_labels", None),
];

const CLEARING: [(&str, &str, Option<&str>); 11] = [
    ("no-gate", "gate", None),
    ("no-budget", "budget", None),
    ("no-minutes", "budget", Some("minutes")),
    ("no-tool-calls", "budget", Some("tool_calls")),
    ("no-daily-usd", "budget", Some("daily_usd")),
    ("no-objectives", "objectives", None),
    ("no-workers", "objectives", Some("workers")),
    ("no-features", "objectives", Some("features")),
    ("no-model", "objectives", Some("model")),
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

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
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
    let mut view = mission_view(
        &mission,
        root_path,
        &runner,
        dispatcher
            .as_ref()
            .map(|(rows, work)| (rows.as_slice(), work)),
        last_gates.as_ref(),
        Clock::now(&SystemClock).0,
    )?;
    view["workspace_backend"] = crate::config::WorkspaceSettings::peek(root_path);
    if let Ok(audit) = store.dispatch_audit_list(Some(id), None, 20) {
        view["dispatch_admission_audit"] = json!(audit);
    }
    Ok(view)
}

fn print(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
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

enum Placement {
    Model {
        fallback: Option<String>,
    },
    Routed(
        RoutingDecision,
        Option<DifficultyClassification>,
        Option<Box<spawn_core::grading::resource_router::ResourceSelectionDecision>>,
    ),
}

pub(crate) fn assign(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    assign_with_reader(store, flags, &mut lock)
}

pub(crate) fn assign_placing(
    store: &PostgresStore,
    flags: &Flags,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    assign_placed(
        store,
        flags,
        &mut lock,
        crate::grading::reprobe_interval_ms(),
        place,
    )
}

pub(crate) fn assign_with_reader(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
) -> Result<Value, String> {
    assign_with_options(store, flags, reader, crate::grading::reprobe_interval_ms())
}

pub(crate) fn assign_with_options(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
) -> Result<Value, String> {
    assign_placed(
        store,
        flags,
        reader,
        reprobe_interval_ms,
        &mut |assignment| store.task_assign_as(assignment),
    )
}

fn assign_placed(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let placement = flags.get("placement");
    let mut answer = assign_routed(
        store,
        flags,
        reader,
        reprobe_interval_ms,
        &mut |assignment| {
            place(&Assignment {
                placement: placement.as_deref(),
                ..*assignment
            })
        },
    )?;
    if let Some(placement) = placement {
        answer["placement"] = json!(placement);
    }
    Ok(answer)
}

fn assign_routed(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let brief = resolve_text_or_file(flags, "brief", "brief-file", reader)?;
    let target = || -> Result<(i64, String, String), String> {
        Ok((
            id(flags, "mission")?,
            text(flags, "kind")?,
            flags.get("worker").unwrap_or_default(),
        ))
    };
    let direct_engine = direct_engine(flags)?;
    let direct_label = direct_model_label(flags, direct_engine.as_deref())?;
    if direct_engine.is_some() || direct_label.is_some() {
        if ["difficulty", "preset", "policy"]
            .into_iter()
            .any(|k| flags.get(k).is_some())
        {
            return Err(
                "--engine / --model-label bypasses the grading catalog: do not combine with \
                 --difficulty, --preset or --policy"
                    .to_string(),
            );
        }
        let model = model(flags)?;
        let (mission, kind, worker) = target()?;
        let task = place(&Assignment {
            again: flags.switch("again"),
            pin: flags.switch("pin"),
            engine: direct_engine.as_deref(),
            model_label: direct_label.as_deref(),
            ..Assignment::new(mission, &kind, &worker, &brief, model.as_str())
        })
        .se()?;
        let mut answer = json!({ "task": task, "model": model.as_str() });
        if let Some(engine) = direct_engine {
            answer["engine"] = json!(engine);
        }
        if let Some(label) = direct_label {
            answer["model_label"] = json!(label);
        }
        return Ok(answer);
    }
    let (decision, classified, explanation) =
        match placement(store, flags, &brief, reprobe_interval_ms)? {
            Placement::Routed(d, c, e) => (d, c, e),
            Placement::Model { fallback } => {
                let model = model(flags)?;
                let (mission, kind, worker) = target()?;
                let task = place(&Assignment {
                    again: flags.switch("again"),
                    pin: flags.switch("pin"),
                    ..Assignment::new(mission, &kind, &worker, &brief, model.as_str())
                })
                .se()?;
                let mut answer = json!({ "task": task, "model": model.as_str() });
                if let Some(why) = fallback {
                    eprintln!("spawn: agent grading: task {task}: {why}");
                    answer["routing_fallback"] = json!(why);
                }
                return Ok(answer);
            }
        };
    let classification = classified
        .as_ref()
        .map(|c| crate::grading::classification_record(c, &decision));
    let (mission, kind, worker) = target()?;
    let task = place(&Assignment {
        again: flags.switch("again"),
        pin: flags.switch("pin"),
        difficulty: i32::from(decision.difficulty.rank()),
        preset: Some(&decision.preset_id),
        classification: classification.as_ref(),
        ..Assignment::new(
            mission,
            &kind,
            &worker,
            &brief,
            decision.model_profile.as_str(),
        )
    })
    .se()?;
    let answer = routed_assign_answer(
        task,
        &decision,
        classified.as_ref(),
        classification,
        explanation,
    );
    for note in route_notes(&format!("task {task}"), &decision, classified.as_ref()) {
        eprintln!("spawn: agent grading: {note}");
    }
    Ok(answer)
}

fn routed_assign_answer(
    task: i64,
    decision: &RoutingDecision,
    classified: Option<&DifficultyClassification>,
    classification: Option<Value>,
    explanation: Option<Box<spawn_core::grading::resource_router::ResourceSelectionDecision>>,
) -> Value {
    let mut answer = json!({
        "task": task,
        "model": decision.model_profile.as_str(),
        "difficulty": decision.difficulty,
        "preset_id": decision.preset_id,
        "preset_grade": decision.preset_grade
    });
    if let Some(val) = &decision.engine_label {
        answer["engine_label"] = json!(val);
    }
    if let Some(val) = &decision.model_label {
        answer["model_label"] = json!(val);
    }
    if let Some(val) = &decision.execution_profile {
        answer["execution_profile"] = json!(val);
    }
    if let (Some(c), Some(record)) = (classified, classification)
        && c.has_signal()
    {
        answer["classification"] = record;
    }
    if decision.reprobe {
        answer["reprobe"] = json!(true);
    }
    if let Some(explanation) = explanation {
        answer["routing_policy"] = json!(explanation.policy);
        answer["routing_explanation"] = json!(explanation);
    }
    answer
}

fn placement(
    store: &PostgresStore,
    flags: &Flags,
    brief: &str,
    reprobe_interval_ms: i64,
) -> Result<Placement, String> {
    let difficulty = flags
        .get("difficulty")
        .map(|text| {
            TaskDifficulty::parse(&text)
                .ok_or_else(|| format!("--difficulty is l1, l2 or l3, not {text}\n{USAGE}"))
        })
        .transpose()?;
    let preset = flags.get("preset");
    let policy = flags
        .get("policy")
        .map(|text| {
            spawn_core::grading::resource_router::RoutingPolicy::parse(&text).ok_or_else(|| {
                format!(
                    "--policy is auto, subscription-first, quality-first or speed-first, not {text}\n{USAGE}"
                )
            })
        })
        .transpose()?;
    if flags.get("model").is_some() {
        if difficulty.is_some() || preset.is_some() || policy.is_some() {
            return Err(
                "--model keeps the grading catalog out: give it, or --difficulty/--preset/--policy, \
                 not both"
                    .to_string(),
            );
        }
        return Ok(Placement::Model { fallback: None });
    }
    if let Some(policy) = policy {
        let (target_difficulty, classified) = if let Some(d) = difficulty {
            (d, None)
        } else {
            let c = classify_difficulty(brief);
            (c.difficulty, Some(c))
        };
        let (decision, explanation) = crate::grading::resource_routing::route_for_assignment(
            store,
            target_difficulty,
            policy,
            preset.as_deref(),
            crate::grading::now_ms(),
        )?;
        return Ok(Placement::Routed(
            decision,
            classified,
            Some(Box::new(explanation)),
        ));
    }
    let explicit = difficulty.is_some() || preset.is_some();
    if !explicit && flags.get("kind").as_deref() == Some("resident") {
        return Ok(Placement::Model { fallback: None });
    }
    if explicit {
        let now_ms = crate::grading::now_ms();
        let raw_catalog = store.grading_catalog().se()?;
        let catalog = if preset.is_none() {
            let nodes = store.nodes_v1().unwrap_or_default();
            crate::grading::resource_routing::filter_catalog_by_live_nodes(
                raw_catalog,
                &nodes,
                now_ms,
            )
        } else {
            raw_catalog
        };
        let in_flight = store.grading_in_flight().unwrap_or_default();
        return route_preset_balanced_at(
            difficulty.unwrap_or_default(),
            0,
            preset.as_deref(),
            &catalog,
            (&in_flight, crate::grading::preset_soft_cap()),
            now_ms,
        )
        .map(|decision| Placement::Routed(decision, None, None))
        .map_err(|e| format!("agent grading: {e}"));
    }
    Ok(
        match route_unflagged_with_reprobe(store, brief, "--model default", reprobe_interval_ms)? {
            CatalogRoute::Routed(d, c) => Placement::Routed(d, Some(c), None),
            CatalogRoute::Unrouted { fallback } => Placement::Model { fallback },
        },
    )
}

pub(crate) enum CatalogRoute {
    Routed(RoutingDecision, DifficultyClassification),
    Unrouted { fallback: Option<String> },
}

pub(crate) fn route_unflagged(
    store: &PostgresStore,
    text: &str,
    unrouted_as: &str,
) -> Result<CatalogRoute, String> {
    route_unflagged_with_reprobe(
        store,
        text,
        unrouted_as,
        crate::grading::reprobe_interval_ms(),
    )
}

fn route_unflagged_with_reprobe(
    store: &PostgresStore,
    text: &str,
    unrouted_as: &str,
    reprobe_interval_ms: i64,
) -> Result<CatalogRoute, String> {
    let now_ms = crate::grading::now_ms();
    let raw_catalog = store.grading_catalog().se()?;
    if raw_catalog.is_empty() {
        return Ok(CatalogRoute::Unrouted { fallback: None });
    }
    let nodes = store.nodes_v1().unwrap_or_default();
    let catalog =
        crate::grading::resource_routing::filter_catalog_by_live_nodes(raw_catalog, &nodes, now_ms);
    let classified = classify_difficulty(text);
    let Some(target) =
        spawn_core::grading::resolve_routing_difficulty(&catalog, classified.difficulty)
    else {
        let reason = if classified.difficulty == TaskDifficulty::L3 {
            format!(
                "no routable preset in the grading catalog is graded l3 (refusing to downgrade l3 to l2): \
                 assigned on {unrouted_as}, as without the catalog"
            )
        } else {
            format!(
                "no routable preset in the grading catalog is graded {} or above: \
                 assigned on {unrouted_as}, as without the catalog",
                classified
                    .difficulty
                    .max(TaskDifficulty::default())
                    .required_grade()
            )
        };
        return Ok(CatalogRoute::Unrouted {
            fallback: Some(reason),
        });
    };
    let activity = store.grading_activity().se()?;
    let in_flight = store.grading_in_flight().unwrap_or_default();
    route_with_reprobe_balanced(
        target,
        &catalog,
        &activity,
        (&in_flight, crate::grading::preset_soft_cap()),
        now_ms,
        reprobe_interval_ms,
    )
    .map(|decision| CatalogRoute::Routed(decision, classified))
    .map_err(|e| format!("agent grading: {e}"))
}

pub(crate) fn route_notes(
    subject: &str,
    decision: &RoutingDecision,
    classified: Option<&DifficultyClassification>,
) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(classified) = classified.filter(|c| c.has_signal()) {
        notes.push(format!("{subject}: classified {}", classified.rationale()));
    }
    if decision.reprobe {
        notes.push(format!(
            "{subject}: a re-probe of preset {}, which had no {} task for the re-probe interval",
            decision.preset_id, decision.difficulty
        ));
    }
    notes
}

fn accept(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let rev = revision(flags)?;
    let opt_env = |flag: &str, env: &str| {
        flags
            .get(flag)
            .or_else(|| crate::config::env_value(env))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let by = opt_env("by", "USER");
    if let Some(key_path) = opt_env("signing-key", "SPAWN_REVIEW_SIGNING_KEY_FILE") {
        let reviewer = by.ok_or("--by NAME is required when USER is unset")?;
        return accept_signed(
            store,
            task,
            rev,
            &reviewer,
            Path::new(&key_path),
            flags.get("cas-dir").as_deref(),
        );
    }
    if store.task_contract_held(task).se()?.is_some() {
        return Err(format!(
            "contracted task {task} requires --signing-key or SPAWN_REVIEW_SIGNING_KEY_FILE"
        ));
    }
    match by {
        Some(reviewer) => {
            let handoff_digest = store
                .task_signing_context(task)
                .ok()
                .flatten()
                .map(|ctx| ctx.handoff_digest.to_string());
            store
                .task_review_attributed(
                    task,
                    true,
                    "",
                    rev,
                    spawn_postgres::ReviewAttribution {
                        by: &reviewer,
                        handoff_digest: handoff_digest.as_deref(),
                        attestation_signature: None,
                    },
                )
                .se()?;
        }
        None => store.task_review(task, true, "", rev).se()?,
    }
    Ok(json!({ "task": task, "accepted": true }))
}

fn sign_review_attestation(
    ctx: &spawn_postgres::TaskSigningContext,
    task: i64,
    reviewer: &str,
    key: &spawn_node_proto::SigningKey,
    cas_dir: Option<&str>,
) -> Result<(String, String), String> {
    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, BaseRef, ResultMerge,
        ReviewAttestationStatement, Text, attestation_statement_bytes, merkle_changes_digest,
        review_attestation_statement_bytes,
    };

    if reviewer.trim().eq_ignore_ascii_case(ctx.producer.trim()) {
        return Err(format!(
            "self-review refused: reviewer {reviewer:?} matches task {task} producer {:?}",
            ctx.producer
        ));
    }
    let acceptance = &ctx.held.contract.acceptance;
    if !acceptance
        .iter()
        .any(|i| matches!(i, Acceptance::Review {}))
    {
        return Err(format!(
            "task {task} contract has no Review acceptance criterion"
        ));
    }
    let use_dual = ctx.has_mission_gate
        || acceptance
            .iter()
            .any(|i| !matches!(i, Acceptance::Review {}));
    let cas_root = crate::coord_store::cas::ContextCas::locate(cas_dir)?;
    let cas = crate::coord_store::keys::open_existing_d6_cas(&cas_root)?;
    let merkle_changes = crate::coord_store::keys::compute_d6_merkle_changes(
        &cas,
        &ctx.handoff_base_tree,
        &ctx.handoff_tree,
    )?;
    let merkle_paths: BTreeSet<_> = merkle_changes.iter().map(|c| c.path().clone()).collect();
    if merkle_paths != ctx.handoff.touched {
        return Err(format!(
            "task {task} D6 Merkle diff paths do not match sealed handoff.touched"
        ));
    }
    let handoff_str = ctx.handoff_digest.to_string();
    let pre_sig = json!({
        "type": "task.reviewed", "id": task, "accepted": true, "note": "",
        "revision": ctx.revisions, "by": reviewer, "handoff_digest": handoff_str,
    });
    let evidence_digest = spawn_postgres::evidence_record_digest("task.reviewed", &pre_sig).se()?;
    let producer = Text::new(&ctx.producer)
        .map_err(|e| format!("producer identity {:?}: {e}", ctx.producer))?;
    let reviewer_text =
        Text::new(reviewer).map_err(|e| format!("reviewer identity {reviewer:?}: {e}"))?;
    let handoff_ref = BaseRef {
        commit: ctx.handoff.commit.clone(),
        snapshot: ctx.handoff_snapshot,
    };
    let msg = if use_dual {
        review_attestation_statement_bytes(&ReviewAttestationStatement {
            contract: ctx.held.digest,
            handoff: ctx.handoff_digest,
            producer,
            handoff_ref,
            acceptance: acceptance.clone(),
            reviewer: reviewer_text,
            evidence_digest,
        })
    } else {
        let result_merge = if ctx.handoff_base == ctx.held.contract.base {
            ResultMerge::Direct {}
        } else {
            ResultMerge::Rebased {
                judged_base: ctx.handoff_base.clone(),
            }
        };
        attestation_statement_bytes(&AttestationStatement {
            contract: ctx.held.digest,
            handoff: ctx.handoff_digest,
            producer,
            result: handoff_ref,
            result_merge,
            acceptance: acceptance.clone(),
            merkle_changes_digest: merkle_changes_digest(&merkle_changes),
            signer: reviewer_text,
            kind: AttestationKind::Review { evidence_digest },
        })
    }
    .se()?;
    Ok((handoff_str, key.sign_b64u(&msg)))
}

fn accept_signed(
    store: &PostgresStore,
    task: i64,
    rev: Option<i32>,
    reviewer: &str,
    key_path: &Path,
    cas_dir: Option<&str>,
) -> Result<Value, String> {
    if reviewer.trim().is_empty() {
        return Err("reviewer identity cannot be empty".to_string());
    }
    let key = crate::coord_store::keys::load_signing_key(key_path)?;
    let ctx = store
        .task_signing_context(task)
        .se()?
        .ok_or_else(|| format!("task {task} has no contract or sealed handoff to sign"))?;
    if rev.is_some_and(|given| given != ctx.revisions) {
        return Err(format!(
            "task {task} is at revision {}, not {}: read its report again",
            ctx.revisions,
            rev.unwrap_or_default()
        ));
    }
    let (handoff_str, sig) = sign_review_attestation(&ctx, task, reviewer, &key, cas_dir)?;
    store
        .task_review_attributed(
            task,
            true,
            "",
            Some(ctx.revisions),
            spawn_postgres::ReviewAttribution {
                by: reviewer,
                handoff_digest: Some(&handoff_str),
                attestation_signature: Some(&sig),
            },
        )
        .se()?;
    Ok(json!({ "task": task, "accepted": true, "by": reviewer }))
}

pub(crate) fn reject(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let note = text(flags, "note")?;
    let rev = revision(flags)?;
    let reroute = quality_reroute(store, task, &["reported"])?;
    if let Some(ReworkReroute {
        route: Ok(decision),
        revision: next,
        model,
    }) = &reroute
    {
        let rerouted = store
            .task_reject_rerouted(
                task,
                &note,
                rev,
                &decision.preset_id,
                *next,
                decision.routed_difficulty,
            )
            .se()?;
        let mut answer = json!({ "task": task, "sent_back": true, "rerouted": rerouted });
        if decision.model_profile.as_str() == model {
            eprintln!(
                "spawn: agent grading: task {task} rerouted to preset {} on the same model \
                 profile ({model}): its worker runs as before",
                decision.preset_id
            );
            answer["same_model_profile"] = json!(true);
        }
        return Ok(answer);
    }
    store.task_review(task, false, &note, rev).se()?;
    let mut answer = json!({ "task": task, "sent_back": true });
    if let Some(ReworkReroute {
        route: Err(error), ..
    }) = reroute
    {
        answer["reroute_error"] = json!(error.to_string());
    }
    Ok(answer)
}

pub(crate) struct ReworkReroute {
    pub(crate) route: Result<RoutingDecision, RoutingError>,
    pub(crate) revision: i32,
    pub(crate) model: String,
}

pub(crate) fn quality_reroute(
    store: &PostgresStore,
    task: i64,
    states: &[&str],
) -> Result<Option<ReworkReroute>, String> {
    let Some(routed) = store.routed_task(task).se()? else {
        return Ok(None);
    };
    let Some(current) = routed.preset_id.as_deref() else {
        return Ok(None);
    };
    if !states.contains(&routed.state.as_str()) {
        return Ok(None);
    }
    let rejections = u32::try_from(routed.quality_rejections.saturating_add(1)).unwrap_or(1);
    let catalog = store.grading_catalog().se()?;
    let now_ms = crate::grading::now_ms();
    if preset_holds(current, routed.difficulty, rejections, &catalog, now_ms) {
        return Ok(None);
    }
    Ok(Some(ReworkReroute {
        route: route_preset_at(routed.difficulty, rejections, None, &catalog, now_ms),
        revision: routed.revisions.saturating_add(1),
        model: routed.model,
    }))
}

pub(crate) fn continuation_route(
    store: &PostgresStore,
    task: i64,
) -> Result<Option<Result<RoutingDecision, RoutingError>>, String> {
    let Some(routed) = store.routed_task(task).se()? else {
        return Ok(None);
    };
    let Some(current) = routed.preset_id.as_deref() else {
        return Ok(None);
    };
    let rejections = u32::try_from(routed.quality_rejections).unwrap_or(0);
    let catalog = store.grading_catalog().se()?;
    let now_ms = crate::grading::now_ms();
    Ok(Some(
        route_preset_at(
            routed.difficulty,
            rejections,
            Some(current),
            &catalog,
            now_ms,
        )
        .or_else(|_| route_preset_at(routed.difficulty, rejections, None, &catalog, now_ms)),
    ))
}

fn preset_holds(
    current: &str,
    difficulty: TaskDifficulty,
    quality_rejections: u32,
    catalog: &[GradedPreset],
    now_ms: i64,
) -> bool {
    let required = difficulty.for_rework(quality_rejections).required_grade();
    catalog.iter().any(|p| {
        p.preset_id == current
            && !p.is_cooling_at(now_ms)
            && p.routing_grade().is_some_and(|g| g >= required)
    })
}

fn split_with(
    rest: &[String],
    switches_for: impl FnOnce(&str) -> &'static [&'static str],
) -> Result<(&str, Flags), String> {
    let Some((verb, rest)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    let switches = switches_for(verb.as_str());
    Ok((verb.as_str(), Flags::parse_with_switches(rest, switches)?))
}

fn split_mission(rest: &[String]) -> Result<(&str, Flags), String> {
    const CLEARING_SWITCHES: [&str; 11] = [
        "no-gate",
        "no-budget",
        "no-minutes",
        "no-tool-calls",
        "no-daily-usd",
        "no-objectives",
        "no-workers",
        "no-features",
        "no-model",
        "no-placement",
        "no-node-labels",
    ];
    split_with(rest, |verb| match verb {
        "configure" => &CLEARING_SWITCHES,
        "push" => &["gated", "urgent"],
        "list" => &["json", "table"],
        "episodes" => &["strict", "verify-parity", "json"],
        "show" => &["json"],
        _ => &[],
    })
}

fn task_remote_cmd(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse(rest)?;
    let lookup = crate::config::env_value;
    let remote = crate::agent_jobs::Remote::parse(&flags, &lookup)?;
    let root = crate::config::workspace_root(&flags)
        .map(PathBuf::from)
        .ok_or("--root or SPAWN_WORKSPACE_ROOT is required: the mirrors are under it")?;
    let store = open_store()?;
    print(&crate::agent_jobs::dispatch(
        &store,
        &root,
        &remote,
        &lookup,
        crate::agent_jobs::DispatchMode::Manual,
    )?);
    Ok(0)
}

fn absolute_directory(name: &str, text: &str) -> Result<String, String> {
    let path = std::path::absolute(text).map_err(|e| format!("--{name}: {e}"))?;
    if !path.is_dir() {
        return Err(format!("--{name} {} is not a directory", path.display()));
    }
    Ok(path.display().to_string())
}

fn directory(flags: &Flags, name: &str) -> Result<Option<String>, String> {
    flags
        .get(name)
        .map(|text| absolute_directory(name, &text))
        .transpose()
}

fn backlog_flag(flags: &Flags) -> Result<Option<String>, String> {
    let Some(text) = flags.get("backlog") else {
        return Ok(None);
    };
    if Path::new(&text).is_absolute() {
        return absolute_directory("backlog", &text).map(Some);
    }
    crate::objectives::mirror_directory(&text).map(Some)
}

fn parse_setting_i64(flags: &Flags, name: &str, show_bad: bool) -> Result<Option<i64>, String> {
    flags
        .get(name)
        .map(|text| {
            text.parse().map_err(|_| {
                if show_bad {
                    format!("--{name} must be a number, not {text}")
                } else {
                    format!("--{name} must be a number")
                }
            })
        })
        .transpose()
}

#[derive(Debug)]
struct Settings {
    gate: Option<String>,
    accept: String,
    budget: Option<Value>,
    objectives: Option<Value>,
    node_labels: Vec<String>,
    given: bool,
}

impl Settings {
    fn from(flags: &Flags) -> Result<Self, String> {
        let mut budget = serde_json::Map::new();
        for (flag, key) in [("minutes", "minutes"), ("tool-calls", "tool_calls")] {
            if let Some(val) = parse_setting_i64(flags, flag, false)? {
                budget.insert(key.to_string(), json!(val));
            }
        }
        if let Some(usd) = dollars(flags)? {
            budget.insert("daily_usd".to_string(), json!(usd));
        }
        let workers = parse_setting_i64(flags, "workers", false)?;
        let features = features_file(flags, "features", 0)?;
        let model = parse_model_opt(flags)?;
        let placement = placement_flag(flags)?;
        let gate = directory(flags, "gate")?;
        let objectives = match (backlog_flag(flags)?, flags.get("resident")) {
            (Some(backlog), Some(resident)) => {
                if gate.is_none() {
                    return Err(format!(
                        "add with --backlog, --resident, --workers, --features or --model needs \
                         --gate: an objective lands only through a gate\n{USAGE}"
                    ));
                }
                let mut obj = json!({"backlog": backlog, "resident": resident});
                if let Some(w) = workers {
                    obj["workers"] = json!(w);
                }
                if let Some(f) = features {
                    obj["features"] = json!(f);
                }
                if let Some(m) = model {
                    obj["model"] = json!(m.as_str());
                }
                if let Some(p) = placement {
                    obj["placement"] = json!(p);
                }
                Some(obj)
            }
            (None, None)
                if workers.is_none()
                    && features.is_none()
                    && model.is_none()
                    && placement.is_none() =>
            {
                None
            }
            (None, None) => {
                return Err(format!(
                    "--workers, --features, --model and --placement go with --backlog and \
                     --resident\n{USAGE}"
                ));
            }
            _ => return Err(format!("--backlog and --resident go together\n{USAGE}")),
        };
        let given = SETTING_FLAGS
            .iter()
            .any(|(name, _, _)| flags.get(name).is_some());
        Ok(Self {
            gate,
            accept: flags.get("accept").unwrap_or_else(|| "review".to_string()),
            budget: (!budget.is_empty()).then_some(Value::Object(budget)),
            objectives,
            node_labels: node_labels(flags)?.unwrap_or_default(),
            given,
        })
    }
}

fn node_labels(flags: &Flags) -> Result<Option<Vec<String>>, String> {
    let Some(text) = flags.get("node-labels") else {
        return Ok(None);
    };
    let mut labels = BTreeSet::new();
    for label in text.split(',').map(str::trim) {
        let valid = !label.is_empty()
            && label.len() <= 64
            && label.bytes().enumerate().all(|(at, b)| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || (at > 0 && matches!(b, b'.' | b'_' | b':' | b'-'))
            });
        if !valid {
            return Err(format!(
                "--node-labels: {label:?} is not a node label \
                 (^[a-z0-9][a-z0-9._:-]{{0,63}}$)\n{USAGE}"
            ));
        }
        labels.insert(label.to_string());
    }
    if labels.len() > 16 {
        return Err(format!(
            "--node-labels: at most 16 labels, not {}\n{USAGE}",
            labels.len()
        ));
    }
    Ok(Some(labels.into_iter().collect()))
}

fn dollars(flags: &Flags) -> Result<Option<f64>, String> {
    let Some(text) = flags.get("daily-usd") else {
        return Ok(None);
    };
    let decimal = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && text.bytes().filter(|b| *b == b'.').count() <= 1
        && text.bytes().any(|b| b.is_ascii_digit());
    match text.parse::<f64>() {
        Ok(usd) if decimal && usd.is_finite() && usd > 0.0 => Ok(Some(usd)),
        _ => Err(format!(
            "--daily-usd must be an amount of US dollars above zero, not {text}"
        )),
    }
}

fn placement_flag(flags: &Flags) -> Result<Option<String>, String> {
    match flags.get("placement") {
        Some(text) if text != "local" && text != "remote" => Err(format!(
            "--placement is local or remote, not {text}\n{USAGE}"
        )),
        given => Ok(given),
    }
}

fn features_file(flags: &Flags, name: &str, mission_id: i64) -> Result<Option<String>, String> {
    let Some(text) = flags.get(name) else {
        return Ok(None);
    };
    let path = std::path::absolute(&text).map_err(|e| format!("--{name}: {e}"))?;
    if !path.is_file() {
        return Err(format!("--{name} {} is not a file", path.display()));
    }
    crate::serve::feature_map::validate_file(&path, mission_id)
        .map_err(|e| format!("--{name} {}: {e}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

fn change(flags: &Flags) -> Result<Value, String> {
    if let Some(unknown) = flags
        .names()
        .find(|n| *n != "id" && !SETTING_FLAGS.iter().any(|(f, _, _)| f == n))
    {
        return Err(format!(
            "spawn mission configure has no --{unknown}\n{USAGE}"
        ));
    }
    let mut change = serde_json::Map::new();
    let mut part = |setting: &str, key: Option<&str>, value: Value| match key {
        None => {
            change.insert(setting.to_string(), value);
        }
        Some(key) => {
            if let Some(map) = change
                .entry(setting.to_string())
                .or_insert_with(|| json!({}))
                .as_object_mut()
            {
                map.insert(key.to_string(), value);
            }
        }
    };
    let mission = flags.get("id").and_then(|s| s.parse().ok()).unwrap_or(0);
    let entries: [(&str, Option<&str>, Option<Value>); 12] = [
        ("gate", None, directory(flags, "gate")?.map(|v| json!(v))),
        ("accept", None, flags.get("accept").map(|v| json!(v))),
        (
            "budget",
            Some("minutes"),
            parse_setting_i64(flags, "minutes", true)?.map(|v| json!(v)),
        ),
        (
            "budget",
            Some("tool_calls"),
            parse_setting_i64(flags, "tool-calls", true)?.map(|v| json!(v)),
        ),
        (
            "budget",
            Some("daily_usd"),
            dollars(flags)?.map(|v| json!(v)),
        ),
        (
            "objectives",
            Some("backlog"),
            backlog_flag(flags)?.map(|v| json!(v)),
        ),
        (
            "objectives",
            Some("resident"),
            flags.get("resident").map(|v| json!(v)),
        ),
        (
            "objectives",
            Some("workers"),
            parse_setting_i64(flags, "workers", true)?.map(|v| json!(v)),
        ),
        (
            "objectives",
            Some("features"),
            features_file(flags, "features", mission)?.map(|v| json!(v)),
        ),
        (
            "objectives",
            Some("model"),
            parse_model_opt(flags)?.map(|v| json!(v.as_str())),
        ),
        (
            "objectives",
            Some("placement"),
            placement_flag(flags)?.map(|v| json!(v)),
        ),
        ("node_labels", None, node_labels(flags)?.map(|v| json!(v))),
    ];
    for (setting, key, val) in entries {
        if let Some(v) = val {
            part(setting, key, v);
        }
    }
    for (switch, setting, key) in CLEARING {
        if !flags.switch(switch) {
            continue;
        }
        if let Some((flag, _, _)) = SETTING_FLAGS.iter().find(|(flag, s, k)| {
            flags.get(flag).is_some() && *s == setting && (key.is_none() || *k == key)
        }) {
            return Err(format!(
                "--{switch} and --{flag} set the same setting: give one\n{USAGE}"
            ));
        }
        part(setting, key, Value::Null);
    }
    Ok(Value::Object(change))
}

fn list_objectives(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let only = flags
        .get("mission")
        .map(|t| {
            t.parse::<i64>()
                .map_err(|_| "--mission takes a mission id".to_string())
        })
        .transpose()?;
    let rows: Vec<Value> = crate::serve::objective_missions(store)?
        .into_iter()
        .filter(|m| only.is_none_or(|id| m["id"].as_i64() == Some(id)))
        .map(|m| {
            let rows = m["objectives"].as_array().cloned().unwrap_or_default();
            let pick = |status: &str| -> Vec<Value> {
                rows.iter()
                    .filter(|r| r["status"] == status)
                    .map(|r| json!({"id": r["id"], "title": r["title"]}))
                    .collect()
            };
            let count = |status: &str| rows.iter().filter(|r| r["status"] == status).count();
            json!({
                "mission": m["id"],
                "backlog": m["backlog"],
                "backlog_error": m["backlog_error"],
                "owner_judged": pick("owner"),
                "open": pick("open"),
                "solved": count("solved"),
                "met": count("met"),
                "next_objective": m["next_objective"],
            })
        })
        .collect();
    Ok(json!(rows))
}

fn format_mission_board_table(board: &Value) -> String {
    let missions = board["missions"].as_array().map_or(&[][..], Vec::as_slice);
    if missions.is_empty() {
        return "(no missions)".to_string();
    }
    let mut lines = Vec::new();
    for (idx, mission) in missions.iter().enumerate() {
        if idx > 0 {
            lines.push(String::new());
        }
        let mission_id = mission["id"]
            .as_i64()
            .map_or_else(|| "?".to_string(), |id| id.to_string());
        let state = mission["state"].as_str().unwrap_or("-");
        let summary = mission["text"]
            .as_str()
            .and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or("(untitled)");
        lines.push(format!("Mission #{mission_id} [{state}] {summary}"));
        let tasks = mission["tasks"].as_array().map_or(&[][..], Vec::as_slice);
        if tasks.is_empty() {
            lines.push("  (no tasks)".to_string());
            continue;
        }
        lines.push(format!(
            "  {:<6} {:<10} {:<7} {:<4} {:<18} {:<24} {}",
            "TASK", "STATE", "MODEL", "DIFF", "TIER", "PRESET", "REWORK / AGENT"
        ));
        for task in tasks {
            let task_id = task["id"]
                .as_i64()
                .map_or_else(|| "T?".to_string(), |id| format!("T{id}"));
            let s = |k: &str| task[k].as_str().unwrap_or("-");
            let model = task["served_model"]
                .as_str()
                .or_else(|| task["model"].as_str())
                .unwrap_or("-");
            let rework = task["rework_step_up"].as_object().map(|step| {
                let g = |k: &str| step.get(k).and_then(Value::as_str).unwrap_or("-");
                let rej = step
                    .get("quality_rejections")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                format!(
                    "step-up {}->{}, {rej} rej, {}->{}",
                    g("from_difficulty"),
                    g("routed_difficulty"),
                    g("first_preset_id"),
                    g("preset_id")
                )
            });
            let detail = match (rework, task["agent_id"].as_str()) {
                (Some(rw), Some(a)) if !a.is_empty() => format!("{rw} ({a})"),
                (Some(rw), _) => rw,
                (None, Some(a)) if !a.is_empty() => a.to_string(),
                _ => "-".to_string(),
            };
            lines.push(format!(
                "  {task_id:<6} {:<10} {model:<7} {:<4} {:<18} {:<24} {detail}",
                s("state"),
                s("difficulty"),
                s("tier_role"),
                s("preset_id")
            ));
        }
    }
    lines.join("\n")
}

pub(crate) fn mission(rest: &[String]) -> Result<i32, String> {
    let (verb, flags) = split_mission(rest)?;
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
    let read = |name: &str| -> Result<String, String> {
        let recorded = text(flags, name)?;
        crate::commit_now::commit_now(store, Path::new(&source), &recorded)
            .se()?
            .id_or_why(&format!("--{name}"), &recorded)
    };
    let (from, to) = (read("from")?, read("to")?);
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
    let wait = flags
        .get("wait")
        .map(|text| {
            text.parse::<u64>()
                .map_err(|_| format!("--wait must be a number of seconds, not {text}"))
        })
        .transpose()?;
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
    let (commit, reference) = put_in_source(&source, &repo, &wanted)?;
    let request = store
        .source_push_request(&source, &commit, &reference, &how)
        .se()?;
    let mut answer = json!({ "request": request, "source": source, "commit": commit });
    let Some(seconds) = wait else {
        print(&answer);
        return Ok(0);
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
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

fn put_in_source(source: &str, repo: &str, wanted: &str) -> Result<(String, String), String> {
    use crate::integrate::owner::owner_ref;

    if let Some(commit) = rev_parse_commit_at(&["-C", repo], wanted).ok().flatten() {
        let reference = owner_ref(&commit);
        let pushed = crate::sources::controller_git()
            .args([
                "-C",
                repo,
                "push",
                "--quiet",
                "--",
                source,
                &format!("{commit}:{reference}"),
            ])
            .output()
            .map_err(|e| format!("run git push: {e}"))?;
        if !pushed.status.success() {
            return Err(format!(
                "git push of {commit} to {source} ({reference}): {}",
                String::from_utf8_lossy(&pushed.stderr).trim()
            ));
        }
        return Ok((commit, reference));
    }
    let Some(commit) = rev_parse_commit_at(&["--git-dir", source], wanted)
        .ok()
        .flatten()
    else {
        return Err(format!(
            "{wanted} is not a commit in {repo} nor in the source {source}"
        ));
    };
    let reference = owner_ref(&commit);
    crate::sources::git(&["--git-dir", source, "update-ref", &reference, &commit]).se()?;
    Ok((commit, reference))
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
    let answer = store
        .task_restart(task, flags.get("reason").as_deref())
        .se()?;
    if answer
        .get("redispatch")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let root = crate::config::workspace_root(flags)
            .map(PathBuf::from)
            .ok_or_else(|| {
                "--root or SPAWN_WORKSPACE_ROOT is required to re-dispatch the dead remote task"
                    .to_string()
            })?;
        crate::agent_jobs::redispatch_dead_restart(store, &root, &answer, &crate::config::env_value)
    } else {
        Ok(answer)
    }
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
    if let Some((verb, tail)) = rest.split_first() {
        match verb.as_str() {
            "commits" => return task_commits_cmd(tail),
            "diff" => return task_diff_cmd(tail),
            "land" => return task_land_cmd(tail),
            "contract" => return crate::coord_cli::task_contract_command(tail),
            "split" => return crate::coord_cli::task_split_command(tail),
            "remote" => return task_remote_cmd(tail),
            _ => {}
        }
    }
    let (verb, flags) = split_with(rest, |v| {
        if v == "assign" {
            &["again", "pin"]
        } else {
            &[]
        }
    })?;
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
        StoreError::Backend(t) | StoreError::Rejected(t) => t.trim_end(),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LandMode {
    FfOnly,
    Squash,
}

impl LandMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FfOnly => "ff-only",
            Self::Squash => "squash",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TaskCommitsArgs {
    task_id: i64,
    json: bool,
    root: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct TaskDiffArgs {
    task_id: i64,
    stat: bool,
    root: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct TaskLandArgs {
    task_id: i64,
    mode: LandMode,
    dry_run: bool,
    json: bool,
    root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewCommit {
    sha: String,
    short_sha: String,
    author_name: String,
    author_email: String,
    authored_at: String,
    subject: String,
    is_checkpoint: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum TaskRepo {
    LocalGit { git_dir: PathBuf, bare: bool },
    D6Ledger { project: String },
}

impl TaskRepo {
    fn local_git_dir(&self) -> Option<&Path> {
        match self {
            Self::LocalGit { git_dir, .. } => Some(git_dir.as_path()),
            Self::D6Ledger { .. } => None,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::LocalGit { git_dir, .. } => format!("local repository {}", git_dir.display()),
            Self::D6Ledger { project } => format!("D6 ledger project {project:?}"),
        }
    }
}

struct TaskRepoContext {
    task_id: i64,
    mission_id: i64,
    agent_id: String,
    brief: String,
    candidate: Option<String>,
    repo: TaskRepo,
    root: Option<PathBuf>,
    source: Option<String>,
}

impl TaskRepoContext {
    fn is_landable(&self) -> bool {
        let allowed_source = self
            .source
            .as_deref()
            .is_none_or(|p| p.starts_with('/') && !p.contains("://"));
        match &self.repo {
            TaskRepo::LocalGit { bare, .. } => *bare && allowed_source,
            TaskRepo::D6Ledger { .. } => allowed_source,
        }
    }
}

pub(crate) struct TempDirGuard {
    pub(crate) path: PathBuf,
}

impl TempDirGuard {
    pub(crate) fn create(prefix: &str) -> Result<Self, String> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("create temporary directory {}: {e}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn parse_positive_task_id(raw: &str, flag_hint: &str) -> Result<i64, String> {
    raw.parse::<i64>()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("{flag_hint} must be a positive number, not {raw}"))
}

fn parse_task_review_common(
    rest: &[String],
    synopsis: &str,
    allowed_switches: &[&str],
) -> Result<(i64, Option<String>, BTreeSet<String>), String> {
    let (mut positional_id, mut flag_id, mut root, mut switches) =
        (None, None, None, BTreeSet::new());
    let mut iter = rest.iter();
    while let Some(word) = iter.next() {
        match word.as_str() {
            flag @ ("--id" | "--root") => {
                let Some(value) = iter.next() else {
                    return Err(format!("{flag} needs a value\n{synopsis}"));
                };
                if value.starts_with("--") {
                    return Err(format!("{flag} needs a value, found {value}\n{synopsis}"));
                }
                if flag == "--id" {
                    flag_id = Some(parse_positive_task_id(value, "--id")?);
                } else {
                    root = Some(value.clone());
                }
            }
            word if word.starts_with("--") => {
                let name = &word[2..];
                if allowed_switches.contains(&name) {
                    switches.insert(name.to_string());
                } else {
                    return Err(format!("unknown flag {word}\n{synopsis}"));
                }
            }
            word if word.starts_with('-') => {
                return Err(format!("unknown flag {word}\n{synopsis}"));
            }
            positional => {
                if positional_id.is_some() {
                    return Err(format!(
                        "unexpected positional argument {positional}\n{synopsis}"
                    ));
                }
                positional_id = Some(parse_positive_task_id(positional, "<id>")?);
            }
        }
    }
    let task_id = match (positional_id, flag_id) {
        (Some(_), Some(_)) => {
            return Err(format!("give <id> once (positional or --id)\n{synopsis}"));
        }
        (Some(v), None) | (None, Some(v)) => v,
        (None, None) => return Err(format!("task <id> is required\n{synopsis}")),
    };
    Ok((task_id, root, switches))
}

fn parse_task_commits_args(rest: &[String]) -> Result<TaskCommitsArgs, String> {
    let (task_id, root, switches) =
        parse_task_review_common(rest, "usage: spawn task commits <id> [--json]", &["json"])?;
    Ok(TaskCommitsArgs {
        task_id,
        json: switches.contains("json"),
        root,
    })
}

fn parse_task_diff_args(rest: &[String]) -> Result<TaskDiffArgs, String> {
    let (task_id, root, switches) =
        parse_task_review_common(rest, "usage: spawn task diff <id> [--stat]", &["stat"])?;
    Ok(TaskDiffArgs {
        task_id,
        stat: switches.contains("stat"),
        root,
    })
}

fn parse_task_land_args(rest: &[String]) -> Result<TaskLandArgs, String> {
    let synopsis = "usage: spawn task land <id> [--ff-only | --squash] [--dry-run] [--json]";
    let (task_id, root, switches) =
        parse_task_review_common(rest, synopsis, &["ff-only", "squash", "dry-run", "json"])?;
    let (ff_only, squash) = (switches.contains("ff-only"), switches.contains("squash"));
    if ff_only && squash {
        return Err(format!(
            "use either --ff-only or --squash, not both\n{synopsis}"
        ));
    }
    Ok(TaskLandArgs {
        task_id,
        mode: if squash {
            LandMode::Squash
        } else {
            LandMode::FfOnly
        },
        dry_run: switches.contains("dry-run"),
        json: switches.contains("json"),
        root,
    })
}

fn run_git_cmd(
    dir_flag: &str,
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    context: &str,
    in_dir_err: bool,
) -> Result<String, String> {
    let mut cmd = crate::sources::controller_git();
    cmd.arg(dir_flag).arg(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().ctx(format_args!("run git {context}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(if in_dir_err {
            format!("git {context} in {}: {}", dir.display(), stderr.trim())
        } else {
            format!("git {context}: {}", stderr.trim())
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_git_raw(git_dir: &Path, args: &[&str], context: &str) -> Result<String, String> {
    run_git_cmd("--git-dir", git_dir, args, &[], context, true)
}

fn run_work_git(
    work_dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    context: &str,
) -> Result<String, String> {
    Ok(run_git_cmd("-C", work_dir, args, envs, context, false)?
        .trim()
        .to_string())
}

fn verify_bare_repo(path: &Path) -> Result<bool, String> {
    Ok(run_git_raw(
        path,
        &["rev-parse", "--is-bare-repository"],
        "rev-parse --is-bare-repository",
    )?
    .trim()
        == "true")
}

fn try_d6_ledger(store: &PostgresStore, candidates: &[String]) -> Result<Option<TaskRepo>, String> {
    Ok(load_d6_project_refs(store, candidates)?.map(|(project, _)| TaskRepo::D6Ledger { project }))
}

fn load_task_repo(
    store: &PostgresStore,
    task_id: i64,
    root_override: Option<&str>,
) -> Result<TaskRepoContext, String> {
    let task = store
        .objective_task(task_id)
        .se()?
        .ok_or_else(|| format!("task #{task_id} not found"))?;
    let mission_id = task["mission_id"]
        .as_i64()
        .ok_or_else(|| format!("task #{task_id} has no mission_id"))?;
    let mission = store
        .mission_by_id(mission_id)
        .se()?
        .ok_or_else(|| format!("mission #{mission_id} for task #{task_id} not found"))?;
    let source = mission["sources"]
        .as_array()
        .and_then(|s| s.first())
        .and_then(Value::as_str);
    let resolved_root = root_override
        .map(PathBuf::from)
        .or_else(|| crate::config::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from));
    let repo = match source {
        Some(path) if path.starts_with('/') && !path.contains("://") => {
            let probe = Path::new(path);
            let local = if probe.exists() {
                let git_dir = if probe.join("HEAD").is_file() && probe.join("objects").is_dir() {
                    probe.to_path_buf()
                } else if probe.join(".git").exists() {
                    probe.join(".git")
                } else {
                    probe.to_path_buf()
                };
                verify_bare_repo(&git_dir).map(|bare| TaskRepo::LocalGit { git_dir, bare })
            } else {
                Err(format!(
                    "mission repository {} does not exist",
                    probe.display()
                ))
            };
            match local {
                Ok(repo) => repo,
                Err(local_err) => {
                    let candidates =
                        d6_project_candidates(Some(path), Some(probe), resolved_root.as_deref());
                    try_d6_ledger(store, &candidates)?.ok_or(local_err)?
                }
            }
        }
        other_source => {
            if let Some(root_path) = resolved_root.as_deref() {
                let mirror = crate::sources::mirror_path(root_path, other_source).se()?;
                if mirror.exists() {
                    TaskRepo::LocalGit {
                        bare: verify_bare_repo(&mirror)?,
                        git_dir: mirror,
                    }
                } else {
                    let candidates =
                        d6_project_candidates(other_source, Some(&mirror), Some(root_path));
                    try_d6_ledger(store, &candidates)?.ok_or_else(|| {
                        format!(
                            "mission bare repository {} does not exist",
                            mirror.display()
                        )
                    })?
                }
            } else {
                let candidates = d6_project_candidates(other_source, None, None);
                if !candidates.is_empty()
                    && let Some(repo) = try_d6_ledger(store, &candidates)?
                {
                    repo
                } else {
                    return Err(format!(
                        "mission #{mission_id} has no local source directory; pass --root <dir> or set SPAWN_WORKSPACE_ROOT"
                    ));
                }
            }
        }
    };
    Ok(TaskRepoContext {
        task_id,
        mission_id,
        agent_id: task["agent_id"].as_str().unwrap_or_default().to_string(),
        brief: task["brief"].as_str().unwrap_or_default().to_string(),
        candidate: task["candidate"].as_str().map(str::to_string),
        repo,
        root: resolved_root,
        source: source.map(str::to_string),
    })
}

#[derive(Debug, Clone)]
struct ResolvedTaskRefs {
    base_sha: String,
    resolved_ref: String,
    head_sha: String,
    d6_project: Option<String>,
    base_snapshot: Option<spawn_cas::Digest>,
    head_snapshot: Option<spawn_cas::Digest>,
}

fn resolve_snapshot_target(
    store: &PostgresStore,
    row: &spawn_postgres::RefRow,
) -> Result<(String, spawn_cas::Digest), String> {
    let snapshot = store
        .get_snapshot(&row.snapshot)
        .map_err(|e| format!("read D6 snapshot {}: {e}", row.snapshot))?
        .ok_or_else(|| {
            format!(
                "D6 ref '{}' points to missing snapshot {}",
                row.name, row.snapshot
            )
        })?;
    if !is_commit(&snapshot.git_oid) {
        return Err(format!(
            "D6 snapshot {} has invalid git_oid {:?}",
            snapshot.id, snapshot.git_oid
        ));
    }
    let digest = spawn_cas::Digest::parse(&row.snapshot)
        .map_err(|e| format!("invalid D6 snapshot digest {}: {e}", row.snapshot))?;
    Ok((snapshot.git_oid, digest))
}

fn resolve_main_from_d6_ledger(
    store: &PostgresStore,
    project: &str,
    rows: &[spawn_postgres::RefRow],
) -> Result<(String, spawn_cas::Digest), String> {
    let main_row = rows
        .iter()
        .find(|row| {
            matches!(row.kind, spawn_postgres::RefKind::Main)
                || row.name == "main"
                || row.name == "refs/heads/main"
        })
        .ok_or_else(|| format!("main ref not found in D6 ledger for project {project}"))?;
    resolve_snapshot_target(store, main_row)
}

fn resolve_preserved_ref_from_d6_ledger(
    store: &PostgresStore,
    rows: &[spawn_postgres::RefRow],
    task_id: i64,
    agent_id: &str,
) -> Result<Option<(String, String, spawn_cas::Digest)>, String> {
    let find_alias = |aliases: &[&str]| {
        aliases.iter().find_map(|alias| {
            rows.iter()
                .find(|r| !matches!(r.kind, spawn_postgres::RefKind::Wip) && r.name == *alias)
        })
    };
    for display_ref in spawn_host::workspace_rules::candidate_task_refs(task_id, agent_id) {
        let row = if let Some(branch_name) =
            display_ref.strip_prefix(spawn_host::workspace_rules::SPAWN_BRANCH_REF_PREFIX)
        {
            let short_branch = format!("spawn/{branch_name}");
            find_alias(&[display_ref.as_str(), short_branch.as_str(), branch_name])
        } else {
            let short_ref = display_ref.strip_prefix("refs/").unwrap_or(&display_ref);
            find_alias(&[display_ref.as_str(), short_ref])
        };
        if let Some(row) = row {
            let (git_oid, digest) = resolve_snapshot_target(store, row)?;
            return Ok(Some((display_ref, git_oid, digest)));
        }
    }
    Ok(None)
}

fn lookup_snapshot_digest_by_oid(
    store: &PostgresStore,
    git_oid: &str,
) -> Result<Option<spawn_cas::Digest>, String> {
    let Some(row) = store
        .get_snapshot_by_oid(git_oid)
        .map_err(|e| format!("lookup D6 snapshot for commit {git_oid}: {e}"))?
    else {
        return Ok(None);
    };
    spawn_cas::Digest::parse(&row.id)
        .map(Some)
        .map_err(|e| format!("invalid D6 snapshot digest {}: {e}", row.id))
}

fn require_snapshot_digest(
    store: &PostgresStore,
    cached: Option<&spawn_cas::Digest>,
    sha: &str,
    missing_msg: impl FnOnce() -> String,
) -> Result<spawn_cas::Digest, String> {
    match cached {
        Some(d) => Ok(d.clone()),
        None => lookup_snapshot_digest_by_oid(store, sha)?.ok_or_else(missing_msg),
    }
}

fn resolve_task_refs(
    store: &PostgresStore,
    ctx: &TaskRepoContext,
) -> Result<ResolvedTaskRefs, String> {
    let d6_refs = match &ctx.repo {
        TaskRepo::D6Ledger { project } => {
            let rows = store
                .list_refs(Some(project))
                .map_err(|e| format!("list D6 refs for {project}: {e}"))?;
            (!rows.is_empty()).then(|| (project.clone(), rows))
        }
        TaskRepo::LocalGit { git_dir, .. } => {
            let candidates =
                d6_project_candidates(ctx.source.as_deref(), Some(git_dir), ctx.root.as_deref());
            load_d6_project_refs(store, &candidates)?
        }
    };
    let local_git_dir = ctx.repo.local_git_dir();
    if d6_refs.is_none() && local_git_dir.is_none() {
        return Err(format!(
            "no D6 ledger refs or local repository found for task #{}",
            ctx.task_id
        ));
    }
    let d6_project = d6_refs
        .as_ref()
        .map(|(p, _)| p.clone())
        .or_else(|| match &ctx.repo {
            TaskRepo::D6Ledger { project } => Some(project.clone()),
            TaskRepo::LocalGit { .. } => None,
        });
    let resolve_main_local = |dir: &Path| {
        rev_parse_commit(dir, "refs/heads/main")?.ok_or_else(|| {
            format!(
                "refs/heads/main not found in mission repository {}",
                dir.display()
            )
        })
    };
    let (base_sha, base_snapshot) = match (&d6_refs, local_git_dir) {
        (Some((project, rows)), None) => {
            let (oid, d) = resolve_main_from_d6_ledger(store, project, rows)?;
            (oid, Some(d))
        }
        (Some((project, rows)), Some(dir)) => {
            match resolve_main_from_d6_ledger(store, project, rows) {
                Ok((oid, d)) => (oid, Some(d)),
                Err(_) => (resolve_main_local(dir)?, None),
            }
        }
        (None, Some(dir)) => (resolve_main_local(dir)?, None),
        (None, None) => unreachable!(),
    };
    let (resolved_ref, head_sha, head_snapshot) = if let Some((_, rows)) = &d6_refs
        && let Some((r, oid, d)) =
            resolve_preserved_ref_from_d6_ledger(store, rows, ctx.task_id, &ctx.agent_id)?
    {
        (r, oid, Some(d))
    } else if let Some(dir) = local_git_dir {
        let (r, oid) = resolve_preserved_ref(dir, ctx.task_id, &ctx.agent_id)?;
        (r, oid, None)
    } else {
        let checked =
            spawn_host::workspace_rules::candidate_task_refs(ctx.task_id, &ctx.agent_id).join(", ");
        return Err(format!(
            "no preserved commits found in D6 ledger for task #{} (checked: {checked})",
            ctx.task_id
        ));
    };
    Ok(ResolvedTaskRefs {
        base_sha,
        resolved_ref,
        head_sha,
        d6_project,
        base_snapshot,
        head_snapshot,
    })
}

fn resolve_d6_cas_dir(
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = cas_dir_override {
        return Ok(dir.to_path_buf());
    }
    let cfg = crate::config::D6RuntimeConfig::from_env()?;
    if let Some(root) = ctx.root.as_deref() {
        return Ok(cfg.effective_cas_dir(root));
    }
    cfg.cas_dir.ok_or_else(|| {
        format!(
            "cannot export D6 commits for task #{}: pass --root <dir> or set SPAWN_WORKSPACE_ROOT / SPAWN_D6_CAS_DIR",
            ctx.task_id
        )
    })
}

fn open_d6_cas(
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
    verb: &str,
) -> Result<(PathBuf, spawn_host::CasMerkleStore), String> {
    let cas_dir = resolve_d6_cas_dir(ctx, cas_dir_override)?;
    if !cas_dir.is_dir() || !cas_dir.join(spawn_cas::CAS_MARKER).is_file() {
        return Err(format!(
            "D6 CAS store missing or uninitialized at {} while {verb} task #{}",
            cas_dir.display(),
            ctx.task_id
        ));
    }
    let cas = spawn_host::CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open D6 CAS store at {}: {e}", cas_dir.display()))?;
    Ok((cas_dir, cas))
}

fn materialize_review_repo(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    cas_dir_override: Option<&Path>,
) -> Result<(Option<TempDirGuard>, PathBuf), String> {
    if let Some(git_dir) = ctx.repo.local_git_dir()
        && rev_parse_commit(git_dir, &resolved.base_sha)?.as_deref() == Some(&resolved.base_sha)
        && rev_parse_commit(git_dir, &resolved.head_sha)?.as_deref() == Some(&resolved.head_sha)
    {
        return Ok((None, git_dir.to_path_buf()));
    }
    let base_snap = require_snapshot_digest(
        store,
        resolved.base_snapshot.as_ref(),
        &resolved.base_sha,
        || {
            format!(
                "D6 base commit {} for task #{} has no snapshot record for border export",
                resolved.base_sha, ctx.task_id
            )
        },
    )?;
    let head_snap = require_snapshot_digest(
        store,
        resolved.head_snapshot.as_ref(),
        &resolved.head_sha,
        || {
            format!(
                "D6 task commit {} for task #{} has no snapshot record for border export",
                resolved.head_sha, ctx.task_id
            )
        },
    )?;
    let (_, cas) = open_d6_cas(ctx, cas_dir_override, "materializing")?;
    let ledger = crate::sources::PostgresRefLedger::new(Arc::clone(store));
    let guard = TempDirGuard::create("spawn-task-d6")?;
    let bare_dir = guard.path.join("repo.git");
    let mut targets = vec![spawn_host::BorderRefTarget {
        git_ref: "refs/heads/main".to_string(),
        snapshot: base_snap,
    }];
    if resolved.resolved_ref != "refs/heads/main" {
        targets.push(spawn_host::BorderRefTarget {
            git_ref: resolved.resolved_ref.clone(),
            snapshot: head_snap,
        });
    }
    spawn_host::GitBorderAdapter::new()
        .export_refs(&cas, Some(&ledger), &bare_dir, &targets)
        .map_err(|e| {
            format!(
                "export D6 commits for task #{} via Git border adapter: {e}",
                ctx.task_id
            )
        })?;
    Ok((Some(guard), bare_dir))
}

fn rev_parse_commit(git_dir: &Path, rev: &str) -> Result<Option<String>, String> {
    rev_parse_commit_at(&["--git-dir", &git_dir.to_string_lossy()], rev)
}

fn resolve_preserved_ref(
    git_dir: &Path,
    task_id: i64,
    agent_id: &str,
) -> Result<(String, String), String> {
    let candidates = spawn_host::workspace_rules::candidate_task_refs(task_id, agent_id);
    for reference in &candidates {
        if let Some(sha) = rev_parse_commit(git_dir, reference)? {
            return Ok((reference.clone(), sha));
        }
    }
    Err(format!(
        "no preserved ref found for task #{task_id} in {} (checked: {})",
        git_dir.display(),
        candidates.join(", ")
    ))
}

fn is_checkpoint_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    crate::provenance::index::checkpoint_execution(trimmed).is_some()
        || trimmed.eq_ignore_ascii_case("spawn checkpoint")
        || trimmed
            .to_ascii_lowercase()
            .starts_with("spawn checkpoint ")
}

fn list_commits_ahead(
    git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<Vec<ReviewCommit>, String> {
    let range = format!("{base_sha}..{head_sha}");
    let raw = run_git_raw(
        git_dir,
        &[
            "log",
            "-z",
            "--format=%H%x1f%h%x1f%an%x1f%ae%x1f%aI%x1f%s",
            &range,
            "--",
        ],
        "log",
    )?;
    let mut commits = Vec::new();
    for entry in raw.split('\0') {
        let trimmed = entry.trim_matches(|ch| ch == '\n' || ch == '\r');
        if trimmed.is_empty() {
            continue;
        }
        let mut f = trimmed.splitn(6, '\x1f');
        let next =
            |iter: &mut std::str::SplitN<'_, char>| iter.next().unwrap_or_default().to_string();
        let sha = next(&mut f);
        let short_sha = next(&mut f);
        let author_name = next(&mut f);
        let author_email = next(&mut f);
        let authored_at = next(&mut f);
        let subject = next(&mut f);
        let is_checkpoint = is_checkpoint_subject(&subject);
        commits.push(ReviewCommit {
            sha,
            short_sha,
            author_name,
            author_email,
            authored_at,
            subject,
            is_checkpoint,
        });
    }
    Ok(commits)
}

fn commit_counts(commits: &[ReviewCommit]) -> (usize, usize, usize) {
    let total = commits.len();
    let checkpoints = commits.iter().filter(|c| c.is_checkpoint).count();
    (total, total.saturating_sub(checkpoints), checkpoints)
}

fn short_sha_prefix(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn is_ancestor(git_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let status = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(git_dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .map_err(|e| format!("run git merge-base: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => Err(format!("git merge-base exited unexpectedly ({other:?})")),
    }
}

fn load_review_repo(
    task_id: i64,
    root: Option<&str>,
) -> Result<
    (
        TaskRepoContext,
        ResolvedTaskRefs,
        Option<TempDirGuard>,
        PathBuf,
    ),
    String,
> {
    let store = Arc::new(open_store()?);
    let ctx = load_task_repo(&store, task_id, root)?;
    let resolved = resolve_task_refs(&store, &ctx)?;
    let (guard, review_dir) = materialize_review_repo(&store, &ctx, &resolved, None)?;
    Ok((ctx, resolved, guard, review_dir))
}

fn task_commits_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_commits_args(rest)?;
    let (ctx, resolved, _guard, review_dir) = load_review_repo(args.task_id, args.root.as_deref())?;
    let commits = list_commits_ahead(&review_dir, &resolved.base_sha, &resolved.head_sha)?;
    let (total, authors, checkpoints) = commit_counts(&commits);
    if args.json {
        let rows: Vec<Value> = commits
            .iter()
            .map(|c| {
                json!({
                    "sha": c.sha,
                    "short_sha": c.short_sha,
                    "kind": if c.is_checkpoint { "checkpoint" } else { "author" },
                    "is_checkpoint": c.is_checkpoint,
                    "author_name": c.author_name,
                    "author_email": c.author_email,
                    "authored_at": c.authored_at,
                    "subject": c.subject,
                })
            })
            .collect();
        print(&json!({
            "schema_version": 1,
            "task_id": ctx.task_id,
            "mission_id": ctx.mission_id,
            "agent_id": if ctx.agent_id.is_empty() { Value::Null } else { json!(ctx.agent_id) },
            "resolved_ref": resolved.resolved_ref,
            "base_ref": "refs/heads/main",
            "base_sha": resolved.base_sha,
            "head_sha": resolved.head_sha,
            "commit_count": total,
            "author_commit_count": authors,
            "checkpoint_commit_count": checkpoints,
            "commits": rows,
        }));
    } else {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "TASK #{}  ref={}  base={}..{}  commits: {total} ({authors} author, {checkpoints} checkpoint)",
            ctx.task_id,
            resolved.resolved_ref,
            short_sha_prefix(&resolved.base_sha),
            short_sha_prefix(&resolved.head_sha)
        );
        if commits.is_empty() {
            out.push_str("  (no commits ahead of refs/heads/main)\n");
        } else {
            let _ = writeln!(
                out,
                "  {:<12} {:<11} {:<22} SUBJECT",
                "SHA", "KIND", "AUTHOR"
            );
            for c in &commits {
                let kind = if c.is_checkpoint {
                    "checkpoint"
                } else {
                    "author"
                };
                let _ = writeln!(
                    out,
                    "  {:<12} {:<11} {:<22} {}",
                    short_sha_prefix(&c.sha),
                    kind,
                    c.author_name,
                    c.subject
                );
            }
        }
        print!("{out}");
    }
    Ok(0)
}

fn task_diff_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_diff_args(rest)?;
    let (_, resolved, _guard, review_dir) = load_review_repo(args.task_id, args.root.as_deref())?;
    let range = format!("{}...{}", resolved.base_sha, resolved.head_sha);
    let mut git_args = vec!["diff", "--no-ext-diff"];
    if args.stat {
        git_args.push("--stat");
    }
    git_args.extend([range.as_str(), "--"]);
    print!("{}", run_git_raw(&review_dir, &git_args, "diff")?);
    Ok(0)
}

fn build_clean_squash_message(
    task_id: i64,
    brief: &str,
    head_sha: &str,
    commits: &[ReviewCommit],
) -> String {
    let author_commits: Vec<&ReviewCommit> = commits
        .iter()
        .filter(|c| !c.is_checkpoint && !c.subject.trim().is_empty())
        .collect();
    let brief_title = brief
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !is_checkpoint_subject(l));
    let subject = if author_commits.len() == 1 {
        author_commits[0].subject.trim().to_string()
    } else if let Some(title) = brief_title {
        format!("{title} (task #{task_id})")
    } else if let Some(first) = author_commits.first() {
        first.subject.trim().to_string()
    } else {
        format!("Land task #{task_id}")
    };
    let mut msg = format!("{subject}\n\n");
    if author_commits.len() > 1 {
        for c in &author_commits {
            let _ = writeln!(msg, "- {} {}", short_sha_prefix(&c.sha), c.subject.trim());
        }
        msg.push('\n');
    }
    let _ = write!(msg, "Spawn-Task: {task_id}\nSpawn-Head: {head_sha}");
    msg
}

fn prepare_squash_worktree(
    repo_git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
    task_id: i64,
) -> Result<(TempDirGuard, PathBuf, String), String> {
    let guard = TempDirGuard::create("spawn-task-land")?;
    let work = guard.path.join("work");
    let init = crate::sources::controller_git()
        .args(["init", "--quiet"])
        .arg(&work)
        .output()
        .map_err(|e| format!("run git init: {e}"))?;
    if !init.status.success() {
        return Err(format!(
            "git init: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        ));
    }
    let canonical_objects = std::fs::canonicalize(repo_git_dir.join("objects"))
        .map_err(|e| format!("canonicalize repo objects: {e}"))?;
    std::fs::write(
        work.join(".git/objects/info/alternates"),
        format!("{}\n", canonical_objects.display()),
    )
    .map_err(|e| format!("write git alternates: {e}"))?;
    run_work_git(
        &work,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "checkout",
            "--quiet",
            "-B",
            "land",
            base_sha,
        ],
        &[],
        "checkout base commit",
    )?;
    let identity = [
        ("GIT_AUTHOR_NAME", "spawn"),
        ("GIT_AUTHOR_EMAIL", "spawn@localhost"),
        ("GIT_COMMITTER_NAME", "spawn"),
        ("GIT_COMMITTER_EMAIL", "spawn@localhost"),
    ];
    if let Err(merge_err) = run_work_git(
        &work,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--squash",
            "--no-commit",
            head_sha,
        ],
        &identity,
        "merge --squash",
    ) {
        let conflicts = run_work_git(
            &work,
            &["diff", "--name-only", "--diff-filter=U"],
            &[],
            "list conflicts",
        )
        .unwrap_or_default();
        let detail = if conflicts.trim().is_empty() {
            merge_err
        } else {
            format!(
                "conflicting files: {}",
                conflicts.lines().collect::<Vec<_>>().join(", ")
            )
        };
        return Err(format!(
            "cannot squash-land task #{task_id}: merge conflict against refs/heads/main ({detail})"
        ));
    }
    let tree_oid = run_work_git(&work, &["write-tree"], &[], "write-tree")?;
    let base_tree = run_git_raw(
        repo_git_dir,
        &["rev-parse", &format!("{base_sha}^{{tree}}")],
        "rev-parse base tree",
    )?;
    if tree_oid == base_tree.trim() {
        return Err(format!(
            "nothing to squash for task #{task_id}: merged tree matches refs/heads/main"
        ));
    }
    Ok((guard, work, tree_oid))
}

fn commit_squash_and_update_main(
    ctx: &TaskRepoContext,
    git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
    commits: &[ReviewCommit],
    work: &Path,
    tree_oid: &str,
) -> Result<String, String> {
    let message = build_clean_squash_message(ctx.task_id, &ctx.brief, head_sha, commits);
    let mut unique: Vec<(&str, &str)> = commits
        .iter()
        .filter(|c| !c.is_checkpoint && !c.author_name.is_empty() && !c.author_email.is_empty())
        .map(|c| (c.author_name.as_str(), c.author_email.as_str()))
        .collect();
    unique.sort_unstable();
    unique.dedup();
    let (author_name, author_email) = if unique.len() == 1 {
        unique[0]
    } else {
        ("spawn", "spawn@localhost")
    };
    let new_commit = run_work_git(
        work,
        &[
            "commit-tree",
            "--no-gpg-sign",
            tree_oid,
            "-p",
            base_sha,
            "-m",
            &message,
        ],
        &[
            ("GIT_AUTHOR_NAME", author_name),
            ("GIT_AUTHOR_EMAIL", author_email),
            ("GIT_COMMITTER_NAME", "spawn"),
            ("GIT_COMMITTER_EMAIL", "spawn@localhost"),
        ],
        "commit-tree",
    )?;
    run_work_git(
        work,
        &["update-ref", "refs/heads/squash-land", &new_commit],
        &[],
        "update temp ref",
    )?;
    let work_str = work.to_string_lossy().to_string();
    run_git_raw(
        git_dir,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            &work_str,
            "refs/heads/squash-land",
        ],
        "fetch squash commit into mission repo",
    )?;
    run_git_raw(
        git_dir,
        &["update-ref", "refs/heads/main", &new_commit, base_sha],
        "update-ref refs/heads/main",
    )?;
    Ok(new_commit)
}

enum LandTarget<'a> {
    LocalGit(&'a Path),
    D6Ledger {
        project: String,
        base_snapshot: spawn_cas::Digest,
        head_snapshot: spawn_cas::Digest,
    },
}

fn bound_land_target<'a>(
    store: &PostgresStore,
    ctx: &'a TaskRepoContext,
    resolved: &ResolvedTaskRefs,
) -> Result<LandTarget<'a>, String> {
    let target = if resolved.base_snapshot.is_some()
        || resolved.head_snapshot.is_some()
        || resolved.d6_project.is_some()
        || ctx.repo.local_git_dir().is_none()
    {
        let project = resolved.d6_project.clone().ok_or_else(|| {
            format!(
                "cannot land task #{} on {}: no D6 ledger project found",
                ctx.task_id,
                ctx.repo.describe()
            )
        })?;
        let base_snapshot = require_snapshot_digest(
            store,
            resolved.base_snapshot.as_ref(),
            &resolved.base_sha,
            || {
                format!(
                    "cannot land task #{}: base commit {} has no D6 snapshot",
                    ctx.task_id, resolved.base_sha
                )
            },
        )?;
        let head_snapshot = require_snapshot_digest(
            store,
            resolved.head_snapshot.as_ref(),
            &resolved.head_sha,
            || {
                format!(
                    "cannot land task #{}: head commit {} has no D6 snapshot",
                    ctx.task_id, resolved.head_sha
                )
            },
        )?;
        LandTarget::D6Ledger {
            project,
            base_snapshot,
            head_snapshot,
        }
    } else {
        let git_dir = ctx.repo.local_git_dir().ok_or_else(|| {
            format!(
                "cannot land task #{}: {} has no local repository",
                ctx.task_id,
                ctx.repo.describe()
            )
        })?;
        LandTarget::LocalGit(git_dir)
    };
    let LandTarget::D6Ledger { project, .. } = &target else {
        return Ok(target);
    };
    if store.task_landing_bound(project, ctx.task_id).se()? {
        return Ok(target);
    }
    let push = ctx.source.as_deref().map_or_else(String::new, |source| {
        format!(
            "\n  spawn mission push --source {} --commit {} --wait 60   (land the reviewed head as \
             the owner, from a checkout holding it)",
            shell_quote(source),
            resolved.head_sha
        )
    });
    Err(format!(
        "cannot land task #{} in D6 ledger: no accepted gate verdict binds it to project {project} \
         (no accepted gate candidate), and D6's main advances only through one. Next:\n  \
         spawn mission configure --id {} --gate <scenarios dir>   (gate the mission: the \
         integrator judges and lands its tasks){push}",
        ctx.task_id, ctx.mission_id
    ))
}

fn open_d6_workspace_for_land(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    project: &str,
    cas_dir_override: Option<&Path>,
) -> Result<
    (
        Arc<spawn_host::CasMerkleStore>,
        spawn_host::d6_workspace::D6Workspace<crate::sources::PostgresRefLedger>,
    ),
    String,
> {
    let (cas_dir, cas) = open_d6_cas(ctx, cas_dir_override, "landing")?;
    let cas = Arc::new(cas);
    let ledger = Arc::new(crate::sources::PostgresRefLedger::new(Arc::clone(store)));
    let ws_root = ctx
        .root
        .as_deref()
        .unwrap_or_else(|| cas_dir.parent().unwrap_or(cas_dir.as_path()));
    let d6 = spawn_host::d6_workspace::D6Workspace::new(
        project,
        ws_root,
        Arc::clone(&cas),
        ledger,
        crate::config::workspace_max_file_bytes(),
    );
    Ok((cas, d6))
}

fn land_d6_squash(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    project: &str,
    base_snapshot: &spawn_cas::Digest,
    tree_oid: &str,
    cas_dir_override: Option<&Path>,
) -> Result<String, String> {
    let (cas, d6) = open_d6_workspace_for_land(store, ctx, project, cas_dir_override)?;
    let cand_oid = ctx.candidate.as_deref().ok_or_else(|| {
        format!(
            "cannot land task #{} in D6 ledger (--squash): task has no accepted gate candidate snapshot matching base {base_snapshot} and squashed tree {tree_oid}",
            ctx.task_id
        )
    })?;
    let cand_digest = lookup_snapshot_digest_by_oid(store, cand_oid)?.ok_or_else(|| {
        format!(
            "cannot land task #{} in D6 ledger (--squash): candidate commit {cand_oid} has no D6 snapshot",
            ctx.task_id
        )
    })?;
    let cand_snap = cas
        .cas()
        .read_merkle_snapshot(&cand_digest)
        .map_err(|e| format!("read D6 candidate snapshot {cand_digest}: {e}"))?;
    let cand_tree_oid = cas
        .project_tree_oid(&cand_snap.tree)
        .map_err(|e| format!("project candidate tree {cand_digest}: {e}"))?;
    if cand_snap.parents.as_slice() != [base_snapshot.clone()] {
        return Err(format!(
            "cannot land task #{} in D6 ledger (--squash): candidate {cand_oid} parents {:?} do not match expected base snapshot {base_snapshot}",
            ctx.task_id, cand_snap.parents
        ));
    }
    if cand_tree_oid.to_hex() != tree_oid {
        return Err(format!(
            "cannot land task #{} in D6 ledger (--squash): candidate {cand_oid} tree {} does not match expected squashed tree {tree_oid}",
            ctx.task_id,
            cand_tree_oid.to_hex()
        ));
    }
    d6.land_main_snapshot(
        Some(base_snapshot),
        &cand_digest,
        Some(ctx.task_id),
        &format!("task #{} land (squash)", ctx.task_id),
    )
    .map_err(|e| format!("cannot land task #{} in D6 ledger: {e}", ctx.task_id))?;
    Ok(cand_oid.to_string())
}

fn verify_contracted_task_land(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
    head_sha: &str,
) -> Result<(), String> {
    if store.task_contract_held(ctx.task_id).se()?.is_none() {
        return Ok(());
    }
    let trust = crate::coord_cli::configured_trust_policy()?.ok_or_else(|| {
        format!(
            "cannot land contracted task #{}: SPAWN_TRUST_ANCHORS_FILE is not set",
            ctx.task_id
        )
    })?;
    let cas_dir = resolve_d6_cas_dir(ctx, cas_dir_override)
        .or_else(|_| crate::coord_store::cas::ContextCas::locate(None))?;
    let (bundle, receipt) = crate::coord_cli::verify_task_chain(
        store,
        Some(&cas_dir),
        ctx.task_id,
        Some(head_sha),
        &trust,
    )?;
    crate::coord_cli::persist_verified_chain_bundle(store, ctx.task_id, &bundle, &receipt)
}

fn execute_task_land(
    store: &Arc<PostgresStore>,
    args: &TaskLandArgs,
    cas_dir_override: Option<&Path>,
) -> Result<(), String> {
    let ctx = load_task_repo(store, args.task_id, args.root.as_deref())?;
    if !ctx.is_landable() {
        return Err(format!(
            "cannot land task #{}: {} must be a local bare repository",
            ctx.task_id,
            ctx.repo.describe()
        ));
    }
    let resolved = resolve_task_refs(store, &ctx)?;
    let (_guard, review_dir) = materialize_review_repo(store, &ctx, &resolved, cas_dir_override)?;
    let (base_sha, resolved_ref, head_sha) = (
        resolved.base_sha.as_str(),
        resolved.resolved_ref.as_str(),
        resolved.head_sha.as_str(),
    );
    if head_sha == base_sha || is_ancestor(&review_dir, head_sha, base_sha)? {
        return Err(format!(
            "nothing to land for task #{}: {resolved_ref} ({}) is already in refs/heads/main ({})",
            ctx.task_id,
            short_sha_prefix(head_sha),
            short_sha_prefix(base_sha)
        ));
    }
    let commits = list_commits_ahead(&review_dir, base_sha, head_sha)?;
    verify_contracted_task_land(store, &ctx, cas_dir_override, head_sha)?;
    let new_main_sha: Option<String> = match args.mode {
        LandMode::FfOnly => {
            if !is_ancestor(&review_dir, base_sha, head_sha)? {
                return Err(format!(
                    "cannot fast-forward refs/heads/main ({}) to {resolved_ref} ({}): branch has diverged; use --squash",
                    short_sha_prefix(base_sha),
                    short_sha_prefix(head_sha)
                ));
            }
            if args.dry_run {
                Some(head_sha.to_string())
            } else {
                match bound_land_target(store, &ctx, &resolved)? {
                    LandTarget::LocalGit(git_dir) => {
                        run_git_raw(
                            git_dir,
                            &["update-ref", "refs/heads/main", head_sha, base_sha],
                            "update-ref refs/heads/main",
                        )?;
                        Some(head_sha.to_string())
                    }
                    LandTarget::D6Ledger {
                        project,
                        base_snapshot,
                        head_snapshot,
                    } => {
                        let (_, d6) =
                            open_d6_workspace_for_land(store, &ctx, &project, cas_dir_override)?;
                        d6.land_main_snapshot(
                            Some(&base_snapshot),
                            &head_snapshot,
                            Some(ctx.task_id),
                            &format!("task #{} land (ff-only)", ctx.task_id),
                        )
                        .map_err(|e| {
                            format!("cannot land task #{} in D6 ledger: {e}", ctx.task_id)
                        })?;
                        Some(head_sha.to_string())
                    }
                }
            }
        }
        LandMode::Squash => {
            let (_squash_guard, work, tree_oid) =
                prepare_squash_worktree(&review_dir, base_sha, head_sha, ctx.task_id)?;
            if args.dry_run {
                None
            } else {
                match bound_land_target(store, &ctx, &resolved)? {
                    LandTarget::LocalGit(git_dir) => Some(commit_squash_and_update_main(
                        &ctx, git_dir, base_sha, head_sha, &commits, &work, &tree_oid,
                    )?),
                    LandTarget::D6Ledger {
                        project,
                        base_snapshot,
                        ..
                    } => Some(land_d6_squash(
                        store,
                        &ctx,
                        &project,
                        &base_snapshot,
                        &tree_oid,
                        cas_dir_override,
                    )?),
                }
            }
        }
    };
    print_task_land_result(&ctx, &resolved, new_main_sha.as_deref(), args, &commits);
    Ok(())
}

fn print_task_land_result(
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    new_main_sha: Option<&str>,
    args: &TaskLandArgs,
    commits: &[ReviewCommit],
) {
    let (base_sha, resolved_ref, head_sha) = (
        resolved.base_sha.as_str(),
        resolved.resolved_ref.as_str(),
        resolved.head_sha.as_str(),
    );
    if args.json {
        let (total, authors, checkpoints) = commit_counts(commits);
        print(&json!({
            "schema_version": 1,
            "task_id": ctx.task_id,
            "mission_id": ctx.mission_id,
            "resolved_ref": resolved_ref,
            "base_ref": "refs/heads/main",
            "base_sha": base_sha,
            "head_sha": head_sha,
            "new_main_sha": new_main_sha,
            "mode": args.mode.as_str(),
            "dry_run": args.dry_run,
            "landed": !args.dry_run,
            "can_land": true,
            "commit_count": total,
            "author_commit_count": authors,
            "checkpoint_commit_count": checkpoints,
        }));
    } else if args.dry_run {
        println!(
            "task #{} dry-run OK (mode={} base={} head={} ref={resolved_ref})",
            ctx.task_id,
            args.mode.as_str(),
            short_sha_prefix(base_sha),
            short_sha_prefix(head_sha)
        );
    } else {
        println!(
            "task #{} landed onto refs/heads/main at {} (mode={} ref={resolved_ref})",
            ctx.task_id,
            short_sha_prefix(new_main_sha.unwrap_or(head_sha)),
            args.mode.as_str()
        );
    }
}

fn task_land_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_land_args(rest)?;
    let store = Arc::new(open_store()?);
    execute_task_land(&store, &args, None)?;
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
        let logs = f.harness.store.list_ref_log_after(0).expect("list ref log");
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
}
