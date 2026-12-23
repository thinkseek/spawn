//! Unit tests for `spawn_core::feature_priority` (registry SSOT, deduplicated churn,
//! live unproven/friction risk, cross-repo blast, and task-to-band resolution).

use std::collections::HashMap;

use serde_json::json;
use spawn_core::feature_priority::{
    GitChurn, LiveSignals, PriorityBand, compute_priority, task_priority_band,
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
