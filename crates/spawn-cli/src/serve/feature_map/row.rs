//! One capability's row ([`derive()`]): its four-state verdict, evidence, owner,
//! gaps and blocker, and an owner landing's part in it.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::serve::task_in_flight;

use super::evidence::{blocked_of, evidence_of, task_key};
use super::model::{Facts, Spec};
use super::owner_landings::{GatedFileLanding, is_documentation_only_path};
use super::shipped::shipped_by_deploy;
use super::source_rows::{push_source, sources_json};
use super::stages::{accepted_gaps, checks_of, delivery_gaps, landing_gaps, landings_of, named};
use super::values::{cut, first_line, short, text};

/// One capability's row: its four-state verdict, evidence, owner, gaps and
/// blocker.
#[allow(clippy::too_many_lines)] // the row fields, each read from the facts above
pub(super) fn derive(spec: &Spec, mission: &Value, facts: &Facts) -> Value {
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let gated = !mission["gate"].is_null();
    let rows: Vec<&Value> = mission["objectives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|objective| named(spec, &objective["id"]))
        .collect();
    let present: BTreeSet<u32> = rows
        .iter()
        .filter_map(|objective| u32::try_from(objective["id"].as_u64()?).ok())
        .collect();
    let missing: Vec<u32> = spec
        .objectives
        .iter()
        .copied()
        .filter(|number| !present.contains(number))
        .collect();
    let tasks: Vec<&Value> = mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|task| named(spec, &task["objective"]))
        .collect();
    let landed = landings_of(spec, mission, facts);
    let newest_landing = landed.values().max_by_key(|landing| landing.at_ms);
    let checks = checks_of(&landed, mission_id, facts);
    // The lowest state among the capability's objectives: a capability is
    // only implemented when every objective it names has landed, so a live
    // sibling never lifts a never-landed one. Verified and live inherit
    // this, and a landed objective without a pass holds the capability at
    // implemented.
    let objectives_landed = !spec.objectives.is_empty()
        && spec
            .objectives
            .iter()
            .all(|objective| landed.contains_key(objective));
    // A capability that names no objective is implemented by a gated owner
    // landing of one of its deliverable files, and never verified by it: no
    // objective's verification exists to say so.
    let owner_landing = owner_landing_of(spec, mission_id, facts);
    let implemented = objectives_landed || owner_landing.is_some();
    let verified = objectives_landed && checks.iter().all(|check| check["result"] == "pass");
    let unverified: Vec<u32> = checks
        .iter()
        .filter(|check| check["result"] != "pass")
        .filter_map(|check| u32::try_from(check["objective"].as_u64()?).ok())
        .collect();
    let anchor = facts.anchor;
    let shipped = shipped_by_deploy(mission);
    let newest_landing_at_ms = owner_landing.map_or_else(
        || newest_landing.map(|landing| landing.at_ms),
        |landing| Some(landing.at_ms),
    );
    let live = implemented
        && shipped
        && anchor.is_some_and(|anchor| {
            anchor["at_ms"].as_i64().unwrap_or(i64::MAX) > newest_landing_at_ms.unwrap_or(i64::MIN)
        });
    let state = if live {
        "live"
    } else if verified {
        "verified"
    } else if implemented {
        "implemented"
    } else {
        "planned"
    };
    let newest_in_flight = tasks
        .iter()
        .copied()
        .filter(|task| task_in_flight(task, gated))
        .max_by_key(|task| task_key(task));
    let newest_task = tasks.iter().copied().max_by_key(|task| task_key(task));
    let blocker = blocked_of(
        state,
        mission_id,
        gated,
        newest_in_flight,
        newest_task,
        facts,
    );
    let mut gaps = match owner_landing {
        Some(landing) => vec![owner_landing_gap(landing)],
        None => landing_gaps(spec, &present, &landed, &unverified, &checks),
    };
    gaps.extend(delivery_gaps(
        state,
        &landed,
        owner_landing,
        anchor,
        shipped,
        tasks.is_empty(),
    ));
    gaps.extend(accepted_gaps(spec, mission));
    let complete = live && verified && missing.is_empty() && landed.len() == spec.objectives.len();
    let mut sources = sources_json(
        spec,
        mission,
        &rows,
        &tasks,
        &checks,
        live.then_some(anchor).flatten(),
        facts,
    );
    let mut evidence = evidence_of(
        &landed,
        &checks,
        newest_landing,
        anchor,
        facts.deployments.first(),
        &tasks,
        live,
    );
    if let Some(landing) = owner_landing {
        with_owner_landing(&mut sources, &mut evidence, landing);
    }
    json!({
        "id": spec.id,
        "title": spec.title,
        "summary": spec.summary,
        "parent": spec.parent,
        "kind": spec.kind,
        "tags": spec.tags,
        "files": spec.files,
        "relations": spec.relations.iter().map(|rel| json!({
            "kind": rel.kind,
            "target": rel.target,
            "label": rel.label,
        })).collect::<Vec<_>>(),
        "state": state,
        // `planned` is `!implemented`, no evidence of its own: written for
        // spawn-android's inspector, which reads it (the web derives it).
        // The other three are separate evidence, not synonyms: a live
        // capability can be unverified, and says so.
        "planned": !implemented,
        "implemented": implemented,
        "verified": verified,
        "live": live,
        "complete": complete,
        "objectives": spec.objectives,
        "objective_rows": rows.iter().map(|row| json!({
            "id": row["id"], "title": row["title"], "status": row["status"]})).collect::<Vec<_>>(),
        "sources": sources,
        "owner": newest_in_flight.map_or(Value::Null, owner_json),
        "last_owner": newest_task.map_or(Value::Null, owner_json),
        "unowned": state != "live" && newest_in_flight.is_none(),
        "blocked": blocker,
        "gaps": gaps,
        "evidence": evidence,
    })
}

/// The newest gated owner landing of a capability that names no objective:
/// over its deliverable (non-documentation) files, in its mission's
/// [`Facts::owner_file_landings`]. A domain (rolled up from its children,
/// [`roll_up_domains`](super::rollup::roll_up_domains)), a research initiative (research, not a
/// deliverable) and a capability of documentation only have none.
fn owner_landing_of<'a>(
    spec: &Spec,
    mission_id: i64,
    facts: &Facts<'a>,
) -> Option<&'a GatedFileLanding> {
    if !spec.objectives.is_empty() || spec.kind == "domain" || spec.kind == "research-initiative" {
        return None;
    }
    let landings = facts.owner_file_landings.get(&mission_id)?;
    spec.files
        .iter()
        .filter(|path| !is_documentation_only_path(path))
        .filter_map(|path| landings.get(path))
        .max_by_key(|landing| (landing.at_ms, landing.event))
}

/// The honest gap of an owner-landed capability: it passed the gate, and no
/// objective's verification says anybody checked it.
fn owner_landing_gap(landing: &GatedFileLanding) -> Value {
    let commit = short(&json!(landing.commit));
    let request = landing
        .request
        .map_or_else(String::new, |request| format!(" (request {request})"));
    json!({
        "kind": "unverified",
        "objectives": [],
        "detail": format!(
            "last changed by gated owner landing {commit}{request}; no objective verification is recorded for it"
        ),
    })
}

/// Add an owner landing's evidence and provenance: the landing beside the
/// objective landings, its time as the newest, and the landing record and
/// its commit as linked sources.
fn with_owner_landing(sources: &mut Vec<Value>, evidence: &mut Value, landing: &GatedFileLanding) {
    let commit = short(&json!(landing.commit));
    let mut seen: BTreeSet<String> = sources
        .iter()
        .map(|source| text(&source["ref"]).to_string())
        .collect();
    push_source(
        sources,
        &mut seen,
        json!({
            "kind": "owner-landing",
            "ref": format!("owner-landing:{}", landing.event),
            "url": Value::Null,
            "title": landing.reason.as_deref().map_or_else(
                || format!("gated owner landing {commit}"),
                |reason| format!("gated owner landing {commit}: {}", first_line(reason)),
            ),
            "native": true,
            "linked": true,
        }),
    );
    push_source(
        sources,
        &mut seen,
        json!({
            "kind": "commit",
            "ref": format!("commit:{}", landing.commit),
            "url": Value::Null,
            "title": format!("landed by gated owner landing (event {})", landing.event),
            "native": false,
            "linked": true,
        }),
    );
    if let Some(fields) = evidence.as_object_mut() {
        if let Some(landings) = fields.get_mut("landings").and_then(Value::as_array_mut) {
            landings.push(json!({
                "kind": "owner_landing",
                "objective": Value::Null,
                "task": Value::Null,
                "event": landing.event,
                "at_ms": landing.at_ms,
                "commit": landing.commit,
                "base": Value::Null,
                "request": landing.request,
                "reason": landing.reason.as_deref().map_or(Value::Null, |reason| cut(&json!(reason))),
            }));
        }
        fields.insert("newest_landing_at_ms".to_string(), json!(landing.at_ms));
    }
}

fn owner_json(task: &Value) -> Value {
    json!({
        "task": task["id"],
        "agent_id": task["agent_id"],
        "session_id": task["session_id"],
        "kind": task["kind"],
        "state": task["state"],
        "since_ms": task["updated_at_ms"],
    })
}
