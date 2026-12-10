use super::{
    ACTIVE_MEASURE, Attempts, Landing, Outcome, PriorWork, Task, attempt_limit, attempts, brief,
    choose, grading_text, holds, is_open, load_backlog, metric_lines, next_open, order_problems,
    overruns, recurring, workers, yields,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Agent grading classifies an objective by its own title and prompt
/// alone: the standing rules and an earlier task's report, which the
/// brief carries, would move the classifier whatever the objective
/// asks (a typo fix read as `l3` for a report's word about a migration).
#[test]
fn grading_classifies_the_objectives_own_text_not_its_brief() {
    use spawn_core::grading::{TaskDifficulty, classify_difficulty};
    let mut typo = objective(7, false);
    typo.title = "Typo".to_string();
    typo.prompt = "Fix the typo in README.md".to_string();
    assert_eq!(grading_text(&typo), "Typo\n\nFix the typo in README.md");
    assert_eq!(
        classify_difficulty(&grading_text(&typo)).difficulty,
        TaskDifficulty::L1
    );
    let prior = [PriorWork {
        task: 3,
        outcome: Some("rejected".to_string()),
        reason: Some("the schema migration failed: ALTER TABLE on schema.sql".to_string()),
        commit: None,
        report: Some("Tried the SQL injection fix in the authentication path".to_string()),
    }];
    let whole = brief(&typo, None, &prior, &[], None);
    assert!(whole.contains("ALTER TABLE"), "{whole}");
    assert_ne!(
        classify_difficulty(&whole).difficulty,
        TaskDifficulty::L1,
        "the whole brief would not read as the typo fix it is"
    );
    let mut hard = objective(8, false);
    hard.prompt = "Harden authentication: stop the SQL injection".to_string();
    assert_eq!(
        classify_difficulty(&grading_text(&hard)).difficulty,
        TaskDifficulty::L3
    );
}

fn untried() -> BTreeMap<u32, Attempts> {
    BTreeMap::new()
}

fn objective(id: u32, recurring: bool) -> Task {
    Task::for_test(id, recurring)
}

fn landing(objective: u32, metric: Option<&str>) -> Landing {
    Landing {
        objective,
        metric: metric.map(str::to_string),
        retired: false,
    }
}

#[test]
fn the_lowest_open_objective_is_next() {
    let backlog = [objective(1, false), objective(2, true), objective(3, false)];
    assert_eq!(next_open(&backlog, &[]).map(|task| task.id), Some(1));
    let solved_one = [landing(1, None)];
    assert_eq!(
        next_open(&backlog, &solved_one).map(|task| task.id),
        Some(2)
    );
    let missed = [
        landing(
            2,
            Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
        ),
        landing(1, None),
    ];
    assert_eq!(next_open(&backlog, &missed).map(|task| task.id), Some(2));
    // Newest first: the latest landing decides.
    let met = [
        landing(
            2,
            Some("METRIC ingest_total_ns baseline=1200 candidate=1021"),
        ),
        landing(
            2,
            Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
        ),
        landing(1, None),
    ];
    assert_eq!(next_open(&backlog, &met).map(|task| task.id), Some(3));
    let all = [landing(3, None), met[0].clone(), landing(1, None)];
    assert!(next_open(&backlog, &all).is_none());
}

fn ids(tasks: &[&Task]) -> Vec<u32> {
    tasks.iter().map(|task| task.id).collect()
}

/// An overrun outcome: `task.over_budget` with the work it kept.
fn overrun_outcome(
    task: i64,
    objective: u32,
    continues: Option<i64>,
    commit: Option<&str>,
    diff: Option<&str>,
) -> Outcome {
    Outcome {
        kind: "task.over_budget".to_string(),
        objective,
        task,
        at_ms: Some(1_000),
        continues,
        chain: continues.map(|_| true),
        branch: Some(format!("spawn/agent_worker_objective_{task}")),
        commit: commit.map(str::to_string),
        diff: diff.map(str::to_string),
        tool_calls: Some(6),
        budget: Some(json!({"tool_calls": 5})),
        reason: Some("the task made more than 5 tool calls".to_string()),
        verdict: None,
        measure: None,
        yielded: None,
    }
}

/// The next task of an objective is told what it continues: the task,
/// the branch, the commit and that commit's diff stat, and that the work
/// is in its workspace to continue.
#[test]
fn a_continuation_is_told_the_task_the_branch_the_commit_and_its_diff() {
    let outcome = overrun_outcome(
        84,
        17,
        None,
        Some("d44c6011aa22bb33cc44dd55ee66ff7700112233"),
        Some(" big.txt | 120 ++++++\n 1 file changed, 120 insertions(+)"),
    );
    let overrun = overruns(&[outcome]).remove(&17).expect("the overrun");
    let text = brief(&objective(17, false), None, &[], &[], Some(&overrun));
    assert!(text.contains("continues task #84"), "{text}");
    assert!(
        text.contains("spawn/agent_worker_objective_84"),
        "the branch: {text}"
    );
    assert!(
        text.contains("d44c6011aa22bb33cc44dd55ee66ff7700112233"),
        "the commit: {text}"
    );
    assert!(text.contains("big.txt"), "the diff: {text}");
    assert!(text.contains("1 file changed, 120 insertions(+)"), "{text}");
    assert!(text.contains("continue it, do not redo it"), "{text}");
    assert!(text.contains("6 tool calls"), "{text}");
    assert!(text.contains("{\"tool_calls\":5}"), "the budget: {text}");
    // A push that failed is said so, and the branch is still named.
    let lost = Outcome {
        commit: None,
        diff: None,
        ..overrun_outcome(84, 17, None, None, None)
    };
    let lost = overruns(&[lost]).remove(&17).expect("the overrun");
    let text = brief(&objective(17, false), None, &[], &[], Some(&lost));
    assert!(text.contains("its push failed"), "{text}");
    assert!(text.contains("spawn/agent_worker_objective_84"), "{text}");
}

/// A second overrun in a chain holds its objective until the mission is
/// configured again; a first overrun holds nothing.
#[test]
fn a_second_overrun_holds_its_objective_until_a_configure() {
    let first = overrun_outcome(84, 17, None, Some("aa11bb22"), None);
    let second = overrun_outcome(87, 17, Some(84), Some("aa11bb22"), None);
    let outcomes = [first.clone(), second.clone()];
    let latest = overruns(&outcomes);
    let chain = latest.get(&17).expect("the latest overrun");
    assert_eq!(chain.task, 87, "the latest overrun is the continuation's");
    assert!(
        holds(chain, None),
        "a second overrun holds without a configure"
    );
    assert!(
        holds(chain, Some(1_000)),
        "a configure at the record's own time does not release it"
    );
    assert!(!holds(chain, Some(1_001)), "a newer configure releases it");
    let first = overruns(&[first]).remove(&17).expect("the first overrun");
    assert!(!holds(&first, None), "a first overrun holds nothing");
}

/// The first overrun of an objective is continued (not held); the
/// mission's next open objective takes the freed slot of a held one.
#[test]
fn the_next_open_objective_takes_the_slot_of_a_held_one() {
    let backlog = [objective(17, false), objective(18, false)];
    let first = overruns(&[overrun_outcome(84, 17, None, Some("aa11bb22"), None)]);
    let held: BTreeSet<u32> = first
        .iter()
        .filter(|(_, overrun)| holds(overrun, None))
        .map(|(id, _)| *id)
        .collect();
    assert!(held.is_empty(), "the first overrun is continued");
    let chained = overruns(&[overrun_outcome(87, 17, Some(84), Some("aa11bb22"), None)]);
    let held: BTreeSet<u32> = chained
        .iter()
        .filter(|(_, overrun)| holds(overrun, None))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(held, BTreeSet::from([17]));
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::new(),
            &untried(),
            &held,
            2
        )),
        vec![18],
        "the freed slot goes to the next open objective"
    );
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            2
        )),
        vec![17, 18],
        "without the hold, both are open"
    );
}

#[test]
fn free_slots_get_the_lowest_open_objectives_not_in_flight() {
    let backlog = [
        objective(1, false),
        objective(2, false),
        objective(3, false),
        objective(4, false),
    ];
    let none = BTreeSet::new();
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &none,
            &untried(),
            &BTreeSet::new(),
            3
        )),
        vec![1, 2, 3],
        "lowest first"
    );
    // Solved objectives and those in flight are skipped.
    let solved = [landing(1, None)];
    let flying = BTreeSet::from([2]);
    assert_eq!(
        ids(&choose(
            &backlog,
            &solved,
            &flying,
            &untried(),
            &BTreeSet::new(),
            3
        )),
        vec![3, 4]
    );
    // No free slot, nothing.
    assert!(choose(&backlog, &[], &none, &untried(), &BTreeSet::new(), 0).is_empty());
    // Fewer open objectives than slots: only those.
    let three_solved = [landing(1, None), landing(2, None), landing(3, None)];
    assert_eq!(
        ids(&choose(
            &backlog,
            &three_solved,
            &none,
            &untried(),
            &BTreeSet::new(),
            3
        )),
        vec![4]
    );
}

#[test]
fn a_recurring_objective_in_flight_is_not_chosen_twice() {
    let backlog = [objective(1, true), objective(2, false)];
    // Recurring and not met: open after every landing, but one task at a time.
    let missed = [landing(
        1,
        Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
    )];
    let none = BTreeSet::new();
    assert_eq!(
        ids(&choose(
            &backlog,
            &missed,
            &none,
            &untried(),
            &BTreeSet::new(),
            2
        )),
        vec![1, 2]
    );
    let flying = BTreeSet::from([1]);
    assert_eq!(
        ids(&choose(
            &backlog,
            &missed,
            &flying,
            &untried(),
            &BTreeSet::new(),
            2
        )),
        vec![2]
    );
}

#[test]
fn the_worker_limit_defaults_to_one() {
    assert_eq!(workers(&json!({"backlog": "/b", "resident": "r"})), 1);
    assert_eq!(
        workers(&json!({"backlog": "/b", "resident": "r", "workers": 3})),
        3
    );
    assert_eq!(workers(&json!({"workers": 0})), 1, "never below one");
}

#[test]
fn a_metric_line_is_read() {
    let metrics = metric_lines("METRIC ingest_total_ns baseline=1573 candidate=1021");
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].name, "ingest_total_ns");
    assert_eq!(metrics[0].baseline, Some(1573.0));
    assert_eq!(metrics[0].candidate, Some(1021.0));
}

#[test]
fn a_recurring_objective_needs_a_metric_and_a_target() {
    let dir = std::env::temp_dir().join(format!("spawn-backlog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let write = |body: &str| std::fs::write(dir.join("001.json"), body).expect("write");
    write(r#"{"id": 1, "prompt": "go faster", "recurring": true, "metric": "ns", "target": 900}"#);
    assert_eq!(load_backlog(&dir).expect("valid").len(), 1);
    write(r#"{"id": 1, "prompt": "go faster", "recurring": true, "metric": "ns"}"#);
    assert!(load_backlog(&dir).is_err(), "never met");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A directory that is gone (moved, renamed, deleted) is an error, not an
/// empty backlog: the feature map carries it as `backlog_error` instead
/// of rendering four empty columns as "no capabilities".
#[test]
fn a_backlog_directory_that_is_gone_is_an_error() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-backlog-gone-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let error = load_backlog(&dir).expect_err("a moved backlog is not empty");
    assert!(
        error.starts_with(&format!("read {}: ", dir.display())),
        "{error}"
    );
}

/// An outcome as the store gives it. A conflict's `merge` (how main went
/// into the workspace) is in the record but no longer read: no conflict
/// counts, however it merged.
fn outcome(kind: &str, objective: u32, verdict: Option<&str>, _merge: Option<&str>) -> Outcome {
    Outcome {
        kind: kind.to_string(),
        objective,
        task: 0,
        at_ms: None,
        continues: None,
        chain: None,
        branch: None,
        commit: None,
        diff: None,
        tool_calls: None,
        budget: None,
        reason: None,
        verdict: verdict.map(str::to_string),
        measure: None,
        yielded: None,
    }
}

/// An abort the active-time budget made, as `enforce_budget` records it.
fn active_abort(objective: u32) -> Outcome {
    let mut abort = outcome("task.aborted", objective, None, None);
    abort.measure = Some(ACTIVE_MEASURE.to_string());
    abort
}

fn gated(objective: u32, verdict: &str) -> Outcome {
    outcome("task.gated", objective, Some(verdict), None)
}

/// An objective mission with `workers` slots and these tasks in flight:
/// `(id, objective, state)`.
fn mission(workers: u32, tasks: &[(i64, u32, &str)]) -> crate::integrate::Mission {
    serde_json::from_value(json!({
        "id": 4, "gate": "/g", "accept": "gate",
        "objectives": {"backlog": "/b", "resident": "rsi", "workers": workers},
        "tasks": tasks.iter().map(|(id, objective, state)| json!({
            "id": id, "agent_id": format!("agent_worker_objective_{id}"),
            "session_id": format!("session_worker_objective_{id}"),
            "state": state, "objective": objective,
        })).collect::<Vec<_>>(),
    }))
    .expect("a mission")
}

/// Only evidence against the work counts: a rejection, an
/// incompatibility, an abort the active-time budget made. Main moving
/// (a conflict, however it was merged), an abort without a measure (the
/// old wall-clock budget's, the store's for a stale landing) and the
/// host's verdicts count for nothing; a yield or an acceptance starts
/// the count again.
#[test]
fn failed_attempts_are_evidence_against_the_work() {
    let outcomes = [
        gated(1, "rejected"),
        gated(1, "incompatible"),
        active_abort(1),
        // Main moved under the task: nothing, whatever the merge.
        outcome("task.gated", 1, Some("conflict"), Some("marked")),
        outcome("task.gated", 1, Some("conflict"), Some("unmarked")),
        outcome("task.gated", 1, Some("conflict"), Some("pending")),
        outcome("task.gated", 1, Some("conflict"), None),
        outcome("task.gated", 1, Some("conflict"), Some("not_mounted")),
        outcome("task.gated", 1, Some("conflict"), Some("busy")),
        outcome("task.gated", 1, Some("conflict"), Some("failed")),
        outcome("task.gated", 1, Some("conflict"), Some("merged")),
        // An abort no active-time measure made: nothing.
        outcome("task.aborted", 1, None, None),
        // The host's: nothing.
        gated(1, "no_room"),
        gated(1, "host_fault"),
        gated(1, "stale"),
        gated(1, "aborted"),
    ];
    let counted = attempts(&outcomes);
    assert_eq!(counted[&1].yields, 0);
    assert_eq!(
        counted[&1].failures,
        ["rejected", "incompatible", "aborted over budget"]
    );
    let after = attempts(&[
        gated(2, "rejected"),
        outcome("task.cancelled", 2, None, None),
        gated(2, "rejected"),
        gated(3, "rejected"),
        gated(3, "rejected"),
        gated(3, "accepted"),
        gated(3, "incompatible"),
    ]);
    assert_eq!(
        after[&2],
        Attempts {
            yields: 1,
            failures: vec!["rejected".to_string()]
        }
    );
    assert_eq!(
        after[&3].failures,
        ["incompatible"],
        "an acceptance ends the count"
    );
}

/// Fewest yields first, then fewest failed attempts, then the lowest id.
#[test]
fn free_slots_go_to_the_fewest_attempts() {
    let backlog: Vec<Task> = [19, 21, 23, 25, 26].map(|id| objective(id, false)).to_vec();
    let tried = attempts(&[
        gated(19, "rejected"),
        gated(19, "rejected"),
        outcome("task.cancelled", 19, None, None),
        gated(21, "rejected"),
        gated(23, "rejected"),
        gated(23, "rejected"),
    ]);
    let none = BTreeSet::new();
    assert_eq!(
        ids(&choose(&backlog, &[], &none, &tried, &BTreeSet::new(), 5)),
        vec![25, 26, 21, 23, 19]
    );
    assert_eq!(
        ids(&choose(&backlog, &[], &none, &tried, &BTreeSet::new(), 1)),
        vec![25]
    );
}

/// Three slots held by three objectives at the limit: the tasks being
/// worked again yield, and the others get the slots, 025 and 026 first.
/// A healthy objective (under the limit) and a reported task keep
/// theirs; a task under a gate or aborted this pass does not yield.
#[test]
fn objectives_at_the_limit_yield_their_slots() {
    let three = |objective| {
        [
            gated(objective, "rejected"),
            gated(objective, "incompatible"),
            active_abort(objective),
        ]
    };
    let outcomes: Vec<Outcome> = [three(19), three(21), three(23)].concat();
    let tried = attempts(&outcomes);
    let stuck = mission(
        3,
        &[
            (127, 19, "revise"),
            (106, 21, "delivered"),
            (160, 23, "assigned"),
        ],
    );
    let none = BTreeSet::new();
    let slots = yields(&stuck, &tried, 3, &none);
    assert_eq!(
        slots
            .iter()
            .map(|slot| (slot.task, slot.objective))
            .collect::<Vec<_>>(),
        [(127, 19), (106, 21), (160, 23)]
    );
    assert!(
        slots[0]
            .reason()
            .contains("objective 19 had 3 failed attempts")
    );
    assert!(slots[0].reason().contains("task #127 yields its slot"));
    // After the yields: every slot free, the others first.
    let mut after = tried.clone();
    for slot in &slots {
        let entry = after.entry(slot.objective).or_default();
        entry.yields += 1;
        entry.failures.clear();
    }
    let backlog: Vec<Task> = [19, 21, 23, 25, 26].map(|id| objective(id, false)).to_vec();
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::new(),
            &after,
            &BTreeSet::new(),
            3
        )),
        vec![25, 26, 19]
    );

    // Under the limit, reported, under a gate, aborted this pass: none yields.
    assert!(yields(&stuck, &tried, 4, &none).is_empty(), "healthy");
    let waiting = mission(
        3,
        &[
            (127, 19, "reported"),
            (106, 21, "landing"),
            (160, 23, "accepted"),
        ],
    );
    assert!(yields(&waiting, &tried, 3, &none).is_empty());
    assert!(yields(&stuck, &tried, 3, &BTreeSet::from([127, 106, 160])).is_empty());
    // An objective with no failures is untouched at any limit.
    let healthy = mission(1, &[(200, 30, "revise")]);
    assert!(yields(&healthy, &tried, 1, &none).is_empty());

    // Three gate rejections in a row, all objective 30's: it yields at
    // any limit, with the run in its record's reason; two do not, nor a
    // run that names another objective, nor its task under a gate.
    let mut rejected = mission(1, &[(200, 30, "revise")]);
    rejected.gate_rejections = 3;
    rejected.gate_rejection_objective = Some(30);
    let slots = yields(&rejected, &tried, 99, &none);
    assert_eq!(slots.len(), 1);
    assert_eq!((slots[0].task, slots[0].rejections), (200, Some(3)));
    assert!(
        slots[0]
            .reason()
            .starts_with("3 gate rejections in a row, all objective 30's tasks: task #200"),
        "{}",
        slots[0].reason()
    );
    assert!(yields(&rejected, &tried, 99, &BTreeSet::from([200])).is_empty());
    rejected.gate_rejections = 2;
    assert!(yields(&rejected, &tried, 99, &none).is_empty(), "two");
    rejected.gate_rejections = 3;
    rejected.gate_rejection_objective = Some(31);
    assert!(
        yields(&rejected, &tried, 99, &none).is_empty(),
        "another's run"
    );
}

/// Mission 4 as the live log had it at 2026-11-07 23:05:46, when task
/// 113 (objective 023) was aborted over budget: every gate verdict,
/// abort and yield of its objective tasks until then (read-only, the
/// store's objective outcomes). Then, 127 (019) and 106 (021) were
/// reported, and the old rule gave the freed slot to 023 again (task
/// 160, five seconds later). Now neither reported task yields (106 went
/// on to land, 127 to be accepted), and the slot goes to 025: 023 has a
/// failed attempt (113's rejection; its conflicts were main moving) and
/// 025 none.
#[test]
fn mission_4_at_23_05_assigns_objective_25() {
    let outcomes: Vec<Outcome> = serde_json::from_str(include_str!(
        "../tests/data/mission-4-outcomes-2026-11-07T23-05-46.json"
    ))
    .expect("the outcomes");
    let tried = attempts(&outcomes);
    assert_eq!(tried[&19].failures, ["incompatible"]);
    assert_eq!(tried[&21].failures, ["rejected"]);
    assert_eq!(tried[&23].failures, ["rejected"]);
    let after_abort = mission(3, &[(127, 19, "reported"), (106, 21, "reported")]);
    let none = BTreeSet::new();
    assert!(yields(&after_abort, &tried, attempt_limit(None), &none).is_empty());
    // The deployed backlog then: open are 019, 021, 023, 025-034.
    let backlog: Vec<Task> = [19, 21, 23, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34]
        .map(|id| objective(id, false))
        .to_vec();
    let flying = BTreeSet::from([19, 21]);
    assert_eq!(
        ids(&choose(&backlog, &[], &flying, &tried, &BTreeSet::new(), 1)),
        vec![25]
    );
    // Had 127 been sent back to revise, it would keep its slot too: one
    // failed attempt (the old rule counted seven and yielded it).
    let sent_back = mission(3, &[(127, 19, "revise"), (106, 21, "reported")]);
    assert!(yields(&sent_back, &tried, attempt_limit(None), &none).is_empty());
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::from([21]),
            &tried,
            &BTreeSet::new(),
            2
        )),
        vec![25, 26]
    );
}

/// Mission 4 as the live log had it at 2026-11-08 04:47:05, right after
/// the owner batch deployed: every outcome of its objective tasks up to
/// task 167's conflict (seq 1027), without the yield of 166 (seq 1025)
/// that the old rule made then (read-only, the store's objective
/// outcomes). The old rule set aside 166 (objective 025: "aborted over
/// budget, rejected, conflict") and 167 (023: "conflict, conflict,
/// conflict, rejected, aborted over budget, aborted over budget,
/// conflict"), both reviewed and passing. The aborts were the old
/// budget's (113 by the wall clock at 23:05, 160 and 164 at 300 tool
/// calls), recorded without a measure, and the conflicts were main
/// moving. Now each has one failed attempt, its rejection, and neither
/// yields.
#[test]
fn mission_4_at_04_47_sets_aside_neither_166_nor_167() {
    let outcomes: Vec<Outcome> = serde_json::from_str(include_str!(
        "../tests/data/mission-4-outcomes-2026-11-08T04-47-05.json"
    ))
    .expect("the outcomes");
    let tried = attempts(&outcomes);
    assert_eq!(tried[&25].failures, ["rejected"]);
    assert_eq!(tried[&23].failures, ["rejected"]);
    assert_eq!(tried[&25].yields, 0);
    assert_eq!(tried[&23].yields, 0);
    // Both sent back to resolve their conflicts.
    let at_04_47 = mission(3, &[(166, 25, "revise"), (167, 23, "revise")]);
    assert!(
        yields(&at_04_47, &tried, attempt_limit(None), &BTreeSet::new()).is_empty(),
        "neither 166 nor 167 yields"
    );
    // An objective failing for real still yields: three rejections, in
    // the shape of the live records, with conflicts between them that
    // do not change the count.
    let mut failing = outcomes.clone();
    for (seq, verdict, merge) in [
        (2000, "rejected", None),
        (2001, "conflict", Some("marked")),
        (2002, "rejected", None),
        (2003, "rejected", None),
    ] {
        failing.push(
            serde_json::from_value(json!({
                "seq": seq, "type": "task.gated", "task": 166, "objective": 26,
                "verdict": verdict, "merge": merge, "measure": null, "yielded": null,
            }))
            .expect("an outcome"),
        );
    }
    let tried = attempts(&failing);
    assert_eq!(tried[&26].failures, ["rejected", "rejected", "rejected"]);
    let stuck = mission(3, &[(166, 25, "revise"), (200, 26, "revise")]);
    let slots = yields(&stuck, &tried, attempt_limit(None), &BTreeSet::new());
    assert_eq!(
        slots
            .iter()
            .map(|slot| (slot.task, slot.objective))
            .collect::<Vec<_>>(),
        [(200, 26)]
    );
    // So does one whose aborts the active-time budget made.
    let mut aborted = outcomes;
    aborted.extend([active_abort(27), gated(27, "rejected"), active_abort(27)]);
    assert_eq!(attempts(&aborted)[&27].failures.len(), 3);
}

#[test]
fn the_attempt_limit_is_a_whole_number_from_one() {
    assert_eq!(attempt_limit(None), 3);
    assert_eq!(attempt_limit(Some(" 5 ")), 5);
    for bad in ["0", "-1", "two", "", "2.5"] {
        assert_eq!(attempt_limit(Some(bad)), 3, "{bad:?}");
    }
}

/// A re-assigned objective's brief carries its predecessors' work: id,
/// outcome and reason, last checkpoint, report, and the instruction to
/// use the reports; it sends no worker to a branch it cannot read.
#[test]
fn a_brief_carries_the_earlier_tasks_work() {
    let prior = [
        PriorWork {
            task: 155,
            commit: Some("c245db93e981880756015f1efac78939fbbfe11c".to_string()),
            outcome: Some("aborted".to_string()),
            reason: Some("the task ran past its 90-minute budget".to_string()),
            report: Some("## Outcome\nmostly done\n\n## Left\nthe tests".to_string()),
        },
        PriorWork {
            task: 150,
            commit: None,
            outcome: Some("yielded".to_string()),
            reason: None,
            report: Some("x".repeat(5000)),
        },
    ];
    let text = brief(&objective(59, false), None, &prior, &[], None);
    assert!(text.contains("Their reports below say what each did and found"));
    assert!(!text.contains("branch"), "{text}");
    assert!(text.contains(
        "- task 155: aborted (the task ran past its 90-minute budget); its last checkpoint \
         c245db93e981880756015f1efac78939fbbfe11c"
    ));
    assert!(text.contains("  > mostly done\n"));
    assert!(text.contains("- task 150: yielded; it recorded no checkpoint"));
    assert!(text.contains("… (cut)"), "a long report is cut");
    assert!(text.len() < 5000);
    let first = brief(&objective(59, false), None, &[], &[], None);
    assert!(!first.contains("Earlier tasks"), "a first task has none");
    assert!(
        first.contains(
            "A crate new in your tree must carry `[lints]` with `workspace = true` (and \
             nothing else under it) in its Cargo.toml"
        ),
        "every brief carries the lint rule the gate holds a new crate to: {first}"
    );
}

/// Every brief says, before a worker renames anything, what the gate's
/// test listing holds a tree to (scripts/rsi/gate.sh, "The candidate may
/// not run fewer tests than the base, nor stop running one of the base's
/// by name"): a renamed or moved test is a dropped one, and a test that
/// must go is the objective's to retire, never the worker's (T304, T328:
/// two gates rejected for a rename).
#[test]
fn every_brief_says_a_renamed_test_is_a_dropped_one() {
    let text = brief(&objective(59, false), None, &[], &[], None);
    for wanted in [
        "Keep every test the current main has, under its full name as cargo lists it \
         (`module::path::test_name`)",
        "refuses your tree if it runs fewer, or if one of main's is gone by that name",
        "A test renamed, moved to another module path (its name is its module path), \
         marked `#[ignore]`, deleted or left in a file no `mod` includes is gone",
        "a move that keeps the module path (the same `mod tests` in another file) keeps \
         the name",
        "A test that must go is the objective's to retire (`rsi/scenarios/retired-tests`, \
         which you may not edit): if you believe one must go, leave it in and say which \
         and why in your delivery",
    ] {
        assert!(text.contains(wanted), "{wanted:?} in {text}");
    }
}

/// A yield ends an objective's count, and its next task starts afresh;
/// an abort that was recorded as the yield (a task.aborted with
/// `yielded`, from before an overrun was its own record) counts so.
/// After that an abort the active-time budget made is one failed
/// attempt; one without a measure is none.
#[test]
fn a_yield_ends_the_count_and_an_abort_counts_by_its_measure() {
    let mut aborted = outcome("task.aborted", 23, None, None);
    aborted.yielded = Some(true);
    let outcomes = [
        gated(23, "rejected"),
        gated(23, "rejected"),
        aborted,
        gated(25, "rejected"),
        outcome("task.cancelled", 25, None, None),
    ];
    let tried = attempts(&outcomes);
    assert_eq!(
        tried[&23],
        Attempts {
            yields: 1,
            failures: Vec::new()
        }
    );
    let backlog: Vec<Task> = [23, 25, 26].map(|id| objective(id, false)).to_vec();
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::new(),
            &tried,
            &BTreeSet::new(),
            3
        )),
        vec![26, 23, 25],
        "the untried first, then the yielded"
    );
    let next = mission(1, &[(200, 23, "assigned")]);
    assert!(
        yields(&next, &tried, 3, &BTreeSet::new()).is_empty(),
        "its next task does not yield at once"
    );
    // An abort under the limit stays a failure, as before, when the
    // active-time budget made it; one without a measure is none.
    let plain = attempts(&[active_abort(23)]);
    assert_eq!(plain[&23].failures, ["aborted over budget"]);
    assert_eq!(plain[&23].yields, 0);
    let old = attempts(&[outcome("task.aborted", 23, None, None)]);
    assert!(old[&23].failures.is_empty());
}

/// An objective that names the objectives it comes after is not chosen
/// while one of them is open; a named objective the backlog does not
/// hold must have landed. `after` is read from the backlog's JSON, and
/// one that is not a list of ids is an error.
#[test]
fn an_objective_waits_for_those_it_comes_after() {
    let mut later = objective(30, false);
    later.after = vec![28, 29];
    let mut gone = objective(32, false);
    gone.after = vec![22];
    let backlog = vec![objective(28, false), objective(29, false), later, gone];
    let none = BTreeSet::new();
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &none,
            &untried(),
            &BTreeSet::new(),
            4
        )),
        vec![28, 29]
    );
    let one = [landing(28, None)];
    assert_eq!(
        ids(&choose(
            &backlog,
            &one,
            &none,
            &untried(),
            &BTreeSet::new(),
            4
        )),
        vec![29]
    );
    let both = [landing(29, None), landing(28, None), landing(22, None)];
    assert_eq!(
        ids(&choose(
            &backlog,
            &both,
            &none,
            &untried(),
            &BTreeSet::new(),
            4
        )),
        vec![30, 32]
    );

    let dir = std::env::temp_dir().join(format!("spawn-backlog-after-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("030.json"),
        r#"{"id": 30, "prompt": "p", "after": [28, 29]}"#,
    )
    .expect("write");
    std::fs::write(dir.join("031.json"), r#"{"id": 31, "prompt": "p"}"#).expect("write");
    let read = load_backlog(&dir).expect("valid");
    assert_eq!(read[0].after, [28, 29]);
    assert!(read[1].after.is_empty());
    std::fs::write(
        dir.join("031.json"),
        r#"{"id": 31, "prompt": "p", "after": "028"}"#,
    )
    .expect("write");
    assert!(load_backlog(&dir).is_err(), "not a list of ids");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An owner-judged objective is never assigned: not by `choose` (even
/// with a free slot and nothing in flight), not as `next_open`; it still
/// counts as open, so an objective after it waits, and a mission whose
/// only unsolved objective is the owner's gets no task at all.
#[test]
fn an_owner_judged_objective_is_never_assigned() {
    let mut owner = objective(1, false);
    owner.owner_judged = true;
    let backlog = [owner, objective(2, false)];
    assert_eq!(next_open(&backlog, &[]).map(|task| task.id), Some(2));
    assert_eq!(
        ids(&choose(
            &backlog,
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            5
        )),
        [2],
        "the fleet's slots skip the owner's objective"
    );
    // The mission's only unsolved objective being the owner's assigns
    // nothing, as does one whose dependents all wait on it.
    let owner_only = [backlog[0].clone()];
    assert!(next_open(&owner_only, &[]).is_none());
    assert!(
        choose(
            &owner_only,
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            5
        )
        .is_empty()
    );
    let mut dependent = objective(3, false);
    dependent.after = vec![1];
    assert!(
        choose(
            &[backlog[0].clone(), dependent.clone()],
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            5
        )
        .is_empty(),
        "an objective after the owner's waits until it is solved"
    );
    // Solved (landed), the owner's objective no longer holds its
    // dependent.
    let landed = [landing(1, None)];
    assert_eq!(
        ids(&choose(
            &[backlog[0].clone(), dependent],
            &landed,
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            5
        )),
        [3]
    );
}

/// `owner_judged` is read from the file; anything but a boolean is
/// refused rather than read as true or false.
#[test]
fn the_backlog_reads_owner_judged_and_refuses_another_value() {
    let dir = std::env::temp_dir().join(format!("spawn-backlog-owner-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("029.json"),
        r#"{"id": 29, "prompt": "p", "owner_judged": true}"#,
    )
    .expect("write");
    std::fs::write(dir.join("030.json"), r#"{"id": 30, "prompt": "p"}"#).expect("write");
    let read = load_backlog(&dir).expect("valid");
    assert!(read[0].owner_judged);
    assert!(!read[1].owner_judged, "absent is the fleet's");
    std::fs::write(
        dir.join("030.json"),
        r#"{"id": 30, "prompt": "p", "owner_judged": "yes"}"#,
    )
    .expect("write");
    assert!(load_backlog(&dir).is_err(), "not a boolean");
    std::fs::write(
        dir.join("030.json"),
        r#"{"id": 30, "prompt": "p", "owner_judged": null}"#,
    )
    .expect("write");
    assert!(load_backlog(&dir).is_err(), "null is not a boolean either");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The backlog names the one order its objectives need: 032, the
/// soak that exercises 028's wait paths, after 028. The owner's order
/// of 028-033 is a preference the prompts say may be broken (029 "with
/// or after 028", 033 "with or after 020", 030 "can be solved before
/// 028, 029, 031 and 033"): no `after` holds them back.
#[test]
fn the_backlog_names_its_order() {
    let backlog =
        load_backlog(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rsi/backlog"))
            .expect("the backlog");
    let after = |id: u32| {
        backlog
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.after.clone())
            .expect("in the backlog")
    };
    assert_eq!(after(32), [28]);
    for free in [29, 30, 31, 33] {
        assert!(after(free).is_empty(), "{free}");
    }
}

/// An order no task can meet is found: an `after` id the backlog does
/// not hold, and every cycle once (two and three objectives), by its
/// lowest id; a sound order, and the repository's backlog, have none.
#[test]
fn an_order_that_cannot_be_met_is_found() {
    let task = |id: u32, after: &[u32]| {
        let mut task = objective(id, false);
        task.after = after.to_vec();
        task
    };
    assert!(order_problems(&[task(28, &[]), task(32, &[28])]).is_empty());
    let problems = order_problems(&[
        task(28, &[30]),
        task(30, &[28]),
        task(31, &[33]),
        task(32, &[31]),
        task(33, &[32, 99]),
    ]);
    assert_eq!(
        problems,
        [
            "objective 33 comes after 99, which the backlog does not hold: it waits until \
             99 lands",
            "objectives 28, 30 come after each other: none of them is ever assigned",
            "objectives 31, 32, 33 come after each other: none of them is ever assigned",
        ]
    );
    assert_eq!(
        order_problems(&[task(30, &[30])]),
        ["objective 30 comes after itself: it is never assigned"]
    );
    // A dense order with no cycle (each of 200 after every one before
    // it, 19,900 edges) is checked at once: no path is enumerated.
    let dense: Vec<Task> = (1..=200)
        .map(|id| task(id, &(1..id).collect::<Vec<u32>>()))
        .collect();
    let started = std::time::Instant::now();
    assert!(order_problems(&dense).is_empty());
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
    let mut cyclic = dense.clone();
    cyclic[0].after = vec![200];
    assert_eq!(
        order_problems(&cyclic).len(),
        1,
        "one component of all 200, said once"
    );
    let backlog =
        load_backlog(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rsi/backlog"))
            .expect("the backlog");
    assert!(order_problems(&backlog).is_empty());
}

/// Objective 210: the base-solved rule ends every objective but one the
/// backlog positively reads as recurring. A mission with no backlog, a
/// backlog missing, malformed or without the objective all read "not
/// recurring"; a recurring objective in a readable backlog reads so.
#[test]
fn only_a_backlog_that_reads_the_objective_as_recurring_keeps_it_from_the_base_solved_rule() {
    let dir = std::env::temp_dir().join(format!("spawn-backlog-recurring-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the backlog");
    let at = |path: &Path| -> crate::integrate::Mission {
        serde_json::from_value(json!({
            "id": 4, "gate": "/g", "accept": "gate",
            "objectives": {"backlog": path.to_string_lossy(), "resident": "rsi", "workers": 1},
        }))
        .expect("a mission")
    };
    let mission = at(&dir);
    std::fs::write(
        dir.join("1.json"),
        r#"{"id": 1, "title": "One", "prompt": "Do it."}"#,
    )
    .expect("one");
    std::fs::write(
        dir.join("2.json"),
        r#"{"id": 2, "title": "Two", "prompt": "Do it.", "recurring": true,
                "metric": "made_up_ms", "target": 100, "direction": "lower"}"#,
    )
    .expect("two");
    assert!(!recurring(None, &mission, 1), "one-shot");
    assert!(recurring(None, &mission, 2), "recurring");
    assert!(!recurring(None, &mission, 3), "not in the backlog");
    // A malformed file: the backlog cannot be read at all.
    std::fs::write(dir.join("x.json"), "{\n").expect("malformed");
    assert!(!recurring(None, &mission, 2), "malformed backlog");
    std::fs::remove_file(dir.join("x.json")).expect("unmalformed");
    assert!(recurring(None, &mission, 2), "readable again");
    // No such directory, and a mission naming no backlog.
    assert!(
        !recurring(None, &at(&dir.join("gone")), 2),
        "missing backlog"
    );
    let none: crate::integrate::Mission =
        serde_json::from_value(json!({"id": 4, "gate": "/g", "accept": "gate"}))
            .expect("a mission");
    assert!(!recurring(None, &none, 2), "no backlog named");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Objective 210: a retired objective is closed whatever its kind, before
/// the recurring rule, and never assigned: a recurring one with no value
/// and a one-shot one alike. A retirement of another objective closes
/// nothing.
#[test]
fn a_retired_objective_is_closed_whatever_its_kind() {
    let retired = |objective: u32| Landing {
        objective,
        metric: None,
        retired: true,
    };
    let backlog = [objective(1, false), objective(2, true), objective(3, false)];
    assert!(!is_open(&backlog[0], &[retired(1)]));
    assert!(!is_open(&backlog[1], &[retired(2)]), "recurring, no value");
    assert!(is_open(&backlog[2], &[retired(1), retired(2)]));
    assert!(is_open(&backlog[1], &[retired(1)]));
    let landings = [retired(1), retired(2)];
    assert_eq!(next_open(&backlog, &landings).map(|task| task.id), Some(3));
    let chosen = choose(
        &backlog,
        &landings,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
        3,
    );
    assert_eq!(chosen.iter().map(|task| task.id).collect::<Vec<_>>(), [3]);
}

/// Objective 223: a retire names its kind; without `--kind` it is
/// refused with the usage, and the kind given is passed into the record
/// as it is (the store judges its value).
#[test]
fn a_retire_needs_its_kind() {
    let flags = |kind: Option<&str>| {
        let mut args: Vec<String> = ["--mission", "4", "--objective", "61"]
            .into_iter()
            .map(String::from)
            .collect();
        if let Some(kind) = kind {
            args.extend(["--kind".to_string(), kind.to_string()]);
        }
        args.extend(["--by", "lead", "--reason", "renumbered to 63"].map(String::from));
        crate::Flags::parse(&args).expect("flags")
    };
    let error = super::retire_record(&flags(None)).expect_err("no kind");
    assert!(error.starts_with("--kind is required\n"), "{error}");
    assert!(error.contains(super::RETIRE_USAGE), "{error}");
    for kind in ["renumbered", "on-main", "landed"] {
        assert_eq!(
            super::retire_record(&flags(Some(kind))).expect("a record"),
            json!({"type": "objective.retired", "id": 4, "objective": 61, "kind": kind,
                   "by": "lead", "reason": "renumbered to 63"})
        );
    }
}

/// Phase 3: an objective's kind is one sum type. The older backlog
/// files (`"recurring": true` with `metric`, `target`, `direction`) and
/// the newer `"kind"` read the same; the two together must agree; a
/// recurring one without both a metric and a target is refused, and a
/// one-shot one's metric fields are not read. `feature` names the
/// capability it advances.
#[test]
fn an_objective_kind_reads_old_and_new_backlog_files_alike() {
    use super::{Direction, ObjectiveKind, task_of};
    let kind = |text: &str| task_of(text, "t.json").map(|task| task.kind);
    let ns = ObjectiveKind::Recurring {
        metric: "ns".to_string(),
        target: 900.0,
        dir: Direction::Lower,
    };
    let old = r#"{"id": 1, "prompt": "p", "recurring": true, "metric": "ns", "target": 900}"#;
    let new = r#"{"id": 1, "prompt": "p", "kind": "recurring", "metric": "ns", "target": 900}"#;
    let both = r#"{"id": 1, "prompt": "p", "kind": "recurring", "recurring": true,
                       "metric": "ns", "target": 900, "direction": "lower"}"#;
    for text in [old, new, both] {
        assert_eq!(kind(text), Ok(ns.clone()), "{text}");
    }
    assert_eq!(
        kind(
            r#"{"id": 1, "prompt": "p", "recurring": true, "metric": "rps", "target": 5,
                     "direction": "higher"}"#
        ),
        Ok(ObjectiveKind::Recurring {
            metric: "rps".to_string(),
            target: 5.0,
            dir: Direction::Higher
        })
    );
    for one_shot in [
        r#"{"id": 1, "prompt": "p"}"#,
        r#"{"id": 1, "prompt": "p", "recurring": false, "metric": "ns", "target": 1}"#,
        r#"{"id": 1, "prompt": "p", "kind": "one_shot"}"#,
        r#"{"id": 1, "prompt": "p", "kind": "one-shot", "recurring": null}"#,
    ] {
        assert_eq!(kind(one_shot), Ok(ObjectiveKind::OneShot), "{one_shot}");
    }
    for refused in [
        r#"{"id": 1, "prompt": "p", "kind": "recurring", "metric": "ns"}"#,
        r#"{"id": 1, "prompt": "p", "kind": "recurring", "recurring": false,
                "metric": "ns", "target": 1}"#,
        r#"{"id": 1, "prompt": "p", "kind": "sometimes"}"#,
        r#"{"id": 1, "prompt": "p", "recurring": "yes"}"#,
    ] {
        assert!(kind(refused).is_err(), "{refused}");
    }
    let task = task_of(old, "t.json").expect("a task");
    assert!(task.kind.is_recurring());
    assert!(task.meets(900.0) && task.meets(10.0) && !task.meets(901.0));
    assert_eq!(task.kind.metric(), Some("ns"));
    assert_eq!(task.feature, None);
    let planned = task_of(
        r#"{"id": 2, "prompt": "p", "feature": "cap-engine", "after": [1]}"#,
        "t.json",
    )
    .expect("a planned task");
    assert_eq!(planned.feature.as_deref(), Some("cap-engine"));
    assert_eq!(planned.after, [1]);
    assert!(!planned.meets(0.0), "a one-shot objective has no target");
    assert!(task_of(r#"{"id": 2, "prompt": "p", "feature": 7}"#, "t.json").is_err());
}

/// The optional `adt_contract` is a closed object trimmed and checked (a
/// blank summary or entry is refused), old backlogs without it still parse,
/// and the brief renders it between the prompt and the standing rules.
#[test]
fn an_objective_adt_contract_is_parsed_validated_and_briefed() {
    use super::{AdtContract, brief, task_of};
    let parsed = task_of(
        r#"{"id": 7, "prompt": "p", "adt_contract": {
              "summary": "  one closed enum  ",
              "types": [" enum Kind ", "struct Row"],
              "invariants": [" no two Rows share an id "]}}"#,
        "t.json",
    )
    .expect("a task");
    let contract = AdtContract {
        summary: "one closed enum".to_string(),
        types: vec!["enum Kind".to_string(), "struct Row".to_string()],
        invariants: vec!["no two Rows share an id".to_string()],
    };
    assert_eq!(parsed.adt_contract, Some(contract.clone()));

    let summary_only = task_of(
        r#"{"id": 8, "prompt": "p", "adt_contract": {"summary": "s"}}"#,
        "t.json",
    )
    .expect("a task");
    assert_eq!(
        summary_only.adt_contract,
        Some(AdtContract {
            summary: "s".to_string(),
            types: Vec::new(),
            invariants: Vec::new(),
        })
    );

    for old in [
        r#"{"id": 9, "prompt": "p"}"#,
        r#"{"id": 9, "prompt": "p", "adt_contract": null}"#,
    ] {
        assert_eq!(
            task_of(old, "t.json").expect("a task").adt_contract,
            None,
            "{old}"
        );
    }

    for bad in [
        r#"{"id": 1, "prompt": "p", "adt_contract": {"summary": "s", "extra": 1}}"#,
        r#"{"id": 1, "prompt": "p", "adt_contract": {"summary": "   "}}"#,
        r#"{"id": 1, "prompt": "p", "adt_contract": {"types": []}}"#,
        r#"{"id": 1, "prompt": "p", "adt_contract": {"summary": "s", "types": [""]}}"#,
        r#"{"id": 1, "prompt": "p", "adt_contract": {"summary": "s", "types": ["  "]}}"#,
        r#"{"id": 1, "prompt": "p", "adt_contract": {"summary": "s", "invariants": [""]}}"#,
    ] {
        let error = task_of(bad, "t.json").expect_err(bad);
        assert!(error.starts_with("t.json"), "{error}");
    }

    let mut task = objective(7, false);
    let plain = brief(&task, None, &[], &[], None);
    assert!(!plain.contains("ADT contract"), "{plain}");
    task.adt_contract = Some(contract);
    let with = brief(&task, None, &[], &[], None);
    assert!(with.contains("ADT contract: one closed enum"), "{with}");
    assert!(with.contains("- enum Kind") && with.contains("- struct Row"));
    assert!(with.contains("- no two Rows share an id"));
    let section = with.find("ADT contract").expect("section");
    let rules = with
        .find("Work only inside this workspace")
        .expect("standing rules");
    assert!(section < rules, "the contract comes before the rules");

    let mut only = objective(8, false);
    only.adt_contract = summary_only.adt_contract;
    let text = brief(&only, None, &[], &[], None);
    assert!(text.contains("ADT contract: s"));
    assert!(!text.contains("Types:") && !text.contains("Invariants:"));
}

/// Phase 3: an absolute backlog is a directory on this host; a relative
/// one is a directory of the source's main in its mirror under the
/// root, and needs a source and a sound path.
#[test]
fn a_relative_backlog_is_read_from_the_sources_mirror() {
    use super::{BacklogAt, mirror_directory};
    let root = Path::new("/srv/spawn-root");
    assert_eq!(
        BacklogAt::of("/srv/acme/rsi/backlog", Some("/srv/acme"), Some(root)),
        Ok(BacklogAt::Disk(
            Path::new("/srv/acme/rsi/backlog").to_path_buf()
        ))
    );
    assert_eq!(
        BacklogAt::of("rsi/backlog/core/", Some("/srv/acme"), Some(root)),
        Ok(BacklogAt::Mirror {
            mirror: crate::sources::mirror_path(root, Some("/srv/acme")).expect("a mirror"),
            directory: "rsi/backlog/core".to_string(),
        })
    );
    assert!(
        BacklogAt::of("rsi/backlog/core", None, Some(root)).is_err(),
        "no source"
    );
    for unsound in ["../x", "rsi/../x", "./rsi", "rsi//x", "-rsi", "rsi/b c", ""] {
        assert!(mirror_directory(unsound).is_err(), "{unsound:?}");
    }
    assert_eq!(
        mirror_directory("rsi/backlog/web-ui/"),
        Ok("rsi/backlog/web-ui".to_string())
    );
}

/// A mirror-backed backlog reads every `*.json` directly in its
/// directory at main, by id, through git (never a checkout): files
/// elsewhere, other names and directories are not objectives, and a
/// directory main does not hold yet is an empty backlog. `recurring`
/// reads the mission's mirror under the integrator's root.
#[test]
fn a_mirror_backlog_is_read_at_main() {
    use super::BacklogAt;
    use crate::sources::test_git;
    let dir = std::env::temp_dir().join(format!(
        "spawn-mirror-backlog-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let work = dir.join("acme");
    let backlog = work.join("rsi/backlog/core");
    std::fs::create_dir_all(backlog.join("drafts")).expect("the backlog");
    std::fs::write(
        backlog.join("002.json"),
        r#"{"id": 2, "title": "Two", "prompt": "Faster.", "kind": "recurring",
                "metric": "made_up_ms", "target": 100, "feature": "cap-engine"}"#,
    )
    .expect("two");
    std::fs::write(
        backlog.join("001.json"),
        r#"{"id": 1, "title": "One", "prompt": "Do it."}"#,
    )
    .expect("one");
    std::fs::write(backlog.join("notes.txt"), "not an objective").expect("notes");
    std::fs::write(backlog.join("drafts/003.json"), "{").expect("a draft");
    let path = work.display().to_string();
    test_git(&["init", "-q", "-b", "main", &path]).expect("init");
    test_git(&["-C", &path, "add", "-A"]).expect("add");
    test_git(&["-C", &path, "commit", "-q", "-m", "backlog"]).expect("commit");
    // Not committed: main does not hold it.
    std::fs::write(backlog.join("004.json"), "{").expect("uncommitted");
    let root = dir.join("root");
    let mirror =
        crate::sources::mirror_path(&root, Some(path.as_str())).expect("the mirror's path");
    std::fs::create_dir_all(mirror.parent().expect("sources")).expect(".sources");
    test_git(&[
        "clone",
        "-q",
        "--bare",
        &path,
        &mirror.display().to_string(),
    ])
    .expect("a mirror");
    let at = |directory: &str| BacklogAt::Mirror {
        mirror: mirror.clone(),
        directory: directory.to_string(),
    };
    let tasks = at("rsi/backlog/core").load().expect("the backlog");
    let read: Vec<(u32, bool, Option<&str>)> = tasks
        .iter()
        .map(|task| (task.id, task.kind.is_recurring(), task.feature.as_deref()))
        .collect();
    assert_eq!(read, [(1, false, None), (2, true, Some("cap-engine"))]);
    assert!(at("rsi/backlog/web").load().expect("none yet").is_empty());
    let mission: crate::integrate::Mission = serde_json::from_value(json!({
        "id": 4, "gate": "/g", "accept": "gate", "source": path,
        "objectives": {"backlog": "rsi/backlog/core", "resident": "acme_core"},
    }))
    .expect("a mission");
    assert!(!recurring(Some(root.as_path()), &mission, 1), "one-shot");
    assert!(
        recurring(Some(root.as_path()), &mission, 2),
        "recurring, read at main"
    );
    assert!(
        !recurring(Some(dir.join("elsewhere").as_path()), &mission, 2),
        "no mirror there"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

pub(super) struct ObjectiveFixture {
    pub(super) store: super::PostgresStore,
    pub(super) schema: spawn_postgres::testing::TestSchema,
    pub(super) dir: std::path::PathBuf,
    repo: std::path::PathBuf,
    pub(super) ws_root: std::path::PathBuf,
    cas_dir: std::path::PathBuf,
    pub(super) mission_id: i64,
    main_oid: String,
    snap_id: String,
}

impl Drop for ObjectiveFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ObjectiveFixture {
    pub(super) fn new(case: &str, registry: &serde_json::Value) -> Self {
        use crate::sources::test_git;
        use spawn_core::coord::Sha256;

        let dir = std::env::temp_dir().join(format!(
            "spawn-obj-contracted-{case}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let backlog = repo.join("rsi/backlog");
        let reg_dir = repo.join("docs/feature-map");
        let gate = dir.join("gate");
        let ws_root = dir.join("ws");
        let cas_dir = ws_root.join(".d6/cas");
        std::fs::create_dir_all(&backlog).expect("backlog dir");
        std::fs::create_dir_all(&reg_dir).expect("reg dir");
        std::fs::create_dir_all(&gate).expect("gate dir");
        for check in ["check-clippy.sh", "check-tests.sh"] {
            std::fs::write(gate.join(check), "#!/bin/sh\n").expect("gate check");
        }
        std::fs::create_dir_all(&ws_root).expect("ws root");
        let _ = spawn_cas::Store::open(&cas_dir).expect("cas store");

        std::fs::create_dir_all(repo.join("crates/demo/src")).expect("src dir");
        std::fs::write(repo.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
        std::fs::write(repo.join("crates/demo/src/b.rs"), "pub fn b() {}\n").expect("b.rs");
        std::fs::write(
            repo.join("crates/demo/src/shared.rs"),
            "pub fn shared() {}\n",
        )
        .expect("shared.rs");
        std::fs::write(
            reg_dir.join("registry.json"),
            serde_json::to_vec_pretty(registry).expect("registry json"),
        )
        .expect("write registry");

        let repo_str = repo.display().to_string();
        test_git(&["init", "-q", "-b", "main", &repo_str]).expect("git init");
        test_git(&["-C", &repo_str, "add", "-A"]).expect("git add");
        test_git(&["-C", &repo_str, "commit", "-q", "-m", "init"]).expect("git commit");
        let main_oid =
            test_git(&["-C", &repo_str, "rev-parse", "refs/heads/main"]).expect("rev-parse");

        let schema = spawn_postgres::testing::TestSchema::new(case);
        let store = schema.store();
        let snap_id = Sha256::of(format!("snap-{main_oid}").as_bytes()).to_string();
        let tree_id = Sha256::of(format!("tree-{main_oid}").as_bytes()).to_string();
        store
            .record_snapshot(&snap_id, &main_oid, &tree_id, &[], &repo_str, 1_000)
            .expect("record base snapshot");
        store
            .resident_propose_in("rsi", "Objective resident", Some("workers"))
            .expect("propose");
        store.resident_approve("rsi").expect("approve");
        let mission_id = store
            .mission_add("contracted-obj", &json!([repo_str]), "human")
            .expect("mission_add");
        store
            .mission_configure(
                mission_id,
                Some(&gate.display().to_string()),
                "gate",
                None,
                Some(&json!({
                    "backlog": backlog.display().to_string(),
                    "resident": "rsi",
                    "workers": 4
                })),
                &[],
            )
            .expect("configure");

        Self {
            store,
            schema,
            dir,
            repo,
            ws_root,
            cas_dir,
            mission_id,
            main_oid,
            snap_id,
        }
    }

    pub(super) fn write_objective(&self, file: &str, body: &serde_json::Value) {
        std::fs::write(
            self.repo.join("rsi/backlog").join(file),
            serde_json::to_vec_pretty(body).expect("obj json"),
        )
        .expect("write objective");
    }

    pub(super) fn mission_snapshot(&self) -> super::Mission {
        let missions: Vec<super::Mission> =
            serde_json::from_value(self.store.gated_missions().expect("gated")).expect("missions");
        missions
            .into_iter()
            .find(|m| m.id == self.mission_id)
            .expect("mission snapshot")
    }

    pub(super) fn task_count(&self) -> i64 {
        let mut client =
            postgres::Client::connect(self.schema.url(), postgres::NoTls).expect("admin connect");
        client
            .batch_execute(&format!("set search_path to {}", self.schema.name()))
            .expect("search_path");
        client
            .query_one(
                "select count(*) from mission_tasks where mission_id = $1",
                &[&self.mission_id],
            )
            .expect("task count")
            .get(0)
    }
}

pub(super) fn sample_feature_registry() -> serde_json::Value {
    json!({
        "schema_version": 1,
        "initiative_id": "demo",
        "boundary": {
            "project_name": "Demo",
            "description": "Test registry",
            "included_categories": [],
            "exclusions": []
        },
        "features": [
            {
                "id": "cap-defined",
                "title": "Defined Feature",
                "kind": "capability",
                "summary": "Has verification spec",
                "files": [
                    "crates/demo/src/a.rs",
                    "crates/demo/src/shared.rs",
                    "crates/demo/tests/unit.rs"
                ],
                "verification": {
                    "check": { "kind": "check", "name": "clippy" },
                    "invariants": ["no_build_time_code"]
                }
            },
            {
                "id": "cap-sibling",
                "title": "Sibling Feature",
                "kind": "capability",
                "summary": "Shares shared.rs",
                "files": [
                    "crates/demo/src/b.rs",
                    "crates/demo/src/shared.rs"
                ],
                "verification": {
                    "check": { "kind": "test", "command": "cargo test -p demo" },
                    "invariants": []
                }
            },
            {
                "id": "cap-undefined",
                "title": "Undefined Feature",
                "kind": "capability",
                "summary": "Missing verification spec",
                "files": ["crates/demo/src/b.rs"]
            }
        ]
    })
}

#[test]
fn objective_with_defined_feature_assigns_contracted_task_atomically() {
    use crate::coord_store::cas::{ContextCas, digest_of};
    use spawn_core::coord::{
        Acceptance, FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath, Text,
    };

    let fix = ObjectiveFixture::new("obj_feature_ok", &sample_feature_registry());
    fix.write_objective(
        "001.json",
        &json!({
            "id": 1,
            "title": "Deliver cap-defined",
            "prompt": "Implement cap-defined cleanly.",
            "feature": "cap-defined"
        }),
    );
    fix.write_objective(
        "002.json",
        &json!({
            "id": 2,
            "title": "Hand-written objective",
            "prompt": "No feature field here."
        }),
    );

    let none = BTreeSet::new();
    let assigned = super::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect("assign contracted and hand-written objectives");
    assert_eq!(assigned.len(), 2);
    let (t1, t2) = (assigned[0], assigned[1]);

    let held = fix
        .store
        .task_contract_held(t1)
        .expect("query held contract")
        .expect("feature objective must carry revision-1 TaskContract");
    assert_eq!(held.revision, 1);
    assert_eq!(held.contract.task, t1);
    assert_eq!(held.contract.mission, fix.mission_id);
    assert_eq!(
        held.contract.source.as_str(),
        fix.repo.display().to_string()
    );
    assert_eq!(held.contract.base.commit.as_str(), fix.main_oid);
    assert_eq!(held.contract.base.snapshot.to_string(), fix.snap_id);
    assert_eq!(
        held.contract.acceptance.as_slice(),
        [Acceptance::Check {
            name: Text::new("clippy").expect("clippy")
        }]
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::LeasesRespected {})
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::NoBuildTimeCode {})
    );
    assert_eq!(held.contract.leases.len(), 2, "test file excluded");
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/src/a.rs").expect("a.rs")),
        mode: LeaseMode::Exclusive,
    }));
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/src/shared.rs").expect("shared.rs")),
        mode: LeaseMode::Shared,
    }));

    let cas = ContextCas::open(&fix.cas_dir).expect("open cas");
    assert!(
        cas.get(&held.digest)
            .expect("read contract bytes")
            .is_some(),
        "contract bytes published to CAS"
    );
    let pinned = cas.pinned(t1).expect("read pins");
    assert!(pinned.contains(&digest_of(&held.digest)));
    assert!(pinned.contains(&digest_of(&held.contract.context.bundle)));

    assert!(
        fix.store
            .task_contract_held(t2)
            .expect("query hand-written")
            .is_none(),
        "hand-written objective without feature remains uncontracted"
    );
}

/// An objective the integrator cannot contract is passed over: the next
/// open one is still assigned, and the pass is no error.
#[test]
fn an_uncontractable_objective_is_passed_over_for_the_next() {
    let fix = ObjectiveFixture::new("obj_skip_uncontractable", &sample_feature_registry());
    let objective = |id: u32, feature: &str| json!({"id": id, "title": feature, "prompt": "Do it.", "feature": feature});
    fix.write_objective("001.json", &objective(1, "cap-undefined"));
    fix.write_objective("002.json", &objective(2, "cap-defined"));
    let none = BTreeSet::new();
    let assigned = super::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect("the next objective assigned");
    assert_eq!(assigned.len(), 1);
    let held = fix
        .store
        .task_contract_held(assigned[0])
        .expect("q")
        .expect("held");
    assert!(held.contract.goal.as_str().contains("cap-defined"));
}

/// The planned backlogs' problems: unreadable files, unknown or
/// unverified features, features with no production file in the tree,
/// objectives without a feature, and orders no pass meets.
#[test]
fn backlog_problems_name_what_the_integrator_could_not_contract() {
    let dir = std::env::temp_dir().join(format!("spawn-backlog-problems-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut registry = sample_feature_registry();
    let review = json!({"id": "cap-review", "title": "R", "kind": "capability",
        "summary": "r", "files": [], "verification": {"check": {"kind": "review"}}});
    registry["features"]
        .as_array_mut()
        .expect("features")
        .push(review);
    let registry: super::FeatureRegistry = serde_json::from_value(registry).expect("registry");
    assert!(
        super::backlog_problems(&dir, &registry, None).is_empty(),
        "no backlog"
    );
    let core = dir.join(super::FEATURE_BACKLOGS).join("core");
    std::fs::create_dir_all(&core).expect("core");
    std::fs::create_dir_all(dir.join(super::FEATURE_BACKLOGS).join("web")).expect("web");
    std::fs::create_dir_all(dir.join("crates/demo/src")).expect("src");
    std::fs::write(dir.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
    let objectives = [
        json!({"id": 1, "title": "ok", "prompt": "p", "feature": "cap-defined"}),
        json!({"id": 2, "title": "t", "prompt": "p", "feature": "cap-undefined"}),
        json!({"id": 3, "title": "t", "prompt": "p", "feature": "cap-sibling"}),
        json!({"id": 4, "title": "t", "prompt": "p"}),
        json!({"id": 5, "title": "t", "prompt": "p", "feature": "cap-defined", "after": [6]}),
        json!({"id": 6, "title": "t", "prompt": "p", "feature": "cap-defined", "after": [5]}),
        json!({"id": 7, "title": "t", "prompt": "p", "feature": "cap-review", "owner_judged": true}),
    ];
    for objective in &objectives {
        let file = core.join(format!("{:03}.json", objective["id"]));
        std::fs::write(file, objective.to_string()).expect("objective");
    }
    std::fs::write(dir.join(super::FEATURE_BACKLOGS).join("web/1.json"), "{").expect("bad");
    let problems = super::backlog_problems(&dir, &registry, None).join("\n");
    assert!(!problems.contains("objective 1:"), "{problems}");
    assert!(!problems.contains("objective 7"), "{problems}");
    assert!(
        problems.contains("objective 2: undefined feature"),
        "{problems}"
    );
    assert!(problems.contains("objective 3: its feature has no production file"));
    assert!(
        problems.contains("objective 4: it names no feature"),
        "{problems}"
    );
    assert!(
        problems.contains("objectives 5, 6 come after each other"),
        "{problems}"
    );
    assert!(problems.contains("web/1.json"), "{problems}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn objective_with_undefined_feature_fails_closed_with_zero_tasks() {
    let fix = ObjectiveFixture::new("obj_feature_undef", &sample_feature_registry());
    fix.write_objective(
        "001.json",
        &json!({
            "id": 1,
            "title": "Undefined capability",
            "prompt": "Should fail closed.",
            "feature": "cap-undefined"
        }),
    );

    let none = BTreeSet::new();
    let err = super::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect_err("undefined feature must fail closed");
    assert!(
        err.contains("undefined feature") && err.contains("no verification spec"),
        "{err}"
    );
    assert_eq!(
        fix.task_count(),
        0,
        "zero tasks persisted on undefined feature"
    );

    fix.write_objective(
        "001.json",
        &json!({
            "id": 1,
            "title": "Unknown capability",
            "prompt": "Should fail closed.",
            "feature": "cap-does-not-exist"
        }),
    );
    let err_missing = super::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect_err("unknown feature must fail closed");
    assert!(err_missing.contains("unknown feature"), "{err_missing}");
    assert_eq!(
        fix.task_count(),
        0,
        "zero tasks persisted on unknown feature"
    );
}

#[test]
fn objective_lease_collision_rolls_back_atomically_with_zero_tasks() {
    use spawn_core::coord::{
        Acceptance, ContextRef, FileLockLease, Invariant, LeaseMode, LeasePath, NonEmpty, RepoPath,
        Sha256, TaskContract, Text,
    };
    use spawn_postgres::Assignment;

    let fix = ObjectiveFixture::new("obj_feature_collision", &sample_feature_registry());
    let holder = fix
        .store
        .task_assign_contracted(
            &Assignment::new(
                fix.mission_id,
                "ephemeral",
                "w-holder",
                "hold a.rs",
                "default",
            ),
            |task| {
                Ok(TaskContract {
                    task,
                    revision: 1,
                    mission: fix.mission_id,
                    source: Text::new(fix.repo.display().to_string()).expect("source"),
                    base: super::BaseRef {
                        commit: super::CommitId::new(fix.main_oid.clone()).expect("commit"),
                        snapshot: fix.snap_id.parse().expect("snap"),
                    },
                    goal: Text::new("Hold a.rs exclusively").expect("goal"),
                    non_goals: Vec::new(),
                    leases: BTreeSet::from([FileLockLease {
                        path: LeasePath::File(RepoPath::new("crates/demo/src/a.rs").expect("a.rs")),
                        mode: LeaseMode::Exclusive,
                    }]),
                    invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                    acceptance: NonEmpty::new(vec![Acceptance::Review {}]).expect("acc"),
                    context: ContextRef {
                        bundle: Sha256::of(b"holder-bundle"),
                        through_event: 1,
                    },
                    split_from: None,
                })
            },
        )
        .expect("assign holder");
    assert_eq!(fix.task_count(), 1);

    fix.write_objective(
        "001.json",
        &json!({
            "id": 1,
            "title": "Colliding feature",
            "prompt": "Requests exclusive lease on a.rs.",
            "feature": "cap-defined"
        }),
    );
    let none = BTreeSet::new();
    let err = super::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect_err("lease collision must roll back");
    assert!(
        err.contains("23P01") && err.contains(&format!("task {}", holder.task)),
        "{err}"
    );
    assert_eq!(
        fix.task_count(),
        1,
        "rolled back objective assignment leaves zero extra tasks"
    );
}
