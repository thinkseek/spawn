//! Evolved zero-oracle DAG critical-depth and lease-contention scheduler regression tests.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::*;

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
    let picked = super::super::choose_prioritized_a3(
        &backlog,
        &[],
        &BTreeSet::new(),
        &untried(),
        &BTreeSet::new(),
        &super::super::PriorityContext::default(),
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
    let cyc_picked = super::super::choose_prioritized_a3(
        &cyc_backlog,
        &[],
        &BTreeSet::new(),
        &untried(),
        &BTreeSet::new(),
        &super::super::PriorityContext::default(),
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
    scores: &HashMap<String, u32>,
    durs: &BTreeMap<u32, f64>,
    workers: usize,
    use_live: bool,
) -> (f64, f64) {
    let (mut landings, mut in_flight) = (Vec::<Landing>::new(), BTreeMap::<u32, f64>::new());
    let (mut now, mut w_flow) = (0.0, 0.0);
    let (att, held) = (BTreeMap::new(), BTreeSet::new());
    let by_id: BTreeMap<u32, &Task> = tasks.iter().map(|t| (t.id, t)).collect();
    let ctx = super::super::PriorityContext {
        scores: Some(scores),
        ..super::super::PriorityContext::default()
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
                super::super::choose_prioritized_a3(
                    tasks,
                    &landings,
                    &fids,
                    &att,
                    &held,
                    &ctx,
                    usize::MAX,
                )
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
fn gen_uncertain_topology(idx: u64) -> (Vec<Task>, HashMap<String, u32>, usize) {
    let mut rng = 0x054a_9f98u64.wrapping_add(idx);
    let next_f64 = |s: &mut u64| ((test_splitmix(s) >> 11) as f64) / ((1u64 << 53) as f64);
    let range_u = |s: &mut u64, lo: usize, hi: usize| {
        lo + usize::try_from(test_splitmix(s) % u64::try_from(hi - lo + 1).unwrap_or(1))
            .unwrap_or(0)
    };
    let (mut tasks, mut scores) = (Vec::new(), HashMap::new());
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
