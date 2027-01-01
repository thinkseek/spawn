use super::{
    ACTIVE_MEASURE, Attempts, GateRecord, Landing, Outcome, PriorWork, STANDING_RULES, Task,
    attempt_limit, attempts, brief, choose, choose_prioritized, grading_text, holds, is_open,
    load_backlog, metric_lines, next_open, order_problems, overruns, recurring,
    verification_policy_line, workers, yields,
};
use serde_json::json;
use spawn_core::stage_progress::{AbPolicy, AbReason, GateStage, GateStageProgress, ProgressDelta};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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

fn ids(tasks: &[&Task]) -> Vec<u32> {
    tasks.iter().map(|t| t.id).collect()
}

fn overrun_outcome(
    task: i64,
    objective: u32,
    continues: Option<i64>,
    commit: Option<&str>,
    diff: Option<&str>,
) -> Outcome {
    Outcome {
        kind: "task.over_budget".into(),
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
        reason: Some("the task made more than 5 tool calls".into()),
        verdict: None,
        measure: None,
        yielded: None,
    }
}

fn outcome(kind: &str, objective: u32, verdict: Option<&str>) -> Outcome {
    Outcome {
        kind: kind.into(),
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

fn active_abort(objective: u32) -> Outcome {
    let mut a = outcome("task.aborted", objective, None);
    a.measure = Some(ACTIVE_MEASURE.into());
    a
}

fn gated(objective: u32, verdict: &str) -> Outcome {
    outcome("task.gated", objective, Some(verdict))
}

fn mission(workers: u32, tasks: &[(i64, u32, &str)]) -> crate::integrate::Mission {
    serde_json::from_value(json!({
        "id": 4, "gate": "/g", "accept": "gate",
        "objectives": {"backlog": "/b", "resident": "rsi", "workers": workers},
        "tasks": tasks.iter().map(|(id, obj, state)| json!({
            "id": id, "agent_id": format!("agent_worker_objective_{id}"),
            "session_id": format!("session_worker_objective_{id}"),
            "state": state, "objective": obj,
        })).collect::<Vec<_>>(),
    }))
    .expect("mission")
}

#[test]
fn grading_overruns_and_retire_matrix() {
    use spawn_core::grading::{TaskDifficulty, classify_difficulty};

    let mut typo = objective(7, false);
    typo.title = "Typo".into();
    typo.prompt = "Fix the typo in README.md".into();
    assert_eq!(
        classify_difficulty(&grading_text(&typo)).difficulty,
        TaskDifficulty::L1
    );
    let prior = [PriorWork {
        task: 3,
        outcome: Some("rejected".into()),
        reason: Some("ALTER TABLE on schema.sql failed".into()),
        commit: Some("c245db93e981880756015f1efac78939fbbfe11c".into()),
        report: Some("SQL injection auth fix".into()),
    }];
    let with_prior = brief(&typo, None, &prior, &[], None);
    assert_ne!(
        classify_difficulty(&with_prior).difficulty,
        TaskDifficulty::L1
    );
    assert!(
        with_prior.contains("Keep every test the current main has")
            && with_prior.contains("`[lints]` with `workspace = true`")
    );

    let first_ov = overrun_outcome(84, 17, None, Some("aa11bb22"), Some("1 file changed"));
    let ov1 = overruns(std::slice::from_ref(&first_ov))
        .remove(&17)
        .expect("ov1");
    assert!(!holds(&ov1, None));
    let cont_brief = brief(&objective(17, false), None, &[], &[], Some(&ov1));
    assert!(
        cont_brief.contains("continues task #84")
            && cont_brief.contains("continue it, do not redo it")
    );
    let second_ov = overrun_outcome(87, 17, Some(84), None, None);
    let ov2 = overruns(&[first_ov, second_ov]).remove(&17).expect("ov2");
    assert!(holds(&ov2, None) && holds(&ov2, Some(1_000)) && !holds(&ov2, Some(1_001)));
    assert!(brief(&objective(17, false), None, &[], &[], Some(&ov2)).contains("its push failed"));

    let f_no_kind = crate::Flags::parse(
        &[
            "--mission",
            "4",
            "--objective",
            "61",
            "--by",
            "lead",
            "--reason",
            "r",
        ]
        .map(String::from),
    )
    .unwrap();
    assert!(
        super::retire_record(&f_no_kind)
            .unwrap_err()
            .contains("--kind is required")
    );
    let f_ok = crate::Flags::parse(
        &[
            "--mission",
            "4",
            "--objective",
            "61",
            "--kind",
            "landed",
            "--by",
            "lead",
            "--reason",
            "r",
        ]
        .map(String::from),
    )
    .unwrap();
    assert_eq!(
        super::retire_record(&f_ok).unwrap()["kind"],
        json!("landed")
    );
}

#[test]
fn selection_workers_limits_and_metrics_matrix() {
    let mut owner = objective(1, false);
    owner.owner_judged = true;
    let mut dep = objective(4, false);
    dep.after = vec![1];
    let backlog = [owner, objective(2, true), objective(3, false), dep];
    assert_eq!(next_open(&backlog, &[]).map(|t| t.id), Some(2));
    let missed = [landing(
        2,
        Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
    )];
    assert_eq!(
        ids(&choose(
            &backlog,
            &missed,
            &BTreeSet::from([2]),
            &untried(),
            &BTreeSet::new(),
            3
        )),
        vec![3]
    );
    let met = [
        landing(
            2,
            Some("METRIC ingest_total_ns baseline=1200 candidate=1021"),
        ),
        Landing {
            objective: 1,
            metric: None,
            retired: true,
        },
    ];
    assert!(!is_open(&backlog[0], &met));
    assert_eq!(
        ids(&choose(
            &backlog,
            &met,
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::from([3]),
            3
        )),
        vec![4]
    );
    assert_eq!(
        (
            workers(&json!({"workers": 0})),
            workers(&json!({"workers": 3})),
            attempt_limit(None),
            attempt_limit(Some("5")),
            metric_lines("METRIC ingest_total_ns baseline=1573 candidate=1021")[0].candidate
        ),
        (1, 3, 3, 5, Some(1021.0))
    );
    let mut low = objective(10, false);
    low.feature = Some("cap-support".to_string());
    let mut high = objective(11, false);
    high.feature = Some("cap-main".to_string());
    let scores = std::collections::HashMap::from([
        ("cap-support".to_string(), 20),
        ("cap-main".to_string(), 82),
    ]);
    assert_eq!(
        ids(&choose_prioritized(
            &[low, high],
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            &scores,
            2,
        )),
        vec![11, 10]
    );
}

#[test]
fn a3_wsjf_and_aging_prioritizes_fast_and_starved_objectives() {
    // A3 WSJF + 30m anti-starvation aging: 60m-aged P2 (obj 10) outranks fresh P1 (obj 12),
    // while fast P0 (obj 13, est=2m) outranks slow P0 (obj 11, est=25m).
    let mut low_a3 = objective(10, false);
    low_a3.feature = Some("cap-support".to_string());
    let mut high_a3 = objective(11, false);
    high_a3.feature = Some("cap-main".to_string());
    let mut mid = objective(12, false);
    mid.feature = Some("cap-core".to_string());
    let mut fast_p0 = objective(13, false);
    fast_p0.feature = Some("cap-main".to_string());
    let scores_a3 = std::collections::HashMap::from([
        ("cap-support".to_string(), 20),
        ("cap-core".to_string(), 65),
        ("cap-main".to_string(), 82),
    ]);
    let waits = std::collections::HashMap::from([(10, 60 * 60 * 1_000)]);
    let efforts = std::collections::HashMap::from([(11, 25), (13, 2)]);
    let ctx = super::PriorityContext {
        scores: Some(&scores_a3),
        wait_ms: Some(&waits),
        est_effort_min: Some(&efforts),
    };
    assert_eq!(
        ids(&super::choose_prioritized_a3(
            &[low_a3, high_a3, mid, fast_p0],
            &[],
            &BTreeSet::new(),
            &untried(),
            &BTreeSet::new(),
            &ctx,
            4,
        )),
        vec![13, 10, 11, 12]
    );
}

#[test]
fn a3_evolved_scheduler_unlocks_deep_chains_and_avoids_hot_lease_ties() {
    // Same priority band (all P1 score=60):
    // - obj 1, 2: leaf tasks sharing hot file `src/core.rs`
    // - obj 3: independent leaf task (`src/cold.rs`)
    // - obj 20 -> 21 -> 22: deep 3-step critical chain buried at higher ID
    let mut leaf_hot_a = objective(1, false);
    leaf_hot_a.files = vec!["src/core.rs".into()];
    let mut leaf_hot_b = objective(2, false);
    leaf_hot_b.files = vec!["src/core.rs".into()];
    let mut leaf_cold = objective(3, false);
    leaf_cold.files = vec!["src/cold.rs".into()];
    let mut chain_root = objective(20, false);
    chain_root.files = vec!["src/core.rs".into()];
    let mut chain_mid = objective(21, false);
    chain_mid.after = vec![20];
    let mut chain_end = objective(22, false);
    chain_end.after = vec![21];

    let backlog = [
        leaf_hot_a, leaf_hot_b, leaf_cold, chain_root, chain_mid, chain_end,
    ];
    let picked = super::choose_prioritized_a3(
        &backlog,
        &[],
        &BTreeSet::new(),
        &untried(),
        &BTreeSet::new(),
        &super::PriorityContext::default(),
        4,
    );
    // Deep critical chain root (20, depth=3) runs first, then zero-contention leaf (3),
    // then the higher-contention leaves (1, 2) by deterministic id order.
    assert_eq!(ids(&picked), vec![20, 3, 1, 2]);

    // Cycle safety: mutually dependent unlanded tasks must not recurse infinitely.
    let mut cyc_a = objective(30, false);
    cyc_a.after = vec![31];
    let mut cyc_b = objective(31, false);
    cyc_b.after = vec![30];
    let ready_leaf = objective(32, false);
    let cyc_backlog = [cyc_a, cyc_b, ready_leaf];
    let cyc_picked = super::choose_prioritized_a3(
        &cyc_backlog,
        &[],
        &BTreeSet::new(),
        &untried(),
        &BTreeSet::new(),
        &super::PriorityContext::default(),
        2,
    );
    assert_eq!(ids(&cyc_picked), vec![32]);
}

fn test_splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[allow(clippy::cast_precision_loss)]
fn simulate_uncertain_schedule(
    tasks: &[Task],
    scores: &std::collections::HashMap<String, u32>,
    durs: &BTreeMap<u32, f64>,
    workers: usize,
    use_live: bool,
) -> (f64, f64) {
    let (mut landings, mut in_flight) = (Vec::<Landing>::new(), BTreeMap::<u32, f64>::new());
    let (mut now, mut w_flow) = (0.0, 0.0);
    let (att, held) = (BTreeMap::new(), BTreeSet::new());
    let by_id: BTreeMap<u32, &Task> = tasks.iter().map(|t| (t.id, t)).collect();
    let ctx = super::PriorityContext {
        scores: Some(scores),
        ..super::PriorityContext::default()
    };
    while landings.len() < tasks.len() {
        if in_flight.len() < workers {
            let fids: BTreeSet<u32> = in_flight.keys().copied().collect();
            let mut active: BTreeSet<&str> = BTreeSet::new();
            for &fid in &fids {
                for f in &by_id[&fid].files {
                    active.insert(f.as_str());
                }
            }
            let ranked: Vec<&Task> = if use_live {
                super::choose_prioritized_a3(tasks, &landings, &fids, &att, &held, &ctx, usize::MAX)
            } else {
                let landed: BTreeSet<u32> = landings.iter().map(|l| l.objective).collect();
                let mut open: Vec<&Task> = tasks
                    .iter()
                    .filter(|t| {
                        !landed.contains(&t.id)
                            && !fids.contains(&t.id)
                            && t.after.iter().all(|d| landed.contains(d))
                    })
                    .collect();
                open.sort_by_key(|t| {
                    let sc = t
                        .feature
                        .as_deref()
                        .and_then(|f| scores.get(f).copied())
                        .unwrap_or(0);
                    let (r, w) = spawn_core::feature_priority::wsjf_priority_key(sc, 0, 1);
                    (r, w, t.id)
                });
                open
            };
            for t in ranked {
                if in_flight.len() >= workers {
                    break;
                }
                if t.files.iter().any(|f| active.contains(f.as_str())) {
                    continue;
                }
                in_flight.insert(t.id, now + durs[&t.id]);
                for f in &t.files {
                    active.insert(f.as_str());
                }
            }
        }
        now = in_flight.values().copied().min_by(f64::total_cmp).unwrap();
        let done: Vec<u32> = in_flight
            .iter()
            .filter_map(|(&id, &fin)| (fin <= now + 1e-9).then_some(id))
            .collect();
        for id in done {
            in_flight.remove(&id);
            landings.push(landing(id, None));
            let sc = by_id[&id]
                .feature
                .as_deref()
                .and_then(|f| scores.get(f).copied())
                .unwrap_or(0);
            w_flow += (if sc >= 75 {
                4.0
            } else if sc >= 50 {
                2.0
            } else {
                1.0
            }) * now;
        }
    }
    (now.max(1e-6), w_flow)
}

#[allow(clippy::cast_precision_loss)]
fn gen_uncertain_topology(idx: u64) -> (Vec<Task>, std::collections::HashMap<String, u32>, usize) {
    let mut rng = 0x054a_9f98u64.wrapping_add(idx);
    let next_f64 = |s: &mut u64| ((test_splitmix(s) >> 11) as f64) / ((1u64 << 53) as f64);
    let range_u = |s: &mut u64, lo: usize, hi: usize| {
        lo + usize::try_from(test_splitmix(s) % u64::try_from(hi - lo + 1).unwrap_or(1))
            .unwrap_or(0)
    };
    let (mut tasks, mut scores) = (Vec::new(), std::collections::HashMap::new());
    let workers = range_u(&mut rng, 4, 8);
    if idx.is_multiple_of(2) {
        for k in 0..16u32 {
            let mut t = objective(k + 1, false);
            t.files = if k.is_multiple_of(2) {
                vec!["hot_core".into(), format!("leaf_{}", k % 4)]
            } else {
                vec![format!("ind_{}", k % 5)]
            };
            let f = format!("f_{}", k + 1);
            scores.insert(f.clone(), [55u32, 60, 65][range_u(&mut rng, 0, 2)]);
            t.feature = Some(f);
            tasks.push(t);
        }
        let mut prev = None;
        for k in 0..6u32 {
            let mut t = objective(100 + k, false);
            t.after = prev.into_iter().collect();
            t.files = if k == 0 {
                vec!["hot_core".into(), "chain_0".into()]
            } else {
                vec![format!("chain_{}", k % 2)]
            };
            let f = format!("f_{}", 100 + k);
            scores.insert(f.clone(), [60u32, 65, 70][range_u(&mut rng, 0, 2)]);
            t.feature = Some(f);
            tasks.push(t);
            prev = Some(100 + k);
        }
    } else {
        let n = range_u(&mut rng, 26, 36);
        let mut ids: Vec<u32> = (1..=u32::try_from(n).unwrap_or(32)).collect();
        for i in (1..ids.len()).rev() {
            let j = range_u(&mut rng, 0, i);
            ids.swap(i, j);
        }
        for (pos, &oid) in ids.iter().enumerate() {
            let mut t = objective(oid, false);
            if pos >= 4 && next_f64(&mut rng) < 0.55 {
                let pool = if next_f64(&mut rng) < 0.6 {
                    pos.min(6)
                } else {
                    pos
                };
                t.after.push(ids[range_u(&mut rng, 0, pool - 1)]);
            }
            t.files = if next_f64(&mut rng) < 0.45 {
                vec![
                    format!("hot_{}", range_u(&mut rng, 0, 1)),
                    format!("mod_{}", range_u(&mut rng, 0, 11)),
                ]
            } else {
                vec![format!("mod_{}", range_u(&mut rng, 0, 11))]
            };
            let f = format!("f_{oid}");
            scores.insert(f.clone(), [35u32, 55, 60, 65, 80][range_u(&mut rng, 0, 4)]);
            t.feature = Some(f);
            tasks.push(t);
        }
    }
    (tasks, scores, workers)
}

#[test]
#[allow(clippy::cast_precision_loss)]
fn a3_evolved_scheduler_beats_legacy_wsjf_under_zero_oracle_uncertain_durations() {
    let next_f64 = |s: &mut u64| ((test_splitmix(s) >> 11) as f64) / ((1u64 << 53) as f64);
    let (mut mk_gain_sum, mut wf_gain_sum) = (0.0, 0.0);
    for i in 0..24u64 {
        let (tasks, scores, workers) = gen_uncertain_topology(i);
        for ds in [0x65u64, 0xca, 0x12f] {
            let mut dr = 0x054a_9f98u64 ^ i.wrapping_mul(0x000f_4243) ^ ds;
            let durs: BTreeMap<u32, f64> = tasks
                .iter()
                .map(|t| {
                    let u1 = next_f64(&mut dr).max(1e-12);
                    let u2 = next_f64(&mut dr);
                    let z = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
                    (t.id, (3.5 + 0.65 * z).exp().clamp(8.0, 300.0))
                })
                .collect();
            let (b_mk, b_wf) = simulate_uncertain_schedule(&tasks, &scores, &durs, workers, false);
            let (e_mk, e_wf) = simulate_uncertain_schedule(&tasks, &scores, &durs, workers, true);
            mk_gain_sum += (b_mk - e_mk) / b_mk;
            wf_gain_sum += (b_wf - e_wf) / b_wf;
        }
    }
    assert!(
        mk_gain_sum / 72.0 > 0.02,
        "expected >2% makespan reduction, got {}",
        mk_gain_sum / 72.0
    );
    assert!(
        wf_gain_sum / 72.0 > 0.01,
        "expected >1% weighted-flow reduction, got {}",
        wf_gain_sum / 72.0
    );
}

#[test]
fn attempts_yields_mission4_fixtures_and_order_problems_matrix() {
    // 1. Evidence-against-work counting & yields.
    let outcomes = [
        gated(1, "rejected"),
        gated(1, "incompatible"),
        active_abort(1),
        gated(1, "conflict"),
        outcome("task.aborted", 1, None),
        gated(1, "host_fault"),
        gated(2, "rejected"),
        outcome("task.cancelled", 2, None),
        gated(2, "rejected"),
    ];
    let tried = attempts(&outcomes);
    assert_eq!(
        tried[&1].failures,
        ["rejected", "incompatible", "aborted over budget"]
    );
    assert_eq!(
        tried[&2],
        Attempts {
            yields: 1,
            failures: vec!["rejected".into()]
        }
    );
    let stuck = mission(2, &[(127, 1, "revise"), (128, 2, "reported")]);
    let y = yields(&stuck, &tried, 3, &BTreeSet::new());
    assert_eq!(y.len(), 1);
    assert_eq!((y[0].task, y[0].objective), (127, 1));
    assert!(yields(&stuck, &tried, 3, &BTreeSet::from([127])).is_empty());
    let mut rej3 = mission(1, &[(200, 30, "revise")]);
    rej3.gate_rejections = 3;
    rej3.gate_rejection_objective = Some(30);
    assert_eq!(
        yields(&rej3, &tried, 99, &BTreeSet::new())[0].rejections,
        Some(3)
    );

    // 2. Live Mission-4 outcome fixtures (23:05 and 04:47).
    let o1: Vec<Outcome> = serde_json::from_str(include_str!(
        "../tests/data/mission-4-outcomes-2026-11-07T23-05-46.json"
    ))
    .expect("m4 23:05");
    let t1 = attempts(&o1);
    assert_eq!(t1[&19].failures, ["incompatible"]);
    assert_eq!(t1[&23].failures, ["rejected"]);
    let bl: Vec<Task> = [19, 21, 23, 25, 26].map(|id| objective(id, false)).to_vec();
    assert_eq!(
        ids(&choose(
            &bl,
            &[],
            &BTreeSet::from([19, 21]),
            &t1,
            &BTreeSet::new(),
            1
        )),
        vec![25]
    );

    let o2: Vec<Outcome> = serde_json::from_str(include_str!(
        "../tests/data/mission-4-outcomes-2026-11-08T04-47-05.json"
    ))
    .expect("m4 04:47");
    let t2 = attempts(&o2);
    assert_eq!(t2[&25].failures, ["rejected"]);
    assert_eq!(t2[&23].failures, ["rejected"]);
    assert!(
        yields(
            &mission(3, &[(166, 25, "revise"), (167, 23, "revise")]),
            &t2,
            3,
            &BTreeSet::new()
        )
        .is_empty()
    );

    // 3. Order problems: missing dep, cycles, self-cycle, dense 200-node DAG, real repo backlog.
    let mk = |id: u32, after: &[u32]| {
        let mut t = objective(id, false);
        t.after = after.to_vec();
        t
    };
    assert_eq!(
        order_problems(&[mk(28, &[30]), mk(30, &[28]), mk(33, &[99])]).len(),
        2
    );
    assert_eq!(order_problems(&[mk(30, &[30])]).len(), 1);
    let dense: Vec<Task> = (1..=200)
        .map(|id| mk(id, &(1..id).collect::<Vec<_>>()))
        .collect();
    assert!(order_problems(&dense).is_empty());
    let repo_bl = load_backlog(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rsi/backlog"))
        .expect("repo backlog");
    assert!(order_problems(&repo_bl).is_empty());
    assert_eq!(repo_bl.iter().find(|t| t.id == 32).expect("32").after, [28]);
}

#[test]
fn backlog_kind_and_adt_contract_matrix() {
    use super::{AdtContract, Direction, ObjectiveKind, task_of};

    // 1. ObjectiveKind & AdtContract parsing + brief rendering.
    let rec = task_of(
        r#"{"id":1,"prompt":"p","kind":"recurring","metric":"ns","target":900}"#,
        "t.json",
    )
    .unwrap();
    assert_eq!(
        rec.kind,
        ObjectiveKind::Recurring {
            metric: "ns".into(),
            target: 900.0,
            dir: Direction::Lower
        }
    );
    assert!(rec.meets(900.0) && !rec.meets(901.0));
    assert!(task_of(r#"{"id":1,"prompt":"p","kind":"recurring","recurring":false,"metric":"ns","target":1}"#, "t.json").is_err());
    let adt_task = task_of(
        r#"{"id":7,"prompt":"p","adt_contract":{"summary":" one enum ","types":["enum K"],"invariants":["inv"]}}"#,
        "t.json",
    )
    .unwrap();
    assert_eq!(
        adt_task.adt_contract,
        Some(AdtContract {
            summary: "one enum".into(),
            types: vec!["enum K".into()],
            invariants: vec!["inv".into()]
        })
    );
    assert!(brief(&adt_task, None, &[], &[], None).contains("ADT contract: one enum"));
    for bad in [
        r#"{"id":1,"prompt":"p","adt_contract":{"summary":"   "}}"#,
        r#"{"id":1,"prompt":"p","adt_contract":{"summary":"s","extra":1}}"#,
        r#"{"id":1,"prompt":"p","owner_judged":"yes"}"#,
    ] {
        assert!(task_of(bad, "t.json").is_err(), "{bad}");
    }
}

#[test]
fn mirror_backlog_and_problems_matrix() {
    use super::{BacklogAt, mirror_directory};
    use crate::sources::test_git;

    assert!(mirror_directory("../x").is_err() && mirror_directory("rsi/backlog/web-ui/").is_ok());
    let dir = std::env::temp_dir().join(format!(
        "spawn-mirror-bl-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(load_backlog(&dir.join("gone")).is_err());
    let work = dir.join("acme");
    let bl = work.join("rsi/backlog/core");
    std::fs::create_dir_all(&bl).unwrap();
    for (name, body) in [
        ("001.json", r#"{"id":1,"title":"One","prompt":"Do."}"#),
        (
            "002.json",
            r#"{"id":2,"title":"Two","prompt":"Fast.","kind":"recurring","metric":"ms","target":100,"feature":"cap-e"}"#,
        ),
    ] {
        std::fs::write(bl.join(name), body).unwrap();
    }
    let wp = work.display().to_string();
    for args in [
        &["init", "-q", "-b", "main", &wp][..],
        &["-C", &wp, "add", "-A"],
        &["-C", &wp, "commit", "-q", "-m", "bl"],
    ] {
        test_git(args).unwrap();
    }
    let root = dir.join("root");
    let mirror = crate::sources::mirror_path(&root, Some(&wp)).unwrap();
    std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    test_git(&["clone", "-q", "--bare", &wp, &mirror.display().to_string()]).unwrap();
    let loaded = BacklogAt::Mirror {
        mirror,
        directory: "rsi/backlog/core".into(),
    }
    .load()
    .unwrap();
    assert_eq!(loaded.len(), 2);
    let m: crate::integrate::Mission = serde_json::from_value(json!({
        "id": 4, "gate": "/g", "accept": "gate", "source": wp,
        "objectives": {"backlog": "rsi/backlog/core", "resident": "acme_core"},
    }))
    .unwrap();
    assert!(!recurring(Some(&root), &m, 1) && recurring(Some(&root), &m, 2));

    // backlog_problems check.
    let reg: super::FeatureRegistry = serde_json::from_value(sample_feature_registry()).unwrap();
    let core = dir.join(super::FEATURE_BACKLOGS).join("core");
    std::fs::create_dir_all(&core).unwrap();
    std::fs::create_dir_all(dir.join("crates/demo/src")).unwrap();
    std::fs::write(dir.join("crates/demo/src/a.rs"), "pub fn a() {}\n").unwrap();
    for (file, body) in [
        (
            "001.json",
            r#"{"id":1,"title":"ok","prompt":"p","feature":"cap-defined"}"#,
        ),
        (
            "002.json",
            r#"{"id":2,"title":"u","prompt":"p","feature":"cap-undefined"}"#,
        ),
        ("003.json", r#"{"id":3,"title":"n","prompt":"p"}"#),
    ] {
        std::fs::write(core.join(file), body).unwrap();
    }
    let probs = super::backlog_problems(&dir, &reg, None).join("\n");
    assert!(
        !probs.contains("objective 1:")
            && probs.contains("objective 2: undefined feature")
            && probs.contains("objective 3: it names no feature")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backlog_problems_report_objective_intent_mismatch_with_feature_acceptance() {
    let dir = crate::test_scratch::TestScratch::new("objectives", "backlog-intent");
    let reg: super::FeatureRegistry = serde_json::from_value(sample_feature_registry()).unwrap();
    let core = dir.join(super::FEATURE_BACKLOGS).join("core");
    std::fs::create_dir_all(&core).unwrap();
    std::fs::create_dir_all(dir.join("crates/demo/src")).unwrap();
    std::fs::write(dir.join("crates/demo/src/a.rs"), "pub fn a() {}\n").unwrap();
    let bad_intent = r#"{"id":1,"title":"bad","prompt":"p","feature":"cap-defined","intent":{
        "id":"obj-1","must_hold":["deliver the feature"],"must_not":["skip checks"],
        "witnesses":[
            {"polarity":"positive","id":"p1","claim":"ok","oracle":{"kind":"check","name":"other-check"}},
            {"polarity":"counterexample","id":"c1","claim":"bad","oracle":{"kind":"check","name":"other-check"}}
        ]}}"#;
    let good_intent = r#"{"id":2,"title":"good","prompt":"p","feature":"cap-defined","intent":{
        "id":"obj-2","must_hold":["deliver the feature"],"must_not":["skip checks"],
        "witnesses":[
            {"polarity":"positive","id":"p1","claim":"ok","oracle":{"kind":"check","name":"clippy"}},
            {"polarity":"counterexample","id":"c1","claim":"bad","oracle":{"kind":"check","name":"clippy"}}
        ]}}"#;
    std::fs::write(core.join("001.json"), bad_intent).unwrap();
    std::fs::write(core.join("002.json"), good_intent).unwrap();
    let probs = super::backlog_problems(&dir, &reg, None).join("\n");
    assert!(
        probs.contains("objective 1")
            && probs.contains("contract intent refused")
            && probs.contains("witness_acceptance_unmatched"),
        "{probs}"
    );
    assert!(!probs.contains("objective 2"), "{probs}");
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
        let (repo, gate, ws_root) = (dir.join("repo"), dir.join("gate"), dir.join("ws"));
        let (backlog, reg_dir, cas_dir) = (
            repo.join("rsi/backlog"),
            repo.join("docs/feature-map"),
            ws_root.join(".d6/cas"),
        );
        for d in [
            &backlog,
            &reg_dir,
            &gate,
            &ws_root,
            &repo.join("crates/demo/src"),
        ] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        for check in ["check-clippy.sh", "check-tests.sh"] {
            std::fs::write(gate.join(check), "#!/bin/sh\n").expect("check");
        }
        let _ = spawn_cas::Store::open(&cas_dir).expect("cas");
        std::fs::write(repo.join("crates/demo/src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(repo.join("crates/demo/src/b.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(
            repo.join("crates/demo/src/shared.rs"),
            "pub fn shared() {}\n",
        )
        .unwrap();
        std::fs::write(
            reg_dir.join("registry.json"),
            serde_json::to_vec_pretty(registry).unwrap(),
        )
        .unwrap();

        let rs = repo.display().to_string();
        test_git(&["init", "-q", "-b", "main", &rs]).unwrap();
        test_git(&["-C", &rs, "add", "-A"]).unwrap();
        test_git(&["-C", &rs, "commit", "-q", "-m", "init"]).unwrap();
        let main_oid = test_git(&["-C", &rs, "rev-parse", "refs/heads/main"]).unwrap();

        let schema = spawn_postgres::testing::TestSchema::new(case);
        let store = schema.store();
        let snap_id = Sha256::of(format!("snap-{main_oid}").as_bytes()).to_string();
        let tree_id = Sha256::of(format!("tree-{main_oid}").as_bytes()).to_string();
        store
            .record_snapshot(&snap_id, &main_oid, &tree_id, &[], &rs, 1_000)
            .unwrap();
        store
            .resident_propose_in("rsi", "Objective resident", Some("workers"))
            .unwrap();
        store.resident_approve("rsi").unwrap();
        let mission_id = store
            .mission_add("contracted-obj", &json!([rs]), "human")
            .unwrap();
        store
            .mission_configure(
                mission_id,
                Some(&gate.display().to_string()),
                "gate",
                None,
                Some(&json!({"backlog": backlog.display().to_string(), "resident": "rsi", "workers": 4})),
                &[],
            )
            .unwrap();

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
            serde_json::to_vec_pretty(body).unwrap(),
        )
        .unwrap();
    }

    pub(super) fn mission_snapshot(&self) -> super::Mission {
        let ms: Vec<super::Mission> =
            serde_json::from_value(self.store.gated_missions().unwrap()).unwrap();
        ms.into_iter()
            .find(|m| m.id == self.mission_id)
            .expect("mission")
    }

    pub(super) fn task_count(&self) -> i64 {
        let mut c = postgres::Client::connect(self.schema.url(), postgres::NoTls).unwrap();
        c.batch_execute(&format!("set search_path to {}", self.schema.name()))
            .unwrap();
        c.query_one(
            "select count(*) from mission_tasks where mission_id = $1",
            &[&self.mission_id],
        )
        .unwrap()
        .get(0)
    }
}

pub(super) fn sample_feature_registry() -> serde_json::Value {
    json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "Demo", "description": "Test", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-defined", "title": "Defined", "kind": "capability", "summary": "Verified",
             "files": ["crates/demo/src/a.rs", "crates/demo/src/shared.rs", "crates/demo/tests/unit.rs"],
             "verification": {"check": {"kind": "check", "name": "clippy"}, "invariants": ["no_build_time_code"]}},
            {"id": "cap-sibling", "title": "Sibling", "kind": "capability", "summary": "Shared",
             "files": ["crates/demo/src/b.rs", "crates/demo/src/shared.rs"],
             "verification": {"check": {"kind": "test", "command": "cargo test -p demo"}, "invariants": []}},
            {"id": "cap-undefined", "title": "Undefined", "kind": "capability", "summary": "No spec",
             "files": ["crates/demo/src/b.rs"]}
        ]
    })
}

#[test]
fn contracted_objective_assignment_pg_cas_fail_closed_and_lease_collision() {
    use crate::coord_store::cas::{ContextCas, digest_of};
    use spawn_core::coord::{
        Acceptance, FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath, Text,
    };

    let none = BTreeSet::new();
    // 1. Undefined/unknown feature fails closed with 0 tasks; uncontractable skipped when a valid next exists.
    let f1 = ObjectiveFixture::new("obj_contract_matrix", &sample_feature_registry());
    f1.write_objective(
        "001.json",
        &json!({"id": 1, "title": "U", "prompt": "p", "feature": "cap-undefined"}),
    );
    assert!(
        super::assign_next(&f1.store, Some(&f1.ws_root), &f1.mission_snapshot(), &none)
            .unwrap_err()
            .contains("undefined feature")
    );
    assert_eq!(f1.task_count(), 0);
    f1.write_objective(
        "001.json",
        &json!({"id": 1, "title": "M", "prompt": "p", "feature": "cap-missing"}),
    );
    assert!(
        super::assign_next(&f1.store, Some(&f1.ws_root), &f1.mission_snapshot(), &none)
            .unwrap_err()
            .contains("unknown feature")
    );
    assert_eq!(f1.task_count(), 0);

    // 2. Valid defined feature + hand-written objective: contract + CAS pins + lease modes + skip bad 001.
    f1.write_objective(
        "002.json",
        &json!({"id": 2, "title": "D", "prompt": "p", "feature": "cap-defined"}),
    );
    f1.write_objective("003.json", &json!({"id": 3, "title": "H", "prompt": "p"}));
    let assigned =
        super::assign_next(&f1.store, Some(&f1.ws_root), &f1.mission_snapshot(), &none).unwrap();
    assert_eq!(assigned.len(), 2);
    let held = f1
        .store
        .task_contract_held(assigned[0])
        .unwrap()
        .expect("contract");
    assert_eq!((held.revision, held.contract.leases.len()), (1, 5));
    assert_eq!(held.contract.base.commit.as_str(), f1.main_oid);
    assert_eq!(held.contract.base.snapshot.to_string(), f1.snap_id);
    assert_eq!(
        held.contract.acceptance.as_slice(),
        [Acceptance::Check {
            name: Text::new("clippy").unwrap()
        }]
    );
    assert!(
        held.contract
            .invariants
            .contains(&Invariant::NoBuildTimeCode {})
    );
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/src/a.rs").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    let cas = ContextCas::open(&f1.cas_dir).unwrap();
    assert!(cas.get(&held.digest).unwrap().is_some());
    assert!(
        cas.pinned(assigned[0])
            .unwrap()
            .contains(&digest_of(&held.digest))
    );
    assert!(f1.store.task_contract_held(assigned[1]).unwrap().is_none());

    // 3. Another objective requesting exclusive lease on a.rs is deferred by the
    // fold-aware pre-check: it never reaches Postgres, so no 23P01 storm and no
    // sequence burn; the candidate is simply skipped for this tick.
    let _ = std::fs::remove_file(f1.repo.join("rsi/backlog/001.json"));
    f1.write_objective(
        "004.json",
        &json!({"id": 4, "title": "Collide", "prompt": "p", "feature": "cap-defined"}),
    );
    let before = f1.task_count();
    let deferred =
        super::assign_next(&f1.store, Some(&f1.ws_root), &f1.mission_snapshot(), &none).unwrap();
    assert!(
        deferred.is_empty(),
        "colliding objective must defer, got {deferred:?}"
    );
    assert_eq!(f1.task_count(), before);

    // The Postgres 23P01 fence remains the atomic race fence.
    assert_lease_23p01_fence_intact(&f1, &held.contract, assigned[0], before);
}

fn assert_lease_23p01_fence_intact(
    f1: &ObjectiveFixture,
    contract: &spawn_core::coord::TaskContract,
    holder: i64,
    before: i64,
) {
    let fence_assignment = spawn_postgres::ObjectiveAssignment {
        mission: f1.mission_id,
        objective: 4,
        scenario: None,
        brief: "p",
        continues: None,
        model: "default",
        difficulty: 2,
        preset: None,
        classification: None,
    };
    let fence_err = f1
        .store
        .objective_assign_contracted(&fence_assignment, |task| {
            let mut next = contract.clone();
            next.task = task;
            Ok(next)
        })
        .unwrap_err();
    let fence_msg = fence_err.to_string();
    assert!(
        fence_msg.contains("collide with those task")
            && fence_msg.contains(&format!("task {holder}")),
        "{fence_msg}"
    );
    assert_eq!(f1.task_count(), before);
}

#[test]
fn conflicting_sibling_lease_overlap_matrix() {
    use spawn_core::coord::Sibling;
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath};

    let lease = |path: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::File(RepoPath::new(path).unwrap()),
        mode,
    };
    let dir = |path: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::Dir(RepoPath::new(path).unwrap()),
        mode,
    };
    let sibling = |task: i64, l: FileLockLease| Sibling { task, lease: l };
    let siblings = |items: Vec<Sibling>| items.into_iter().collect::<BTreeSet<_>>();

    // Exclusive/exclusive file overlap reports the holder task.
    let want = vec![lease("crates/demo/src/a.rs", LeaseMode::Exclusive)];
    let held = siblings(vec![sibling(
        7,
        lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
    )]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), Some(7));

    // A directory lease covers files beneath it (exclusive/exclusive).
    let want = vec![lease("crates/demo/src/a.rs", LeaseMode::Exclusive)];
    let held = siblings(vec![sibling(
        9,
        dir("crates/demo/src", LeaseMode::Exclusive),
    )]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), Some(9));

    // Exclusive wanted lease conflicts with a shared overlapping holder.
    let want = vec![lease("crates/demo/src/shared.rs", LeaseMode::Exclusive)];
    let held = siblings(vec![sibling(
        11,
        lease("crates/demo/src/shared.rs", LeaseMode::Shared),
    )]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), Some(11));

    // Shared/shared overlap is allowed.
    let want = vec![lease("crates/demo/src/shared.rs", LeaseMode::Shared)];
    let held = siblings(vec![sibling(
        12,
        lease("crates/demo/src/shared.rs", LeaseMode::Shared),
    )]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), None);

    // Disjoint paths never conflict, even when both are exclusive.
    let want = vec![lease("crates/demo/src/a.rs", LeaseMode::Exclusive)];
    let held = siblings(vec![sibling(
        13,
        lease("crates/demo/src/b.rs", LeaseMode::Exclusive),
    )]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), None);

    // Multiple wanted leases: the first conflicting holder wins.
    let want = vec![
        lease("crates/demo/src/other.rs", LeaseMode::Exclusive),
        lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
    ];
    let held = siblings(vec![
        sibling(20, lease("crates/demo/src/b.rs", LeaseMode::Exclusive)),
        sibling(21, lease("crates/demo/src/a.rs", LeaseMode::Exclusive)),
    ]);
    assert_eq!(super::conflicting_sibling_lease(&want, &held), Some(21));
}

#[test]
fn mission_lease_prefilter_skips_held_and_newly_assigned_conflicts() {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, Sibling};

    let reg: super::FeatureRegistry = serde_json::from_value(sample_feature_registry()).unwrap();
    let held_lease = FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/src/shared.rs").unwrap()),
        mode: LeaseMode::Exclusive,
    };
    let pf = super::MissionLeasePrefilter {
        registry: reg.clone(),
        label: "test-registry".into(),
        siblings: BTreeSet::from([Sibling {
            task: 100,
            lease: held_lease,
        }]),
    };

    let mut t_defined = objective(1, false);
    t_defined.feature = Some("cap-defined".into());
    let mut t_sibling = objective(2, false);
    t_sibling.feature = Some("cap-sibling".into());
    let mut t_missing = objective(3, false);
    t_missing.feature = Some("cap-missing".into());

    // Held exclusive lease on shared.rs blocks both cap-defined and cap-sibling.
    let leases_defined = pf.wanted_leases(&t_defined).expect("cap-defined leases");
    assert!(
        pf.conflicts(&leases_defined),
        "held exclusive lease on shared.rs must conflict with cap-defined"
    );
    let leases_sibling = pf.wanted_leases(&t_sibling).expect("cap-sibling leases");
    assert!(
        pf.conflicts(&leases_sibling),
        "held exclusive lease on shared.rs must conflict with cap-sibling"
    );
    assert!(pf.wanted_leases(&t_missing).is_none());

    // With no held leases, assigning cap-defined (exclusive on a.rs, shared on shared.rs)
    // updates the snapshot so another exclusive candidate on a.rs conflicts immediately,
    // while cap-sibling (shared on shared.rs, b.rs) remains compatible in the same tick.
    let mut empty_pf = super::MissionLeasePrefilter {
        registry: reg,
        label: "test-registry".into(),
        siblings: BTreeSet::new(),
    };
    assert!(!empty_pf.conflicts(&leases_defined));
    empty_pf.record_assigned(101, leases_defined.clone());
    assert!(
        empty_pf.conflicts(&leases_defined),
        "second candidate overlapping cap-defined's exclusive lease in same tick must conflict"
    );
    assert!(
        !empty_pf.conflicts(&leases_sibling),
        "cap-sibling sharing only shared.rs must stay compatible in same tick"
    );
}

fn rec(task: i64, reached: GateStage, failed: usize, d: Option<ProgressDelta>) -> GateRecord {
    GateRecord {
        task,
        verdict: "rejected".into(),
        stage_progress: Some(GateStageProgress {
            reached,
            failed_checks: failed,
        }),
        progress_delta: d,
        ..GateRecord::default()
    }
}

#[test]
fn verification_policy_renders_all_three_classes() {
    let line = |p| verification_policy_line(p).to_string();
    assert!(line(AbPolicy::DirectVerify {}).contains("direct_verify"));
    assert!(
        line(AbPolicy::PairedAbRequired {
            reason: AbReason::PerformanceOrTuningClaim {}
        })
        .contains(">=1.05x improved or >=0.95x neutral plateau")
    );
    let meta = line(AbPolicy::MetaAbLocked {
        reason: AbReason::MetaVerificationSurface {},
    });
    assert!(meta.contains("meta_ab_locked") && meta.contains("never edit calibration fixtures"));
    let d = brief(&objective(1, false), None, &[], &[], None);
    assert!(
        d.contains("Verification policy: direct_verify")
            && d.contains("spawn context preflight --repo-root .")
            && d.contains("(<50ms L1 check)")
    );
    assert!(brief(&objective(2, true), None, &[], &[], None).contains("paired_ab_required"));
    let mut perf = objective(3, false);
    perf.title = "perf: cut latency".into();
    assert!(brief(&perf, None, &[], &[], None).contains("paired_ab_required"));
    let mut fix = objective(4, false);
    fix.title = "fix(dispatch): x".into();
    assert!(brief(&fix, None, &[], &[], None).contains("direct_verify"));
}

#[test]
fn gradient_render_and_repeated_stall_stop_loss() {
    let stalled = vec![
        rec(9, GateStage::Build {}, 2, Some(ProgressDelta::Stalled {})),
        rec(8, GateStage::Build {}, 2, Some(ProgressDelta::Stalled {})),
    ];
    let t = brief(&objective(9, false), None, &[], &stalled, None);
    assert!(
        t.contains("[stage=build, failed=2, delta=stalled]")
            && t.contains("Previous attempts stalled/regressed")
    );
    let regressed = vec![
        rec(
            9,
            GateStage::ContractHygiene {},
            4,
            Some(ProgressDelta::Regressed {}),
        ),
        rec(8, GateStage::Build {}, 1, Some(ProgressDelta::Regressed {})),
    ];
    let t = brief(&objective(9, false), None, &[], &regressed, None);
    assert!(
        t.contains("[stage=contract_hygiene, failed=4, delta=regressed]")
            && t.contains("Stop-loss")
    );
    let one = vec![rec(
        9,
        GateStage::Build {},
        2,
        Some(ProgressDelta::Stalled {}),
    )];
    assert!(!brief(&objective(9, false), None, &[], &one, None).contains("Stop-loss"));
    let mixed = vec![
        rec(
            10,
            GateStage::TestList {},
            0,
            Some(ProgressDelta::Advanced {}),
        ),
        rec(9, GateStage::Build {}, 2, Some(ProgressDelta::Stalled {})),
    ];
    assert!(!brief(&objective(9, false), None, &[], &mixed, None).contains("Stop-loss"));
}

#[test]
fn brief_requires_kept_regression_tests_for_fixes_refactors_and_optimizations() {
    let text = brief(&objective(17, false), None, &[], &[], None);
    assert!(text.contains(
        "For any bug fix, structural refactor, or optimization, add and keep focused unit or \
         regression tests in the crate covering the changed behavior and edge cases"
    ));
}

#[test]
fn standing_rules_align_with_delivery_footer_commit_directive() {
    assert!(!STANDING_RULES.contains("Do not run git commands"));
    assert!(!STANDING_RULES.contains("the host commits your workspace"));
    assert!(STANDING_RULES.contains("git add -f .spawn/handoff.json"));
    assert!(STANDING_RULES.contains("never commit `.spawn/context/`"));
    assert!(crate::agent_jobs::HANDOFF_FOOTER.contains("git add -f .spawn/handoff.json"));
}

#[test]
fn objective_files_extend_feature_contract_leases_and_reject_protected_paths() {
    use spawn_core::coord::{LeaseMode, LeasePath, RepoPath};
    use spawn_core::feature_coverage::FeatureRegistry;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reg_bytes =
        std::fs::read(root.join("docs/feature-map/registry.json")).expect("read registry");
    let registry: FeatureRegistry =
        serde_json::from_slice(&reg_bytes).expect("parse feature registry");
    let backlog = load_backlog(&root.join("docs/feature-map/backlog/spawn")).expect("load spawn");
    let obj1 = backlog.iter().find(|t| t.id == 1).expect("objective 1");
    assert!(obj1.files.iter().any(|f| f == "spec/intent/"));

    let spec = super::derive_feature_contract_spec(
        obj1.feature.as_deref().expect("feature"),
        &registry,
        "registry",
        &obj1.files,
    )
    .expect("derive objective 1 contract");

    let lib_rs = LeasePath::File(RepoPath::new("crates/spawn-core/src/lib.rs").unwrap());
    let verified_dir = LeasePath::Dir(RepoPath::new("crates/spawn-core/src/verified").unwrap());
    let intent_dir = LeasePath::Dir(RepoPath::new("spec/intent").unwrap());
    assert!(
        spec.leases
            .iter()
            .any(|l| l.path == lib_rs && l.mode == LeaseMode::Shared)
    );
    assert!(
        spec.leases
            .iter()
            .any(|l| l.path == verified_dir && l.mode == LeaseMode::Exclusive)
    );
    assert!(
        spec.leases
            .iter()
            .any(|l| l.path == intent_dir && l.mode == LeaseMode::Exclusive)
    );

    // Reject globs and protected paths.
    for bad in [
        "spec/intent/*.ca",
        "rsi/scenarios/001.sh",
        "scripts/rsi/gate.sh",
        "scripts/e2e.sh",
        ".spawn/handoff.json",
    ] {
        let mut leases = spec.leases.clone();
        let err = crate::coord_cli::revision::extend_leases_with_objective_files(
            "cap-verifiable-chain-kernel",
            &registry,
            &[bad.to_string()],
            &mut leases,
        )
        .expect_err("must reject bad objective file lease");
        assert!(
            err.contains("cannot") || err.contains("protected") || err.contains("glob"),
            "unexpected err for {bad}: {err}"
        );
    }
}

#[test]
fn examples_tests_only_feature_objective_derives_contract_with_objective_files() {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath};
    use spawn_core::feature_coverage::FeatureRegistry;

    // RSI repair regression (mission #10 objective 18, cap-cairn-pa-examples):
    // the registry feature owns only examples/ and tests/ files, and the
    // objective additionally names an examples directory prefix and a golden
    // test. The objective wrapper must still produce a lease contract.
    let registry: FeatureRegistry = serde_json::from_value(json!({
        "schema_version": 1, "initiative_id": "cairn",
        "boundary": {"project_name": "Cairn", "description": "T", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-cairn-pa-examples", "title": "Cairn PA examples", "kind": "capability", "summary": "S",
             "files": ["examples/pa/basic.rs", "examples/pa/advanced.rs", "tests/ffi_golden.rs"],
             "verification": {"check": {"kind": "check", "name": "check-cairn"}, "invariants": []}}
        ]
    }))
    .expect("registry");
    let extra = vec![
        "examples/pa/".to_string(),
        "tests/ffi_struct_golden.rs".to_string(),
    ];

    let spec = super::derive_feature_contract_spec(
        "cap-cairn-pa-examples",
        &registry,
        "docs/feature-map/registry.json",
        &extra,
    )
    .expect("objective contract derives for non-production-only feature");

    // The registry's own files get concrete exclusive file leases.
    for path in [
        "examples/pa/basic.rs",
        "examples/pa/advanced.rs",
        "tests/ffi_golden.rs",
    ] {
        assert!(
            spec.leases.contains(&FileLockLease {
                path: LeasePath::File(RepoPath::new(path).unwrap()),
                mode: LeaseMode::Exclusive,
            }),
            "missing exclusive file lease for {path}: {:?}",
            spec.leases
        );
    }
    // The objective-added golden file is covered by the exclusive `tests/`
    // directory lease derived from the registry's own tests/ file (the same
    // owned-dir rule that widens greenfield siblings).
    let extra_golden = RepoPath::new("tests/ffi_struct_golden.rs").unwrap();
    assert!(
        spec.leases
            .iter()
            .any(|l| l.mode == LeaseMode::Exclusive && l.path.covers(&extra_golden)),
        "objective golden file must be covered by an exclusive lease: {:?}",
        spec.leases
    );
    assert!(spec.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("tests").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    // The objective's trailing-slash directory prefix merges with the dir lease
    // already derived from the registry files (same path, de-duplicated).
    assert!(spec.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("examples/pa").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    assert!(spec.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").unwrap()),
        mode: LeaseMode::Shared,
    }));
}

#[test]
fn examples_tests_only_objective_is_assigned_with_contracted_lease() {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath};

    let registry = json!({
        "schema_version": 1, "initiative_id": "cairn",
        "boundary": {"project_name": "Cairn", "description": "T", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-cairn-pa-examples", "title": "Cairn PA examples", "kind": "capability", "summary": "S",
             "files": ["examples/pa/basic.rs", "tests/ffi_golden.rs"],
             "verification": {"check": {"kind": "check", "name": "check-cairn"}, "invariants": []}}
        ]
    });
    let f = ObjectiveFixture::new("pa_examples_only", &registry);
    // The cairn gate owns the check-cairn script; without it the gap hold would
    // defer the objective independently of the lease bug under repair.
    std::fs::write(f.dir.join("gate/check-cairn.sh"), "#!/bin/sh\n").unwrap();
    f.write_objective(
        "018.json",
        &json!({
            "id": 18,
            "title": "Cairn PA examples",
            "prompt": "Add PA examples and golden test",
            "feature": "cap-cairn-pa-examples",
            "files": ["examples/pa/", "tests/ffi_struct_golden.rs"]
        }),
    );

    let none = BTreeSet::new();
    let assigned = super::assign_next(&f.store, Some(&f.ws_root), &f.mission_snapshot(), &none)
        .expect("the examples/tests-only objective must be assigned, not retried forever");
    assert_eq!(assigned.len(), 1, "expected exactly objective 18 to assign");

    let held = f
        .store
        .task_contract_held(assigned[0])
        .unwrap()
        .expect("assigned task carries a derived contract");
    assert_eq!(held.contract.mission, f.mission_id);
    // Registry-owned files get concrete exclusive file leases.
    for path in ["examples/pa/basic.rs", "tests/ffi_golden.rs"] {
        assert!(
            held.contract.leases.contains(&FileLockLease {
                path: LeasePath::File(RepoPath::new(path).unwrap()),
                mode: LeaseMode::Exclusive,
            }),
            "contract missing lease {path}: {:?}",
            held.contract.leases
        );
    }
    // The objective-added golden file is covered by the exclusive tests/ dir
    // lease; the examples directory prefix is likewise covered by its dir lease.
    let extra_golden = RepoPath::new("tests/ffi_struct_golden.rs").unwrap();
    assert!(
        held.contract
            .leases
            .iter()
            .any(|l| l.mode == LeaseMode::Exclusive && l.path.covers(&extra_golden)),
        "contract must exclusively cover objective file tests/ffi_struct_golden.rs: {:?}",
        held.contract.leases
    );
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("tests").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("examples/pa").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    assert!(held.contract.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").unwrap()),
        mode: LeaseMode::Shared,
    }));
}

/// The exact RSI-001 shape: an objective whose `files` list names concrete
/// new files under directories the registry does not know yet, plus a shared
/// root module and the registry itself. The derived leases must cover every
/// required path (including generated siblings) and no unrelated path.
#[test]
fn objective_contract_widens_new_files_to_greenfield_dirs_and_shares_root_files() {
    use spawn_core::coord::{LeaseMode, LeasePath, RepoPath};
    use spawn_core::feature_coverage::FeatureRegistry;

    let registry: FeatureRegistry = serde_json::from_value(json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "D", "description": "d", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-kernel", "title": "Kernel", "kind": "capability", "summary": "s",
             "files": ["crates/spawn-cli/src/coord_cli/chain.rs"],
             "verification": {"check": {"kind": "test", "command": "cargo test -p spawn-cli"}, "invariants": ["leases_respected"]}},
            {"id": "cap-bridge", "title": "Bridge", "kind": "capability", "summary": "s",
             "files": ["crates/spawn-core/src/lib.rs"],
             "verification": {"check": {"kind": "review"}, "invariants": []}}
        ]
    }))
    .expect("registry");

    let files = [
        "spec/intent/task_lifecycle.ca",
        "spec/intent/cairn.proof.json",
        "spec/intent/cairn.h",
        "spec/intent/cairn.release.ll",
        "crates/spawn-core/src/verified/task_lifecycle.rs",
        "crates/spawn-core/src/verified/mod.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
    ]
    .map(str::to_string);

    let spec = super::derive_feature_contract_spec("cap-kernel", &registry, "registry", &files)
        .expect("derive objective contract");

    let dir = |p: &str| LeasePath::Dir(RepoPath::new(p).unwrap());
    let file = |p: &str| LeasePath::File(RepoPath::new(p).unwrap());
    let has = |path: &LeasePath, mode: LeaseMode| {
        spec.leases
            .iter()
            .any(|l| l.path == *path && l.mode == mode)
    };

    // New directories are leased exclusively as directories, not as a set of
    // concrete files that would miss generated siblings.
    assert!(has(&dir("spec/intent"), LeaseMode::Exclusive));
    assert!(has(
        &dir("crates/spawn-core/src/verified"),
        LeaseMode::Exclusive
    ));
    assert!(
        !spec
            .leases
            .iter()
            .any(|l| l.path == file("spec/intent/task_lifecycle.ca")),
        "greenfield files collapse to their parent dir lease"
    );

    // Shared root files are file leases held Shared.
    assert!(has(
        &file("crates/spawn-core/src/lib.rs"),
        LeaseMode::Shared
    ));
    assert!(
        has(&file("docs/feature-map/registry.json"), LeaseMode::Shared),
        "registry.json is always a shared lease"
    );

    // Every path the objective must create or edit is admitted...
    for required in [
        "spec/intent/task_lifecycle.ca",
        "spec/intent/cairn.proof.json",
        "spec/intent/cairn.h",
        "spec/intent/cairn.release.ll",
        "crates/spawn-core/src/verified/task_lifecycle.rs",
        "crates/spawn-core/src/verified/mod.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
    ] {
        let p = RepoPath::new(required).unwrap();
        assert!(
            spec.leases.iter().any(|l| l.path.covers(&p)),
            "required path {required} must be covered by a lease: {:?}",
            spec.leases
        );
    }

    // ...and unrelated paths stay outside the contract (the same predicate
    // seal.rs::check and evaluate_pre_gate_contract_hygiene enforce).
    for unrelated in [
        "crates/spawn-core/src/other_module.rs",
        "crates/spawn-cli/src/main.rs",
        "spec/other/notes.md",
        "scripts/rsi/run.sh",
        "Cargo.toml",
    ] {
        let p = RepoPath::new(unrelated).unwrap();
        assert!(
            !spec.leases.iter().any(|l| l.path.covers(&p)),
            "unrelated path {unrelated} must not be leased: {:?}",
            spec.leases
        );
    }
}

/// The incident shape against the real feature map: concrete (non-trailing)
/// objective files for objective 001 must widen to the two new directories
/// and share the root module, while still covering every handoff path.
#[test]
fn objective_001_concrete_files_widen_to_new_dirs_in_real_registry() {
    use spawn_core::coord::{LeaseMode, LeasePath, RepoPath};
    use spawn_core::feature_coverage::FeatureRegistry;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reg_bytes =
        std::fs::read(root.join("docs/feature-map/registry.json")).expect("read registry");
    let registry: FeatureRegistry =
        serde_json::from_slice(&reg_bytes).expect("parse feature registry");

    let files = [
        "spec/intent/task_lifecycle.ca",
        "spec/intent/cairn.proof.json",
        "spec/intent/cairn.h",
        "spec/intent/cairn.release.ll",
        "crates/spawn-core/src/verified/task_lifecycle.rs",
        "crates/spawn-core/src/verified/mod.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
    ]
    .map(str::to_string);

    let spec = super::derive_feature_contract_spec(
        "cap-verifiable-chain-kernel",
        &registry,
        "registry",
        &files,
    )
    .expect("derive objective 001 contract");

    assert!(spec.leases.contains(&spawn_core::coord::FileLockLease {
        path: LeasePath::Dir(RepoPath::new("spec/intent").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    assert!(spec.leases.contains(&spawn_core::coord::FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates/spawn-core/src/verified").unwrap()),
        mode: LeaseMode::Exclusive,
    }));
    assert!(spec.leases.contains(&spawn_core::coord::FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/spawn-core/src/lib.rs").unwrap()),
        mode: LeaseMode::Shared,
    }));

    // The exact paths the blocked worker listed in its handoff `open`.
    for open_path in [
        "crates/spawn-core/src/lib.rs",
        "crates/spawn-core/src/verified/mod.rs",
        "crates/spawn-core/src/verified/task_lifecycle.rs",
        "spec/intent/cairn.h",
        "spec/intent/cairn.proof.json",
        "spec/intent/cairn.release.ll",
    ] {
        let p = RepoPath::new(open_path).unwrap();
        assert!(
            spec.leases.iter().any(|l| l.path.covers(&p)),
            "handoff open path {open_path} must be leased"
        );
    }
}

/// Two RSI repairs meet here and the gate keeps this test's name across the
/// merge, so the assertions below were updated for the later policy change:
///
/// - task 1787 (greenfield rescue): objective `files` naming production work
///   rescues a test-only registry entry and widens the new module to its
///   greenfield parent dir;
/// - task 1793 (mission #10 / objective 18, `cap-cairn-pa-examples`): an
///   objective may deliver ONLY non-production work (`examples/`, external
///   `tests/`), so the objective derivation accepts that declaration instead
///   of failing. The strict "fail without production" guarantee survives on the
///   manual `--feature` derivation ([`crate::coord_cli::revision::derive_feature_contract_spec`]),
///   which never merges objective files;
/// - a declaration that names no path at all still fails closed instead of
///   emitting a vacuous contract.
#[test]
fn objective_files_rescue_test_only_feature_and_fail_without_production() {
    use spawn_core::coord::RepoPath;
    use spawn_core::feature_coverage::FeatureRegistry;

    let registry: FeatureRegistry = serde_json::from_value(json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "D", "description": "d", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-tests-only", "title": "Tests", "kind": "capability", "summary": "s",
             "files": ["crates/demo/tests/e2e.rs"],
             "verification": {"check": {"kind": "test", "command": "cargo test"}, "invariants": []}}
        ]
    }))
    .expect("registry");

    // The strict manual --feature derivation still fails for a test-only
    // feature: it requires a production path and does not merge objective
    // files. This is the "fail without production" half of the test's name.
    let err = crate::coord_cli::revision::derive_feature_contract_spec(
        "cap-tests-only",
        &registry,
        "registry",
        "objective feature id must be non-empty",
    )
    .err()
    .expect("strict manual derivation must reject a test-only feature");
    assert!(
        err.contains("no production files"),
        "unexpected error: {err}"
    );

    // The objective derivation is lenient after task 1793: with no objective
    // files the registry's own test file is legitimate objective work.
    let spec = super::derive_feature_contract_spec("cap-tests-only", &registry, "registry", &[])
        .expect("test-only feature must derive an objective contract");
    let e2e = RepoPath::new("crates/demo/tests/e2e.rs").unwrap();
    assert!(
        spec.leases.iter().any(|l| l.path.covers(&e2e)),
        "test-only registry file must be leased: {:?}",
        spec.leases
    );

    // Objective only adds more test paths: still a valid non-production contract.
    let spec = super::derive_feature_contract_spec(
        "cap-tests-only",
        &registry,
        "registry",
        &["crates/demo/tests/extra.rs".to_string()],
    )
    .expect("additional test paths are valid objective work");
    let extra = RepoPath::new("crates/demo/tests/extra.rs").unwrap();
    assert!(
        spec.leases.iter().any(|l| l.path.covers(&extra)),
        "extra test path must be leased: {:?}",
        spec.leases
    );

    // Objective supplies a production module in a new directory: rescued and
    // widened to the new parent directory.
    let spec = super::derive_feature_contract_spec(
        "cap-tests-only",
        &registry,
        "registry",
        &["crates/demo/src/lifecycle.rs".to_string()],
    )
    .expect("objective production files rescue the contract");
    let p = RepoPath::new("crates/demo/src/lifecycle.rs").unwrap();
    assert!(spec.leases.iter().any(|l| l.path.covers(&p)));
    let sibling = RepoPath::new("crates/demo/src/mod.rs").unwrap();
    assert!(
        spec.leases.iter().any(|l| l.path.covers(&sibling)),
        "the greenfield parent lease covers sibling modules"
    );

    // A feature/objective that names no path whatsoever still fails closed.
    let empty_registry: FeatureRegistry = serde_json::from_value(json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "D", "description": "d", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-empty", "title": "Empty", "kind": "capability", "summary": "s",
             "files": [],
             "verification": {"check": {"kind": "test", "command": "cargo test"}, "invariants": []}}
        ]
    }))
    .expect("empty registry");
    let err = super::derive_feature_contract_spec("cap-empty", &empty_registry, "registry", &[])
        .err()
        .expect("a declaration with no files must not produce a contract");
    assert!(err.contains("no files to lease"), "unexpected error: {err}");
}

/// Backlog parsing must carry the `files` list through `task_of` so the
/// derivation sees it (regression for the contract gap).
#[test]
fn backlog_task_parses_files_list() {
    let task = super::task_of(
        r#"{"id":7,"title":"t","prompt":"p","feature":"f",
            "files":["crates/a/src/lib.rs","spec/intent/"]}"#,
        "007.json",
    )
    .expect("parse");
    assert_eq!(
        task.files,
        vec![
            "crates/a/src/lib.rs".to_string(),
            "spec/intent/".to_string()
        ]
    );
    let empty = super::task_of(r#"{"id":8,"title":"t","prompt":"p"}"#, "008.json").expect("parse");
    assert!(empty.files.is_empty());
    assert!(empty.intent.is_none());

    let with_intent = super::task_of(
        r#"{"id":9,"title":"t","prompt":"p","feature":"f","intent":{
            "id":"obj-9","must_hold":["keep zero gap"],"must_not":["skip checks"],
            "witnesses":[
                {"polarity":"positive","id":"p1","claim":"ok","oracle":{"kind":"check","name":"clippy"}},
                {"polarity":"counterexample","id":"c1","claim":"zero","oracle":{"kind":"conservation","metric":"wall_gap_ms","max_violation":0}}
            ]
        }}"#,
        "009.json",
    )
    .expect("parse intent");
    assert!(with_intent.intent.is_some());
    assert!(brief(&with_intent, None, &[], &[], None).contains("Intent obj-9 | must_hold:"));

    let err = super::task_of(
        r#"{"id":10,"title":"t","prompt":"p","intent":{
            "id":"obj-10","must_hold":["keep zero gap"],"must_not":["skip checks"],
            "witnesses":[
                {"polarity":"positive","id":"p1","claim":"ok","oracle":{"kind":"check","name":"clippy"}},
                {"polarity":"counterexample","id":"c1","claim":"zero","oracle":{"kind":"check","name":"clippy"}}
            ]
        }}"#,
        "010.json",
    )
    .expect_err("intent without feature must be refused");
    assert!(err.contains("requires `feature`"), "{err}");

    let err = super::task_of(
        r#"{"id":11,"title":"t","prompt":"p","feature":"f","intent":{
            "id":"obj-11","must_hold":["keep zero gap"],"must_not":["skip checks"],
            "witnesses":[{"polarity":"positive","id":"p1","claim":"ok"}]
        }}"#,
        "011.json",
    )
    .expect_err("invalid intent must be refused at load");
    assert!(err.contains("contract intent refused"), "{err}");
}

#[test]
fn objective_backlog_intent_validated_before_contract_creation() {
    let f = ObjectiveFixture::new("obj_intent_validation", &sample_feature_registry());
    let none = BTreeSet::new();

    // Missing witness oracle is refused before any task or contract exists.
    f.write_objective(
        "001.json",
        &json!({
            "id": 1,
            "title": "No oracle",
            "prompt": "p",
            "feature": "cap-defined",
            "intent": {
                "id": "obj-1",
                "must_hold": ["deliver the feature"],
                "must_not": ["skip checks"],
                "witnesses": [
                    {"polarity": "positive", "id": "p1", "claim": "ok"},
                    {"polarity": "counterexample", "id": "c1", "claim": "bad",
                     "oracle": {"kind": "check", "name": "clippy"}}
                ]
            }
        }),
    );
    let err = super::assign_next(&f.store, Some(&f.ws_root), &f.mission_snapshot(), &none)
        .expect_err("unanchored objective intent must be refused");
    assert!(
        err.contains("contract intent refused") && err.contains("unanchored_witness"),
        "{err}"
    );
    assert_eq!(f.task_count(), 0);

    // A witness oracle outside the derived contract acceptance is refused too.
    let _ = std::fs::remove_file(f.repo.join("rsi/backlog/001.json"));
    f.write_objective(
        "002.json",
        &json!({
            "id": 2,
            "title": "Unmatched oracle",
            "prompt": "p",
            "feature": "cap-defined",
            "intent": {
                "id": "obj-2",
                "must_hold": ["deliver the feature"],
                "must_not": ["skip checks"],
                "witnesses": [
                    {"polarity": "positive", "id": "p1", "claim": "ok",
                     "oracle": {"kind": "check", "name": "other-check"}},
                    {"polarity": "counterexample", "id": "c1", "claim": "bad",
                     "oracle": {"kind": "check", "name": "other-check"}}
                ]
            }
        }),
    );
    let err = super::assign_next(&f.store, Some(&f.ws_root), &f.mission_snapshot(), &none)
        .expect_err("unmatched objective intent oracle must be refused");
    assert!(
        err.contains("contract intent refused") && err.contains("witness_acceptance_unmatched"),
        "{err}"
    );
    assert_eq!(f.task_count(), 0);

    let mut client = postgres::Client::connect(f.schema.url(), postgres::NoTls).unwrap();
    client
        .batch_execute(&format!("set search_path to {}", f.schema.name()))
        .unwrap();
    let contracts: i64 = client
        .query_one("select count(*) from coord_contracts", &[])
        .unwrap()
        .get(0);
    assert_eq!(contracts, 0, "refused intents record no contract");

    // A valid intent matching the derived acceptance is still assigned and stored.
    let _ = std::fs::remove_file(f.repo.join("rsi/backlog/002.json"));
    f.write_objective(
        "003.json",
        &json!({
            "id": 3,
            "title": "Valid intent",
            "prompt": "p",
            "feature": "cap-defined",
            "intent": {
                "id": "obj-3",
                "must_hold": ["deliver the feature"],
                "must_not": ["skip checks"],
                "witnesses": [
                    {"polarity": "positive", "id": "p1", "claim": "ok",
                     "oracle": {"kind": "check", "name": "clippy"}},
                    {"polarity": "counterexample", "id": "c1", "claim": "bad",
                     "oracle": {"kind": "check", "name": "clippy"}}
                ]
            }
        }),
    );
    let assigned = super::assign_next(&f.store, Some(&f.ws_root), &f.mission_snapshot(), &none)
        .expect("valid objective intent assigns");
    assert_eq!(assigned.len(), 1);
    let held = f
        .store
        .task_contract_held(assigned[0])
        .unwrap()
        .expect("contract");
    assert_eq!(
        held.contract.intent.as_ref().map(|i| i.id.as_str()),
        Some("obj-3")
    );
}

#[test]
fn objective_from_brief_matches_headers_and_rejects_non_objectives() {
    for (brief, expected) in [
        ("Objective 1: fix it", Some(1)),
        ("# Objective 001: fix it", Some(1)),
        ("# Objective 002: fix it", Some(2)),
        ("# OGE Factory Objective 001: fix it", Some(1)),
        ("OGE Factory Objective 1: fix it", Some(1)),
        ("  # OGE Factory Objective 12 — fix it\nbody", Some(12)),
        ("Objective 3 - fix it", Some(3)),
        ("Objective 4", Some(4)),
        ("Objective\t5\tfix", Some(5)),
        ("\n\n  # Objective 006: after blanks", Some(6)),
        ("NoObjective 3:", None),
        ("objective 3:", None),
        ("Objective abc", None),
        ("Objective 0:", None),
        ("Objective 000:", None),
        ("Objective 1.5", None),
        ("Objective 12x", None),
        ("Objective", None),
        ("Objective1: no space", None),
        ("", None),
    ] {
        assert_eq!(
            super::objective_from_brief(brief),
            expected,
            "brief {brief:?}"
        );
    }
}

#[test]
fn objective_landings_include_landed_brief_matched_tasks_once() {
    let schema = spawn_postgres::testing::TestSchema::new("obj_landings_brief");
    let store = schema.store();
    let mission = store
        .mission_add("m", &json!(["/tmp/src"]), "human")
        .unwrap();
    let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();

    for (brief, state, objective) in [
        ("# OGE Factory Objective 001: landed ad-hoc", "landed", None),
        ("Objective 2: landed plain", "landed", None),
        ("# Objective 003: explicit column", "landed", Some(3)),
        (
            "# OGE Factory Objective 001: still in flight",
            "reported",
            None,
        ),
        ("NoObjective 9: not an objective", "landed", None),
        ("Objective 0: zero id", "landed", None),
    ] {
        let id = store
            .task_assign(mission, "ephemeral", "w", brief, "default")
            .unwrap();
        client
            .execute(
                "update mission_tasks set state = $2, objective = $3 where id = $1",
                &[&id, &state, &objective],
            )
            .unwrap();
    }

    let landings: Vec<super::Landing> =
        serde_json::from_value(store.objective_landings(mission).unwrap()).unwrap();
    let mut ids: Vec<u32> = landings.iter().map(|l| l.objective).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);
    assert!(landings.iter().all(|l| l.metric.is_none() && !l.retired));
}
