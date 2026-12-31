//! Unit tests for `spawn_core::feature_priority` (registry SSOT, deduplicated churn,
//! live unproven/friction risk, cross-repo blast, and task-to-band resolution).

use std::collections::HashMap;

use serde_json::json;
use spawn_core::feature_priority::{
    AGING_STEP_MS, GitChurn, LiveSignals, PriorityBand, compute_priority, task_priority_band,
    wsjf_priority_key,
};

#[test]
fn priority_uses_registry_chain_tier_and_deduplicates_shared_code_commits() {
    let reg = json!({"features": [
        {"id": "cap-main", "kind": "capability", "parent": "dom-a", "chain_tier": "main",
         "files": ["crates/a.rs", "crates/shared.rs", "docs/notes.md"],
         "verification": {"check": {"kind": "check", "name": "t"}}},
        {"id": "cap-support", "kind": "capability", "parent": "dom-b",
         "files": ["crates/shared.rs", "docs/feature-map/registry.json"],
         "relations": [{"kind": "depends_on", "target": "cap-main"}]}
    ]});
    let churn = GitChurn {
        file_commits: HashMap::from([
            ("crates/a.rs".into(), vec![1, 2, 3, 4]),
            ("crates/shared.rs".into(), vec![1, 5]),
            ("docs/feature-map/registry.json".into(), vec![1, 2, 3, 4, 5]),
        ]),
    };
    let mut signals = LiveSignals::default();
    signals.truth_kinds.insert("cap-main", "unproven");
    signals.truth_kinds.insert("cap-support", "live");
    signals.friction_hits.insert("cap-main".into(), 2);

    let report = compute_priority(&reg, &churn, &signals);
    assert_eq!(report.capabilities[0].id, "cap-main");
    assert_eq!(report.capabilities[0].band, PriorityBand::P0);
    assert_eq!(report.capabilities[0].fatality_score, 100);
    assert_eq!(report.capabilities[0].unproven_penalty, 15);
    assert_eq!(report.capabilities[0].friction_hits, 2);
    assert!(
        report
            .top_hotspots
            .iter()
            .all(|h| !h.path.starts_with("docs/"))
    );
    assert_eq!(report.capabilities[0].churn_commits, 5);
    assert_eq!(report.capabilities[1].churn_commits, 1);
}

#[test]
fn cross_repo_wire_protocol_files_boost_blast_and_gate_priority() {
    let reg = json!({"features": [
        {"id": "cap-xrepo", "kind": "capability", "parent": "dom", "chain_tier": "main",
         "files": ["spec/cairn/l0_budget.ca"], "verification": {"check": {"kind": "check", "name": "t"}}},
        {"id": "cap-local", "kind": "capability", "parent": "dom", "chain_tier": "main",
         "files": ["crates/local.rs"], "verification": {"check": {"kind": "check", "name": "t"}}}
    ]});
    let report = compute_priority(&reg, &GitChurn::default(), &LiveSignals::default());
    let xrepo = report
        .capabilities
        .iter()
        .find(|c| c.id == "cap-xrepo")
        .unwrap();
    let local = report
        .capabilities
        .iter()
        .find(|c| c.id == "cap-local")
        .unwrap();
    assert!(xrepo.cross_repo);
    assert!(!local.cross_repo);
    assert!(xrepo.blast_score > local.blast_score);
    assert!(PriorityBand::P0.gate_job_priority(false) > PriorityBand::P1.gate_job_priority(false));
    assert!(PriorityBand::P0.gate_job_priority(true) > PriorityBand::P0.gate_job_priority(false));
}

#[test]
fn git_log_parser_filters_docs_and_task_band_matches_objective_or_brief() {
    let log = "COMMIT:aaa\ndocs/feature-map/registry.json\ncrates/a.rs\ncrates/a.rs\nCOMMIT:bbb\ncrates/a.rs\n";
    let churn = GitChurn::from_git_log_output(log);
    assert_eq!(churn.file_commits.len(), 1);
    assert_eq!(churn.file_commits["crates/a.rs"], vec![1, 2]);

    let reg = json!({"features": [
        {"id": "cap-hot", "kind": "capability", "parent": "dom", "chain_tier": "main",
         "files": ["crates/a.rs"]}
    ]});
    let map: HashMap<_, _> = compute_priority(&reg, &churn, &LiveSignals::default())
        .capabilities
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    let obj_feats = HashMap::from([(7, "cap-hot".to_string())]);
    assert_eq!(
        task_priority_band(Some(7), "unrelated brief", &obj_feats, &map),
        PriorityBand::P0
    );
    assert_eq!(
        task_priority_band(None, "fix regression in cap-hot", &obj_feats, &map),
        PriorityBand::P0
    );
    assert_eq!(
        task_priority_band(None, "misc cleanup", &obj_feats, &map),
        PriorityBand::P2
    );
}

#[test]
fn a3_aging_and_wsjf_boundaries_prevent_starvation_without_preempting_repair() {
    // Exact 30m / 60m aging steps + negative/extreme wait safety.
    assert_eq!(PriorityBand::P2.aged(i64::MIN), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(0), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(AGING_STEP_MS - 1), PriorityBand::P2);
    assert_eq!(PriorityBand::P2.aged(AGING_STEP_MS), PriorityBand::P1);
    assert_eq!(
        PriorityBand::P2.aged(2 * AGING_STEP_MS - 1),
        PriorityBand::P1
    );
    assert_eq!(PriorityBand::P2.aged(2 * AGING_STEP_MS), PriorityBand::P0);
    assert_eq!(PriorityBand::P2.aged(i64::MAX), PriorityBand::P0);
    assert_eq!(PriorityBand::P1.aged(AGING_STEP_MS), PriorityBand::P0);

    // Aged P2 waiting 24h promotes to P0 (prio=6) but NEVER preempts red-main repair (prio=8).
    let day_ms = 24 * 60 * 60 * 1_000;
    assert_eq!(PriorityBand::P2.aged_gate_job_priority(false, day_ms), 6);
    assert_eq!(PriorityBand::P2.aged_gate_job_priority(true, 0), 8);
    assert!(
        PriorityBand::P2.aged_gate_job_priority(true, 0)
            > PriorityBand::P2.aged_gate_job_priority(false, day_ms)
    );

    // WSJF: within same band, fast P0 (est=2m) sorts ahead of slow P0 (est=20m);
    // aged P2 (score=30, waited 60m -> P0) sorts ahead of fresh P1 (score=70, waited 0m -> P1).
    let fast_p0 = wsjf_priority_key(80, 0, 2);
    let slow_p0 = wsjf_priority_key(85, 0, 20);
    assert!(fast_p0 < slow_p0, "fast P0 should beat slow P0 via WSJF");

    let aged_p2 = wsjf_priority_key(30, 2 * AGING_STEP_MS, 5);
    let fresh_p1 = wsjf_priority_key(70, 0, 1);
    assert!(aged_p2 < fresh_p1, "60m-aged P2 should outrank fresh P1");
}

#[test]
fn effect_probe_boosts_verified_not_live_and_parks_consumerless_assets() {
    let reg = json!({"features": [
        {"id": "cap-active-gap", "kind": "capability", "parent": "dom", "chain_tier": "core",
         "files": ["crates/a.rs"],
         "verification": {"check": {"kind": "check", "name": "t"}},
         "effect_probe": {"kind": "service_active", "host": "n252", "unit": "mobile-sandbox.service"}},
        {"id": "cap-active-live", "kind": "capability", "parent": "dom", "chain_tier": "core",
         "files": ["crates/b.rs"],
         "verification": {"check": {"kind": "check", "name": "t"}},
         "effect_probe": {"kind": "http_health", "url": "https://creator.chenllm.com/healthz"}},
        {"id": "cap-parked", "kind": "capability", "parent": "dom", "chain_tier": "main",
         "files": ["crates/c.rs"],
         "effect_probe": {"kind": "parked_until_consumer", "consumer": "ummInfer", "reason": "awaiting KV integration"}}
    ]});
    let mut signals = LiveSignals::default();
    signals.truth_kinds.insert("cap-active-gap", "verified");
    signals.truth_kinds.insert("cap-active-live", "live");
    signals.truth_kinds.insert("cap-parked", "unproven");

    let report = compute_priority(&reg, &GitChurn::default(), &signals);
    let gap = report
        .capabilities
        .iter()
        .find(|c| c.id == "cap-active-gap")
        .unwrap();
    let live = report
        .capabilities
        .iter()
        .find(|c| c.id == "cap-active-live")
        .unwrap();
    let parked = report
        .capabilities
        .iter()
        .find(|c| c.id == "cap-parked")
        .unwrap();
    assert_eq!(gap.unproven_penalty, 10);
    assert_eq!(live.unproven_penalty, 0);
    assert!(gap.priority_score > live.priority_score);
    assert_eq!(parked.unproven_penalty, 0);
    assert_eq!(parked.band, PriorityBand::P2);
    assert!(parked.priority_score <= 25);
}

#[test]
fn feature_priority_cairn_kernel_enums_and_extremes() {
    use spawn_core::feature_priority_verified as fp;

    // Exhaustive enum from_i32/as_i32 roundtrips and out-of-range rejections.
    for code in 0..=2 {
        assert_eq!(
            fp::SpawnFeaturePriorityChainTier::from_i32(code)
                .unwrap()
                .as_i32(),
            code
        );
        assert_eq!(
            fp::SpawnFeaturePriorityPriorityBand::from_i32(code)
                .unwrap()
                .as_i32(),
            code
        );
        assert_eq!(
            fp::SpawnFeaturePriorityEffectProbe::from_i32(code)
                .unwrap()
                .as_i32(),
            code
        );
    }
    for code in 0..=3 {
        assert_eq!(
            fp::SpawnFeaturePriorityLiveTruth::from_i32(code)
                .unwrap()
                .as_i32(),
            code
        );
    }
    assert_eq!(fp::SpawnFeaturePriorityChainTier::from_i32(-1), None);
    assert_eq!(fp::SpawnFeaturePriorityChainTier::from_i32(3), None);
    assert_eq!(fp::SpawnFeaturePriorityPriorityBand::from_i32(-1), None);
    assert_eq!(fp::SpawnFeaturePriorityPriorityBand::from_i32(3), None);
    assert_eq!(fp::SpawnFeaturePriorityEffectProbe::from_i32(-1), None);
    assert_eq!(fp::SpawnFeaturePriorityEffectProbe::from_i32(3), None);
    assert_eq!(fp::SpawnFeaturePriorityLiveTruth::from_i32(-1), None);
    assert_eq!(fp::SpawnFeaturePriorityLiveTruth::from_i32(4), None);

    // Extreme i64 safety and output bounds across all arithmetic/aging ops.
    let extremes = [
        i64::MIN,
        -1,
        0,
        1,
        100,
        1_799_999,
        1_800_000,
        3_599_999,
        3_600_000,
        90_000_000_000_000_000,
        i64::MAX - 1,
        i64::MAX,
    ];
    for v in extremes {
        let band = fp::spawn_feature_priority_band_from_score(v);
        assert!((0..=2).contains(&fp::spawn_feature_priority_queue_rank(band)));
        assert_eq!(
            fp::spawn_feature_priority_aged_gate_job_priority(band, true, v),
            8
        );
        let non_repair = fp::spawn_feature_priority_aged_gate_job_priority(band, false, v);
        assert!((0..=6).contains(&non_repair));

        assert!(fp::spawn_feature_priority_cross_repo_effective_fan(v, false) >= 0);
        assert!(fp::spawn_feature_priority_cross_repo_effective_fan(v, true) >= 4);
        assert!((0..=100).contains(&fp::spawn_feature_priority_normalize_pct(v, v)));
        assert!((0..=100).contains(&fp::spawn_feature_priority_normalize_pct(v, i64::MAX)));
        assert_eq!(fp::spawn_feature_priority_normalize_pct(v, 0), 0);

        for tier in [
            fp::SpawnFeaturePriorityChainTier::Main,
            fp::SpawnFeaturePriorityChainTier::Core,
            fp::SpawnFeaturePriorityChainTier::Support,
        ] {
            let fat = fp::spawn_feature_priority_fatality_score(tier, v, v);
            assert!((30..=100).contains(&fat));
        }

        let active = fp::spawn_feature_priority_weighted_priority_score(
            v,
            v,
            v,
            fp::SpawnFeaturePriorityEffectProbe::Active,
        );
        let parked = fp::spawn_feature_priority_weighted_priority_score(
            v,
            v,
            v,
            fp::SpawnFeaturePriorityEffectProbe::Parked,
        );
        assert!((0..=100).contains(&active));
        assert!((0..=25).contains(&parked));
    }
}

#[test]
fn feature_priority_cairn_kernel_unproven_penalty_truth_table() {
    use spawn_core::feature_priority_verified::{
        SpawnFeaturePriorityEffectProbe as Eff, SpawnFeaturePriorityLiveTruth as Truth,
        spawn_feature_priority_unproven_penalty,
    };

    let mut cases = 0;
    for eff in [Eff::NotDeclared, Eff::Active, Eff::Parked] {
        for truth in [Truth::Live, Truth::Verified, Truth::Other, Truth::Absent] {
            for has_spec in [false, true] {
                let want = match (eff, truth, has_spec) {
                    (Eff::Active, Truth::Verified, _) => 10,
                    (Eff::Parked, _, _)
                    | (_, Truth::Live | Truth::Verified, _)
                    | (_, Truth::Absent, true) => 0,
                    (_, Truth::Other, _) | (_, Truth::Absent, false) => 15,
                };
                assert_eq!(
                    spawn_feature_priority_unproven_penalty(eff, truth, has_spec),
                    want,
                    "eff={eff:?} truth={truth:?} has_spec={has_spec}"
                );
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 24);
}
