//! Deterministic offline tests for `spawn_core::evolve`.

use spawn_core::control::{EXPERIMENT_LEDGER_SCHEMA, ExperimentLedger, ExperimentVerdict};
use spawn_core::evolve::{
    ArchiveInsert, EvolveCandidate, EvolveOperator, ParetoArchive, Ucb1Bandit, analyze_source,
    check_compress_gate, evolve_ledger_entry, extract_fenced_code, extract_hypothesis,
    format_experiment_ledger,
};

fn mk_cand(
    cid: u32,
    primary: f64,
    tail: f64,
    loc: usize,
    simplicity: f64,
    src: &str,
) -> EvolveCandidate {
    let m = analyze_source(src);
    EvolveCandidate {
        cid,
        operator: EvolveOperator::ReflectMutate {},
        model: "test-model".into(),
        parent_ids: vec![0],
        code: src.into(),
        loc,
        simplicity,
        primary,
        tail,
        diag_summary: String::new(),
        hypothesis: format!("hyp-{cid}"),
        shingles: m.shingles,
    }
}

#[test]
fn strict_compress_gate_rejects_loc_and_complexity_regressions() {
    let parent = mk_cand(1, 80.0, 70.0, 40, 88.0, "fn a() { if x { 1 } else { 2 } }");
    assert!(check_compress_gate(&parent, 45, 90.0).is_err());
    assert!(check_compress_gate(&parent, 38, 80.0).is_err());
    assert!(check_compress_gate(&parent, 36, 91.0).is_ok());
}

#[test]
fn pareto_archive_prunes_dominated_and_detects_lexical_duplicates() {
    let mut arch = ParetoArchive::new(4);
    let c1 = mk_cand(1, 60.0, 50.0, 20, 95.0, "fn score(x: i32) -> i32 { x + 1 }");
    let dup_sh = c1.shingles.clone();
    assert_eq!(arch.insert(c1), ArchiveInsert::Added {});
    assert!(arch.is_duplicate(&dup_sh, 0.96));

    let c_dom = mk_cand(
        2,
        55.0,
        45.0,
        25,
        90.0,
        "fn score(x: i32) -> i32 { x * 2 + 3 }",
    );
    assert_eq!(arch.insert(c_dom), ArchiveInsert::Dominated { by_cid: 1 });

    let c_tail = mk_cand(
        3,
        58.0,
        72.0,
        22,
        93.0,
        "fn score(x: i32) -> i32 { if x > 0 { x } else { 0 } }",
    );
    assert_eq!(arch.insert(c_tail), ArchiveInsert::Added {});
    assert_eq!(arch.elites().len(), 2);
    assert_eq!(arch.best_primary().unwrap().cid, 1);
    assert_eq!(arch.best_tail().unwrap().cid, 3);
}

#[test]
fn ucb1_bandit_and_shared_experiment_ledger_roundtrip_deterministically() {
    let mut bandit = Ucb1Bandit::new(vec!["m1".into(), "m2".into()]);
    assert_eq!(bandit.select(), Some("m1"));
    bandit.update("m1", 0.1);
    assert_eq!(bandit.select(), Some("m2"));
    bandit.update("m2", 1.5);
    assert_eq!(bandit.select(), Some("m2"));
    assert_eq!(bandit.stats()["m2"].pulls, 1);

    let ledger = ExperimentLedger {
        schema: EXPERIMENT_LEDGER_SCHEMA.into(),
        mission_id: 0,
        focus_objective: None,
        entries: vec![
            evolve_ledger_entry(
                1,
                "add depth key".into(),
                Some("primary=520.5".into()),
                ExperimentVerdict::Keep {},
            ),
            evolve_ledger_entry(
                2,
                "bloated variant".into(),
                None,
                ExperimentVerdict::Discard {
                    reason: "compress_bloat".into(),
                },
            ),
        ],
    };
    let raw = ledger.to_json_bytes().unwrap();
    let decoded: ExperimentLedger = serde_json::from_slice(&raw).unwrap();
    assert_eq!(decoded, ledger);
    let txt = format_experiment_ledger(&ledger.entries, 8);
    assert!(txt.contains("c1 [keep]") && txt.contains("c2 [discard:compress_bloat]"));
}

#[test]
fn extracts_fenced_code_and_hypothesis() {
    let raw = "Hypothesis: fold passes into single scan\n```rust\nfn f(x: i32) -> i32 { x }\n```\n";
    assert_eq!(extract_hypothesis(raw), "fold passes into single scan");
    assert_eq!(extract_fenced_code(raw), "fn f(x: i32) -> i32 { x }");
}
