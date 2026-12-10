//! **A check the gate cannot run.** An objective whose feature's
//! `verification.check` names a script its mission's gate lacks
//! ([`gate_gap`]: `<name>.sh`, `check-<name>.sh`, `check-tests.sh`) could
//! never land: the gate's attestation would lack the evidence on every run,
//! each a host fault until the aborts halt the mission (`langlogic`'s
//! objectives 103 to 107, 2026-12). So it is never assigned ([`hold`]), its
//! task in flight yields, counted as no failed attempt and no halt
//! ([`yields`]), one already reported is sent back unjudged by the
//! integrator ([`contract_gap`]), and the frontier planner repairs it
//! (`frontier::executable`). `spawn features check --gate` refuses such a
//! backlog before it lands ([`problem`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spawn_core::coord::Acceptance;
use spawn_core::feature_coverage::FeatureRegistry;
use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use super::{
    Landing, Mission, Task, Yield, acceptance_from_feature_check, assignable,
    load_feature_registry_bytes,
};

/// The gate script `task`'s feature's `verification.check` needs that the
/// gate directory `gate` lacks ([`crate::gate::missing_script`]): none for
/// an objective without a feature or a verification, which no gate judges
/// by contract.
pub(crate) fn gate_gap(task: &Task, registry: &FeatureRegistry, gate: &Path) -> Option<String> {
    let feature = task.feature.as_deref()?.trim();
    let node = registry.features.iter().find(|node| node.id == feature)?;
    let acceptance = acceptance_from_feature_check(&node.verification()?.check).ok()?;
    crate::gate::missing_script(gate, &acceptance)
}

/// The gate script task `task`'s held contract accepts on that the gate
/// directory `gate` lacks: the integrator sends such a task back unjudged.
/// None for a task with no contract.
pub(crate) fn contract_gap(
    store: &PostgresStore,
    task: i64,
    gate: &Path,
) -> Result<Option<String>, String> {
    let held = store
        .task_contract_held(task)
        .map_err(|error| error.to_string())?;
    let acceptance = held.map(|held| held.contract.acceptance.into_inner());
    let missing = |item: &Acceptance| crate::gate::missing_script(gate, item);
    Ok(acceptance.and_then(|items| items.iter().find_map(missing)))
}

/// `backlog_problems`' problem for `task` given a `gate`: the script its
/// check needs, and the scripts the gate holds.
pub(super) fn problem(
    task: &Task,
    registry: &FeatureRegistry,
    gate: Option<&Path>,
) -> Option<String> {
    let gate = gate?;
    let script = gate_gap(task, registry, gate)?;
    let held = crate::gate::scenario_names(gate).unwrap_or_default();
    let held = if held.is_empty() {
        "none".to_string()
    } else {
        held.join(" ")
    };
    Some(format!(
        "its feature's `verification.check` needs gate script {script}, which gate {} lacks \
         (it holds: {held})",
        gate.display()
    ))
}

/// The objectives of `backlog` the fleet may be given whose check
/// `mission`'s gate lacks ([`gate_gap`], against the registry at the
/// source's main), each with the missing script.
pub(super) fn of(
    mission: &Mission,
    root: Option<&Path>,
    backlog: &[Task],
) -> BTreeMap<u32, String> {
    let featured = backlog.iter().any(|task| task.feature.is_some());
    let registry = mission.source.as_deref().filter(|_| featured);
    let registry = registry.and_then(|source| load_feature_registry_bytes(source, root).ok());
    let registry = registry.and_then(|(bytes, _)| serde_json::from_slice(&bytes).ok());
    let Some(registry) = registry else {
        return BTreeMap::new();
    };
    let gate = Path::new(&mission.gate);
    let gap = |task: &Task| Some((task.id, gate_gap(task, &registry, gate)?));
    let fleets = backlog.iter().filter(|task| !task.owner_judged);
    fleets.filter_map(gap).collect()
}

/// Whether `task` is being worked (assigned, delivered, or sent back to
/// revise) and not in `settled`: a task that may yield its slot.
pub(super) fn worked(task: &crate::integrate::Task, settled: &BTreeSet<i64>) -> bool {
    matches!(
        task.state,
        TaskState::Assigned | TaskState::Delivered | TaskState::Revise
    ) && !settled.contains(&task.id)
}

/// The yields of a pass: each task being worked ([`worked`]) whose
/// objective is in `gaps`, whatever its attempts (no gate run could accept
/// it), then the attempts' yields (`by_attempts`) of the other tasks.
pub(super) fn yields(
    mission: &Mission,
    gaps: &BTreeMap<u32, String>,
    settled: &BTreeSet<i64>,
    by_attempts: Vec<Yield>,
) -> Vec<Yield> {
    let gap = |task: &crate::integrate::Task| {
        let objective = task.objective?;
        let script = gaps.get(&objective)?.clone();
        let (failures, rejections) = (Vec::new(), None);
        Some(Yield {
            task: task.id,
            objective,
            failures,
            rejections,
            gate_missing: Some(script),
        })
    };
    let worked = mission.tasks.iter().filter(|task| worked(task, settled));
    let mut slots: Vec<Yield> = worked.filter_map(gap).collect();
    let gated: BTreeSet<i64> = slots.iter().map(|slot| slot.task).collect();
    slots.extend(
        by_attempts
            .into_iter()
            .filter(|slot| !gated.contains(&slot.task)),
    );
    slots
}

/// The yield's line for a task whose objective's check the gate lacks.
pub(super) fn reason(objective: u32, task: i64, script: &str) -> String {
    format!(
        "objective {objective}'s check needs gate script {script}, which the mission's gate \
         lacks: task #{task} yields its slot until the frontier planner repairs the objective, \
         its work set aside"
    )
}

/// Hold the objectives in `gaps` (never assigned), saying which open ones.
pub(super) fn hold(
    mission: &Mission,
    gaps: &BTreeMap<u32, String>,
    backlog: &[Task],
    landings: &[Landing],
    held: &mut BTreeSet<u32>,
) {
    let open = |id: &u32| {
        backlog
            .iter()
            .any(|t| t.id == *id && assignable(t, landings))
    };
    let open: Vec<_> = gaps.iter().filter(|(id, _)| open(id)).collect();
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
