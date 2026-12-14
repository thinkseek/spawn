//! Gate-gap detection: hold/yield objectives whose verification check script is absent from the mission gate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spawn_core::feature_coverage::FeatureRegistry;
use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use super::{
    Landing, Mission, Task, Yield, acceptance_from_feature_check, assignable,
    load_feature_registry_bytes,
};

pub(crate) fn gate_gap(task: &Task, registry: &FeatureRegistry, gate: &Path) -> Option<String> {
    let fid = task.feature.as_deref()?.trim();
    let node = registry.features.iter().find(|n| n.id == fid)?;
    crate::gate::missing_script(
        gate,
        &acceptance_from_feature_check(&node.verification()?.check).ok()?,
    )
}

pub(crate) fn contract_gap(
    store: &PostgresStore,
    task: i64,
    gate: &Path,
) -> Result<Option<String>, String> {
    let held = store.task_contract_held(task).map_err(|e| e.to_string())?;
    Ok(held.and_then(|h| {
        h.contract
            .acceptance
            .into_inner()
            .iter()
            .find_map(|a| crate::gate::missing_script(gate, a))
    }))
}

pub(super) fn problem(
    task: &Task,
    registry: &FeatureRegistry,
    gate: Option<&Path>,
) -> Option<String> {
    let gate = gate?;
    let script = gate_gap(task, registry, gate)?;
    let held = crate::gate::scenario_names(gate).unwrap_or_default();
    let list = if held.is_empty() {
        "none".to_string()
    } else {
        held.join(" ")
    };
    Some(format!(
        "its feature's `verification.check` needs gate script {script}, which gate {} lacks (it holds: {list})",
        gate.display()
    ))
}

pub(super) fn of(
    mission: &Mission,
    root: Option<&Path>,
    backlog: &[Task],
) -> BTreeMap<u32, String> {
    let reg = mission
        .source
        .as_deref()
        .filter(|_| backlog.iter().any(|t| t.feature.is_some()))
        .and_then(|s| load_feature_registry_bytes(s, root).ok())
        .and_then(|(b, _)| serde_json::from_slice::<FeatureRegistry>(&b).ok());
    let Some(reg) = reg else {
        return BTreeMap::new();
    };
    let gate = Path::new(&mission.gate);
    backlog
        .iter()
        .filter(|t| !t.owner_judged)
        .filter_map(|t| Some((t.id, gate_gap(t, &reg, gate)?)))
        .collect()
}

pub(super) fn worked(task: &crate::integrate::Task, settled: &BTreeSet<i64>) -> bool {
    matches!(
        task.state,
        TaskState::Assigned | TaskState::Delivered | TaskState::Revise
    ) && !settled.contains(&task.id)
}

pub(super) fn yields(
    mission: &Mission,
    gaps: &BTreeMap<u32, String>,
    settled: &BTreeSet<i64>,
    by_attempts: Vec<Yield>,
) -> Vec<Yield> {
    let mut slots: Vec<Yield> = mission
        .tasks
        .iter()
        .filter(|t| worked(t, settled))
        .filter_map(|t| {
            let obj = t.objective?;
            Some(Yield {
                task: t.id,
                objective: obj,
                failures: Vec::new(),
                rejections: None,
                gate_missing: Some(gaps.get(&obj)?.clone()),
            })
        })
        .collect();
    let gated: BTreeSet<i64> = slots.iter().map(|s| s.task).collect();
    slots.extend(by_attempts.into_iter().filter(|s| !gated.contains(&s.task)));
    slots
}

pub(super) fn reason(objective: u32, task: i64, script: &str) -> String {
    format!(
        "objective {objective}'s check needs gate script {script}, which the mission's gate lacks: task #{task} yields its slot until the frontier planner repairs the objective, its work set aside"
    )
}

pub(super) fn hold(
    mission: &Mission,
    gaps: &BTreeMap<u32, String>,
    backlog: &[Task],
    landings: &[Landing],
    held: &mut BTreeSet<u32>,
) {
    let open: Vec<_> = gaps
        .iter()
        .filter(|&(&id, _)| {
            backlog
                .iter()
                .any(|t| t.id == id && assignable(t, landings))
        })
        .collect();
    if !open.is_empty() {
        println!(
            "integrate: mission {}: objectives held, their check missing from gate {}: {open:?}",
            mission.id, mission.gate
        );
    }
    held.extend(gaps.keys());
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::super::tests::{ObjectiveFixture, sample_feature_registry};
    use super::super::{FEATURE_BACKLOGS, FeatureRegistry, Outcome, assign_next, backlog_problems};
    use super::contract_gap;

    /// Given a gate, a backlog objective whose check it lacks is a problem
    /// naming the script and what the gate holds; held, it is none, and an
    /// owner-judged objective never is one.
    #[test]
    fn backlog_problems_name_a_check_the_gate_lacks() {
        let dir = std::env::temp_dir().join(format!("spawn-gate-gaps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let registry: FeatureRegistry =
            serde_json::from_value(sample_feature_registry()).expect("registry");
        let (core, gate) = (dir.join(FEATURE_BACKLOGS).join("core"), dir.join("gate"));
        for made in [&core, &gate, &dir.join("crates/demo/src")] {
            std::fs::create_dir_all(made).expect("dir");
        }
        std::fs::write(dir.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
        std::fs::write(gate.join("check-features.sh"), "#!/bin/sh\n").expect("check");
        for (id, owner) in [(1, false), (2, true)] {
            let objective = json!({"id": id, "title": "t", "prompt": "p",
                                   "feature": "cap-defined", "owner_judged": owner});
            let file = core.join(format!("{id:03}.json"));
            std::fs::write(file, objective.to_string()).expect("objective");
        }
        assert!(backlog_problems(&dir, &registry, None).is_empty());
        let problems = backlog_problems(&dir, &registry, Some(&gate)).join("\n");
        let _ = std::fs::write(gate.join("check-clippy.sh"), "#!/bin/sh\n");
        let held = backlog_problems(&dir, &registry, Some(&gate));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            problems.contains(
                "objective 1: its feature's `verification.check` needs gate script \
                 check-clippy.sh"
            ) && problems.contains("(it holds: check-features.sh)"),
            "{problems}"
        );
        assert!(
            !problems.contains("objective 2"),
            "owner-judged: {problems}"
        );
        assert!(held.is_empty(), "{held:?}");
    }

    /// An objective whose feature's check the mission's gate lacks is never
    /// assigned; the gate holding it, it is. Its task in flight when the
    /// script goes is named by the integrator's guard and yields at the next
    /// pass, naming the script, as no failed attempt, nothing else assigned.
    #[test]
    fn an_objective_whose_check_the_gate_lacks_is_held_and_its_task_yields() {
        let fix = ObjectiveFixture::new("obj_gate_gap", &sample_feature_registry());
        let objective =
            json!({"id": 1, "title": "Deliver", "prompt": "Do it.", "feature": "cap-defined"});
        fix.write_objective("001.json", &objective);
        let (none, gate) = (BTreeSet::new(), fix.dir.join("gate"));
        let root = Some(fix.ws_root.as_path());
        let assign = || assign_next(&fix.store, root, &fix.mission_snapshot(), &none);
        let check = gate.join("check-clippy.sh");
        std::fs::remove_file(&check).expect("no check");
        assert!(assign().expect("nothing assignable").is_empty());
        assert_eq!(fix.task_count(), 0);
        std::fs::write(&check, "#!/bin/sh\n").expect("check");
        let task = assign().expect("assigned")[0];
        assert_eq!(contract_gap(&fix.store, task, &gate).expect("q"), None);
        std::fs::remove_file(&check).expect("no check");
        let gap = contract_gap(&fix.store, task, &gate).expect("q");
        assert_eq!(gap.as_deref(), Some("check-clippy.sh"));
        assert!(assign().expect("yielded, nothing assigned").is_empty());
        assert_eq!(fix.task_count(), 1);
        let mut client =
            postgres::Client::connect(fix.schema.url(), postgres::NoTls).expect("admin");
        let path = format!("set search_path to {}", fix.schema.name());
        client.batch_execute(&path).expect("search path");
        let sql = "select state from mission_tasks where id = $1";
        let row = client.query_one(sql, &[&task]).expect("state");
        assert_eq!(row.get::<_, String>(0), "cancelled");
        let outcomes = fix.store.objective_outcomes(fix.mission_id).expect("q");
        let outcomes: Vec<Outcome> = serde_json::from_value(outcomes).expect("outcomes");
        let yielded = outcomes.iter().find(|outcome| outcome.is_yield());
        let yielded = yielded.expect("a yield");
        assert!(yielded.failure().is_none(), "no failed attempt");
        let reason = yielded.reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("gate script check-clippy.sh"),
            "{yielded:?}"
        );
    }
}
