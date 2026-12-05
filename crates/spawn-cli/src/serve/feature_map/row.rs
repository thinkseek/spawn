//! One capability's row ([`derive()`]): its four-state verdict, evidence, owner,
//! gaps and blocker, and a file landing's part in it
//! ([`file_landing_of`](super::file_landing::file_landing_of)).

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::serve::task_in_flight;

use super::evidence::{blocked_of, evidence_of, task_key};
use super::file_landing::file_landing_of;
use super::model::{Facts, Spec};
use super::shipped::shipped_by_deploy;
use super::source_rows::sources_json;
use super::stages::{
    accepted_gaps, checks_of, delivery_gaps, landing_gaps, landings_of, named, names_a_task,
};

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
    // A capability that names no objective is implemented by the newest
    // landing of its deliverable files (a gated owner landing, or a
    // first-parent commit of main from the release's landings), and never
    // verified by it: no objective's verification exists to say so.
    let file_landing = file_landing_of(spec, mission_id, facts);
    let implemented = objectives_landed || file_landing.is_some();
    let verified = objectives_landed && checks.iter().all(|check| check["result"] == "pass");
    let unverified: Vec<u32> = checks
        .iter()
        .filter(|check| check["result"] != "pass")
        .filter_map(|check| u32::try_from(check["objective"].as_u64()?).ok())
        .collect();
    let anchor = facts.anchor;
    let shipped = shipped_by_deploy(mission);
    let newest_landing_at_ms = file_landing.map_or_else(
        || newest_landing.map(|landing| landing.at_ms),
        |landing| Some(landing.at_ms()),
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
    // #414's mission-level blocker provenance (stale main_red filtering)
    // takes the whole mission value; #354 routes the file landing through the
    // unified `FileLanding` (gated owner landing or main first-parent commit).
    let blocker = blocked_of(state, mission, gated, newest_in_flight, newest_task, facts);
    let mut gaps = match file_landing {
        Some(landing) => vec![landing.unverified_gap()],
        None => landing_gaps(spec, &present, &landed, &unverified, &checks),
    };
    gaps.extend(delivery_gaps(
        state,
        &landed,
        file_landing,
        anchor,
        shipped,
        tasks.is_empty() && !names_a_task(spec),
    ));
    gaps.extend(accepted_gaps(spec, mission));
    let complete = live && verified && missing.is_empty() && landed.len() == spec.objectives.len();
    // Where the capability sits in the work, apart from how far its evidence
    // got (`state` above): a task in flight is iterating it now; verified, with
    // nothing in flight and nothing blocking it, it is stable; otherwise it
    // still wants verification or work.
    let iteration = if newest_in_flight.is_some() {
        "iterating"
    } else if verified && blocker.is_null() {
        "stable"
    } else {
        "pending"
    };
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
    if let Some(landing) = file_landing {
        landing.add_to(&mut sources, &mut evidence);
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
        "iteration": iteration,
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
