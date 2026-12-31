//! Mission configure settings, split parsing, objective listing, and board formatting.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::grading::{GradedPreset, TaskDifficulty};
use spawn_postgres::PostgresStore;

use crate::{Flags, open_store};

use super::{CLEARING, SETTING_FLAGS, USAGE, parse_model_opt, print};

pub(super) fn preset_holds(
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

pub(super) fn split_with(
    rest: &[String],
    switches_for: impl FnOnce(&str) -> &'static [&'static str],
) -> Result<(&str, Flags), String> {
    let Some((verb, rest)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    let switches = switches_for(verb.as_str());
    Ok((verb.as_str(), Flags::parse_with_switches(rest, switches)?))
}

pub(super) fn split_mission(rest: &[String]) -> Result<(&str, Flags), String> {
    const CLEARING_SWITCHES: [&str; 12] = [
        "no-gate",
        "no-budget",
        "no-minutes",
        "no-tool-calls",
        "no-daily-usd",
        "no-objectives",
        "no-workers",
        "no-features",
        "no-model",
        "no-preset",
        "no-placement",
        "no-node-labels",
    ];
    split_with(rest, |verb| match verb {
        "configure" => &CLEARING_SWITCHES,
        "push" => &["gated", "urgent"],
        "list" => &["json", "table"],
        "episodes" => &["strict", "verify-parity", "json"],
        "show" | "status" => &["json"],
        _ => &[],
    })
}

pub(super) fn task_remote_cmd(rest: &[String]) -> Result<i32, String> {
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

pub(crate) fn absolute_directory(name: &str, text: &str) -> Result<String, String> {
    let path = std::path::absolute(text).map_err(|e| format!("--{name}: {e}"))?;
    if !path.is_dir() {
        return Err(format!("--{name} {} is not a directory", path.display()));
    }
    Ok(path.display().to_string())
}

pub(super) fn directory(flags: &Flags, name: &str) -> Result<Option<String>, String> {
    flags
        .get(name)
        .map(|text| absolute_directory(name, &text))
        .transpose()
}

pub(super) fn backlog_flag(flags: &Flags) -> Result<Option<String>, String> {
    let Some(text) = flags.get("backlog") else {
        return Ok(None);
    };
    if Path::new(&text).is_absolute() {
        return absolute_directory("backlog", &text).map(Some);
    }
    crate::objectives::mirror_directory(&text).map(Some)
}

pub(super) fn parse_setting_i64(
    flags: &Flags,
    name: &str,
    show_bad: bool,
) -> Result<Option<i64>, String> {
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
pub(super) struct Settings {
    pub(super) gate: Option<String>,
    pub(super) accept: String,
    pub(super) budget: Option<Value>,
    pub(super) objectives: Option<Value>,
    pub(super) node_labels: Vec<String>,
    pub(super) given: bool,
}

impl Settings {
    pub(super) fn from(flags: &Flags) -> Result<Self, String> {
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
        let preset = preset_flag(flags)?;
        if model.is_some() && preset.is_some() {
            return Err(format!(
                "--model and --preset cannot be combined: give one\n{USAGE}"
            ));
        }
        let placement = placement_flag(flags)?;
        let gate = directory(flags, "gate")?;
        let objectives = match (backlog_flag(flags)?, flags.get("resident")) {
            (Some(backlog), Some(resident)) => {
                if gate.is_none() {
                    return Err(format!(
                        "add with --backlog, --resident, --workers, --features, --model or \
                         --preset needs --gate: an objective lands only through a gate\n{USAGE}"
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
                if let Some(pr) = preset {
                    obj["preset"] = json!(pr);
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
                    && preset.is_none()
                    && placement.is_none() =>
            {
                None
            }
            (None, None) => {
                return Err(format!(
                    "--workers, --features, --model, --preset and --placement go with --backlog \
                     and --resident\n{USAGE}"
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

pub(crate) fn node_labels(flags: &Flags) -> Result<Option<Vec<String>>, String> {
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

pub(super) fn dollars(flags: &Flags) -> Result<Option<f64>, String> {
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

pub(crate) fn preset_flag(flags: &Flags) -> Result<Option<String>, String> {
    let Some(raw) = flags.get("preset") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if !valid {
        return Err(format!(
            "--preset {raw:?} is not a valid preset id (1..=128 ASCII letters, digits, '.', '-', '_', ':')\n{USAGE}"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

pub(super) fn placement_flag(flags: &Flags) -> Result<Option<String>, String> {
    match flags.get("placement") {
        Some(text) if text != "local" && text != "remote" => Err(format!(
            "--placement is local or remote, not {text}\n{USAGE}"
        )),
        given => Ok(given),
    }
}

pub(super) fn features_file(
    flags: &Flags,
    name: &str,
    mission_id: i64,
) -> Result<Option<String>, String> {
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

type ConfigureEntry = (&'static str, Option<&'static str>, Option<Value>);

fn configure_entries(flags: &Flags, mission: i64) -> Result<[ConfigureEntry; 13], String> {
    let model = parse_model_opt(flags)?;
    let preset = preset_flag(flags)?;
    if model.is_some() && preset.is_some() {
        return Err(format!(
            "--model and --preset cannot be combined: give one\n{USAGE}"
        ));
    }
    Ok([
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
            model.map(|v| json!(v.as_str())),
        ),
        ("objectives", Some("preset"), preset.map(|v| json!(v))),
        (
            "objectives",
            Some("placement"),
            placement_flag(flags)?.map(|v| json!(v)),
        ),
        ("node_labels", None, node_labels(flags)?.map(|v| json!(v))),
    ])
}

pub(super) fn change(flags: &Flags) -> Result<Value, String> {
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
    for (setting, key, val) in configure_entries(flags, mission)? {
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

pub(super) fn list_objectives(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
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

pub(super) fn format_mission_board_table(board: &Value) -> String {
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
