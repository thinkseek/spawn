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
