//! Each named objective's landing and verification, and the gaps between a
//! capability and its objectives, its landing and a running product.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::file_landing::FileLanding;
use super::model::{Facts, Landing, Native, Spec};
use super::values::cut;

pub(super) fn named(spec: &Spec, value: &Value) -> bool {
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .is_some_and(|number| spec.objectives.contains(&number))
}

/// Each named objective's newest landing, one per objective: the
/// `task.landed` record (`verification_facts`' landings), an
/// `objective.solved` on the base, or the task row's landed history, which
/// is what the page shows when the new read is older than the row.
pub(super) fn landings_of(spec: &Spec, mission: &Value, facts: &Facts) -> BTreeMap<u32, Landing> {
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let mut landed: BTreeMap<u32, Landing> = BTreeMap::new();
    let task_of = |id: i64| {
        mission["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|task| task["id"].as_i64() == Some(id))
    };
    let evidence = |objective: u32, task: Option<i64>, at_ms: i64, kind: &'static str| {
        let row = task.and_then(task_of);
        Landing {
            objective,
            task,
            at_ms,
            kind,
            event: None,
            commit: row
                .and_then(|row| row["candidate"].as_str())
                .map(str::to_string),
            base: row.and_then(|row| row["base"].as_str()).map(str::to_string),
        }
    };
    for number in &spec.objectives {
        if let Some(record) = facts.landings.iter().find(|record| {
            record["mission"].as_i64() == Some(mission_id)
                && record["objective"].as_u64() == Some(u64::from(*number))
        }) {
            let mut landing = evidence(
                *number,
                record["task"].as_i64(),
                record["landed_ms"].as_i64().unwrap_or(i64::MIN),
                "landed",
            );
            landing.event = record["event"].as_i64();
            landed.insert(*number, landing);
        }
    }
    for row in mission["objectives"].as_array().into_iter().flatten() {
        let Some(number) = row["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
            continue;
        };
        if !spec.objectives.contains(&number) {
            continue;
        }
        if let Some(solved) = row["solved_on_base"].as_object() {
            let at_ms = solved["at_ms"].as_i64().unwrap_or(i64::MIN);
            if landed
                .get(&number)
                .is_none_or(|landing| at_ms > landing.at_ms)
            {
                landed.insert(
                    number,
                    Landing {
                        objective: number,
                        task: solved["task"].as_i64(),
                        at_ms,
                        kind: "solved_on_base",
                        event: solved["event"].as_i64(),
                        commit: solved["base"].as_str().map(str::to_string),
                        base: solved["base"].as_str().map(str::to_string),
                    },
                );
            }
        }
        if let Some(history) = row["landings"].as_array() {
            for entry in history {
                let at_ms = entry["at_ms"].as_i64().unwrap_or(i64::MIN);
                if landed
                    .get(&number)
                    .is_none_or(|landing| at_ms > landing.at_ms)
                {
                    landed.insert(
                        number,
                        evidence(number, entry["task"].as_i64(), at_ms, "landed"),
                    );
                }
            }
        }
    }
    landed
}

/// The newest verification after each landed objective's landing, one per
/// objective: `[{objective, result, by, how, at_ms, event}]`. A landed
/// objective with none gets a `null` result, so "not verified" and "failed"
/// stay different.
pub(super) fn checks_of(
    landed: &BTreeMap<u32, Landing>,
    mission_id: i64,
    facts: &Facts,
) -> Vec<Value> {
    landed
        .values()
        .map(|landing| {
            let newest = facts
                .verifications
                .iter()
                .filter(|seen| {
                    seen["mission"].as_i64() == Some(mission_id)
                        && seen["objective"].as_u64() == Some(u64::from(landing.objective))
                        && seen["at_ms"].as_i64().unwrap_or(i64::MIN) > landing.at_ms
                })
                .max_by_key(|seen| {
                    (
                        seen["at_ms"].as_i64().unwrap_or(i64::MIN),
                        seen["event"].as_i64().unwrap_or(i64::MIN),
                    )
                });
            match newest {
                Some(seen) => json!({
                    "objective": landing.objective,
                    "result": seen["result"],
                    "by": seen["by"],
                    "how": cut(&seen["how"]),
                    "at_ms": seen["at_ms"],
                    "event": seen["event"],
                }),
                None => json!({
                    "objective": landing.objective,
                    "result": "none",
                    "by": Value::Null,
                    "how": Value::Null,
                    "at_ms": Value::Null,
                    "event": Value::Null,
                }),
            }
        })
        .collect()
}

/// The gaps between a capability and its objectives: one it names but the
/// backlog does not hold, one never landed, one landed but never verified,
/// one whose verification failed. No percentages: a gap names what is
/// missing.
pub(super) fn landing_gaps(
    spec: &Spec,
    present: &BTreeSet<u32>,
    landed: &BTreeMap<u32, Landing>,
    unverified: &[u32],
    checks: &[Value],
) -> Vec<Value> {
    let mut gaps = Vec::new();
    if spec.objectives.is_empty() {
        gaps.push(json!({"kind": "no_objective",
                         "detail": "the capability names no objective"}));
    }
    let missing: Vec<u32> = spec
        .objectives
        .iter()
        .copied()
        .filter(|number| !present.contains(number))
        .collect();
    if !missing.is_empty() {
        gaps.push(json!({"kind": "objective_missing", "objectives": missing,
                         "detail": "named by the mapping, absent from the mission's backlog"}));
    }
    let unlanded: Vec<u32> = present
        .iter()
        .copied()
        .filter(|number| !landed.contains_key(number))
        .collect();
    if !unlanded.is_empty() {
        gaps.push(json!({"kind": "not_landed", "objectives": unlanded}));
    }
    let failed: Vec<u32> = checks
        .iter()
        .filter(|check| check["result"] == "fail")
        .filter_map(|check| u32::try_from(check["objective"].as_u64()?).ok())
        .collect();
    if !failed.is_empty() {
        gaps.push(json!({"kind": "verification_failed", "objectives": failed}));
    }
    let open: Vec<u32> = unverified
        .iter()
        .copied()
        .filter(|number| !failed.contains(number))
        .collect();
    if !open.is_empty() {
        gaps.push(json!({"kind": "unverified", "objectives": open}));
    }
    gaps
}

/// Whether the capability's provenance names a task: a native task or an
/// external one (a slice, a lead's assignment). Its work was assigned, even
/// when no task of the mission names its objectives.
pub(super) fn names_a_task(spec: &Spec) -> bool {
    spec.sources.iter().any(|source| {
        matches!(source.native, Some(Native::Task(_))) || source.kind == "external-task"
    })
}

/// The gaps between a landing and a running product: a mission Spawn's own
/// deploy does not ship (live is not observable), or one it does and the
/// landing is not in a successful deploy yet. `no_task`: no task of the
/// mission names the capability's objectives and its provenance names none
/// ([`names_a_task`]).
pub(super) fn delivery_gaps(
    state: &str,
    landed: &BTreeMap<u32, Landing>,
    file_landing: Option<FileLanding<'_>>,
    anchor: Option<&Value>,
    shipped: bool,
    no_task: bool,
) -> Vec<Value> {
    let mut gaps = Vec::new();
    if state == "planned" && no_task {
        gaps.push(json!({"kind": "no_task",
                         "detail": "no task has ever been assigned for it"}));
    }
    if state == "planned" {
        return gaps;
    }
    if !shipped {
        gaps.push(json!({"kind": "live_not_observable",
                         "detail": "no deploy ships this mission's source"}));
        return gaps;
    }
    let Some(anchor) = anchor else {
        gaps.push(json!({"kind": "no_deploy_record",
                         "detail": "no deploy.finished has been recorded"}));
        return gaps;
    };
    let at = anchor["at_ms"].as_i64().unwrap_or(i64::MAX);
    let waiting: Vec<u32> = landed
        .values()
        .filter(|landing| landing.at_ms >= at)
        .map(|landing| landing.objective)
        .collect();
    if !waiting.is_empty() {
        gaps.push(json!({"kind": "not_deployed", "objectives": waiting,
                         "detail": "landed after the newest successful deploy"}));
    }
    if let Some(landing) = file_landing.filter(|landing| landing.at_ms() >= at) {
        gaps.push(landing.not_deployed_gap());
    }
    gaps
}

/// An accepted task of a mission without a gate never lands: its work is
/// closed, and the map says so rather than counting it implemented.
pub(super) fn accepted_gaps(spec: &Spec, mission: &Value) -> Vec<Value> {
    if !mission["gate"].is_null() {
        return Vec::new();
    }
    let accepted = mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|task| unmatched_accepted(spec, task));
    if accepted {
        vec![json!({"kind": "accepted_without_landing",
                    "detail": "the mission has no gate: an accepted task never lands"})]
    } else {
        Vec::new()
    }
}

/// An accepted task of a mission without a gate: its work is closed, not
/// landed, and the map says so rather than counting it implemented.
fn unmatched_accepted(spec: &Spec, task: &Value) -> bool {
    named(spec, &task["objective"]) && task["state"] == "accepted"
}
