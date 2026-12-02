//! What a capability shows as proof ([`evidence_of`]), and what holds it back
//! ([`blocked_of`]).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::model::{Facts, Landing};
use super::shipped::shipped_by_deploy;
use super::values::cut;

/// Tasks a capability sends as evidence (the newest first).
const MAX_TASKS: usize = 20;
/// Verifications a capability sends as evidence (the newest first).
const MAX_VERIFICATIONS: usize = 20;
/// Gate verdicts a task sends (the newest).
const MAX_GATES: usize = 3;
/// Failing test names attached to a `main_red` mission blocker.
const MAX_MAIN_RED_FAILURES: usize = 5;

pub(super) fn task_key(task: &Value) -> (i64, i64) {
    (
        task["updated_at_ms"].as_i64().unwrap_or(i64::MIN),
        task["id"].as_i64().unwrap_or(i64::MIN),
    )
}

/// What holds a capability back, if anything: the mission's own active blocker
/// first (a halt, an owner's pause, or a current `main_red` on the baseline),
/// then the newest task's last outcome when nothing is in flight. A stale
/// `main_red` from an earlier main commit still surfaces as a mission-level
/// notice ([`blocker_for_mission`]) without marking every capability blocked.
pub(super) fn blocked_of(
    state: &str,
    mission: &Value,
    gated: bool,
    newest_in_flight: Option<&Value>,
    newest_task: Option<&Value>,
    facts: &Facts,
) -> Value {
    if state == "live" {
        return Value::Null;
    }
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    if let Some(blocker) = facts
        .blockers
        .iter()
        .find(|blocker| blocker["id"].as_i64() == Some(mission_id))
        .and_then(|blocker| blocker_for_mission(blocker, mission, facts))
        .filter(|blocker| {
            !(blocker["kind"] == "main_red" && blocker["stale"].as_bool() == Some(true))
        })
    {
        return blocker;
    }
    if newest_in_flight.is_some() {
        return Value::Null;
    }
    let Some(task) = newest_task else {
        return Value::Null;
    };
    let kind = match task["state"].as_str() {
        Some("cancelled") => "cancelled",
        Some("accepted") if !gated => "accepted_without_landing",
        _ => return Value::Null,
    };
    let reason = task["review_note"]
        .as_str()
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .map(str::to_string)
        .or_else(|| {
            task["gates"].as_array().and_then(|gates| {
                gates
                    .last()
                    .and_then(|gate| gate["reason"].as_str().map(str::trim).map(str::to_string))
            })
        });
    json!({
        "kind": kind,
        "task": task["id"],
        "reason": reason.map_or(Value::Null, Value::String),
        "at_ms": task["updated_at_ms"],
        "agent_id": task["agent_id"],
        "session_id": task["session_id"],
    })
}

fn non_empty_trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn main_red_failures(value: &Value) -> (usize, Vec<String>) {
    let Some(items) = value.as_array() else {
        return (0, Vec::new());
    };
    let total = items.len();
    let mut names = Vec::with_capacity(total.min(MAX_MAIN_RED_FAILURES));
    for item in items {
        let label = non_empty_trimmed(item).or_else(|| non_empty_trimmed(&item["test"]));
        let Some(name) = label else {
            continue;
        };
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
            if names.len() >= MAX_MAIN_RED_FAILURES {
                break;
            }
        }
    }
    (total, names)
}

/// The mission's blocker as one object, or null, enriched with baseline commit,
/// failure summary, and whether newer progress has left a `main_red` stale.
pub(super) fn blocker_for_mission(
    blocker: &Value,
    mission: &Value,
    facts: &Facts,
) -> Option<Value> {
    if blocker["halt"].is_object() {
        return Some(json!({
            "kind": "mission_halted",
            "reason": blocker["halt"]["reason"],
            "event": blocker["halt"]["event"],
            "at_ms": blocker["halt"]["at_ms"],
        }));
    }
    if blocker["paused"].is_object() {
        return Some(json!({
            "kind": "mission_paused",
            "reason": blocker["paused"]["reason"],
            "event": blocker["paused"]["event"],
            "at_ms": blocker["paused"]["at_ms"],
        }));
    }
    if blocker["main_red"].is_object() {
        let red = &blocker["main_red"];
        let red_main = non_empty_trimmed(&red["main"]);
        let red_ms = red["red_ms"].as_i64();
        let mission_baseline = non_empty_trimmed(&mission["baseline"]);
        let deployed_head = if shipped_by_deploy(mission) {
            facts.anchor.and_then(|anchor| {
                let head = non_empty_trimmed(&anchor["head"])?;
                match (anchor["at_ms"].as_i64(), red_ms) {
                    (Some(deployed_ms), Some(recorded_ms)) if deployed_ms > recorded_ms => {
                        Some(head)
                    }
                    _ => None,
                }
            })
        } else {
            None
        };
        let deploy_moved = red_main.is_some_and(|rm| deployed_head.is_some_and(|dh| dh != rm));
        let baseline_moved = red_main.is_some_and(|rm| mission_baseline.is_some_and(|mb| mb != rm));
        let stale = deploy_moved || baseline_moved;
        let current_main = if deploy_moved {
            deployed_head
        } else if baseline_moved {
            mission_baseline
        } else {
            mission_baseline.or(deployed_head)
        };
        let (failure_count, failures) = main_red_failures(&red["failures"]);
        return Some(json!({
            "kind": "main_red",
            "scenario": red["scenario"],
            "main": red_main.map_or(Value::Null, |m| json!(m)),
            "current_main": current_main.map_or(Value::Null, |m| json!(m)),
            "stale": stale,
            "since_ms": red["since_ms"],
            "red_ms": red["red_ms"],
            "probed_ms": red["probed_ms"],
            "failure_count": failure_count,
            "failures": failures,
        }));
    }
    None
}

/// What the page shows as proof: the tasks, the landings, every decisive
/// verification, and the deploy the live claim stands on. `deploy` is the
/// anchor only when the capability is actually live: a mission no deploy
/// ships keeps the newest deploy record as `last_deploy`, never as proof.
pub(super) fn evidence_of(
    landed: &BTreeMap<u32, Landing>,
    checks: &[Value],
    newest_landing: Option<&Landing>,
    anchor: Option<&Value>,
    last_deploy: Option<&Value>,
    tasks: &[&Value],
    live: bool,
) -> Value {
    let mut sorted: Vec<&Value> = tasks.to_vec();
    sorted.sort_by_key(|task| std::cmp::Reverse(task_key(task)));
    let total = sorted.len();
    let tasks: Vec<Value> = sorted
        .into_iter()
        .take(MAX_TASKS)
        .map(|task| {
            let state = task["state"].as_str().unwrap_or_default();
            let gates: Vec<Value> = task["gates"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .take(MAX_GATES)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|gate| {
                    json!({"verdict": gate["verdict"], "reason": cut(&gate["reason"]),
                           "at_ms": gate["at_ms"]})
                })
                .collect();
            json!({
                "id": task["id"],
                "state": task["state"],
                "kind": task["kind"],
                "agent_id": task["agent_id"],
                "session_id": task["session_id"],
                "objective": task["objective"],
                "revisions": task["revisions"],
                "candidate": task["candidate"],
                "base": task["base"],
                "updated_at_ms": task["updated_at_ms"],
                "review": {
                    "state": task["state"],
                    "revisions": task["revisions"],
                    "note": cut(&task["review_note"]),
                    "accepted": matches!(state, "accepted" | "landing" | "landed"),
                    "sent_back": state == "revise",
                    "last_gate": gates.last().cloned().unwrap_or(Value::Null),
                },
                "gates": gates,
            })
        })
        .collect();
    let mut checks: Vec<Value> = checks.to_vec();
    checks.sort_by(|left, right| {
        right["at_ms"]
            .as_i64()
            .unwrap_or(i64::MIN)
            .cmp(&left["at_ms"].as_i64().unwrap_or(i64::MIN))
    });
    checks.truncate(MAX_VERIFICATIONS);
    json!({
        "tasks_total": total,
        "tasks": tasks,
        "landings": landed.values().map(|landing| json!({
            "objective": landing.objective,
            "task": landing.task,
            "kind": landing.kind,
            "at_ms": landing.at_ms,
            "event": landing.event,
            "commit": landing.commit,
            "base": landing.base,
        })).collect::<Vec<_>>(),
        "verifications": checks,
        // The deploy the live claim stands on, and only that: an unshipped
        // mission's newest Spawn deploy is not proof of its capability.
        "deploy": if live {
            anchor.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "last_deploy": last_deploy.cloned().unwrap_or(Value::Null),
        "newest_landing_at_ms": newest_landing.map_or(Value::Null, |landing| json!(landing.at_ms)),
    })
}
