//! Deterministic offline tests for `spawn_core::evolve` (v1 + v2 multi-island & multi-adversarial).

use spawn_core::control::{EXPERIMENT_LEDGER_SCHEMA, ExperimentLedger, ExperimentVerdict};
use spawn_core::evolve::{
    ArchiveInsert, BootstrapVerdict, CaseVerdict, ConsensusVerdict, EvolveCandidate,
    EvolveOperator, IslandNiche, IslandTopology, JudgeVote, MetamorphicCheck, ParetoArchive,
    Ucb1Bandit, analyze_source, behavior_cell_key, check_compress_gate, diff_case_verdicts,
    evolve_ledger_entry, extract_fenced_code, extract_hypothesis, format_case_diff,
    format_experiment_ledger, generate_code_mutants, normalize_case_key, paired_bootstrap_gate,
    recommended_islands, resolve_consensus, score_metamorphic_invariance, summarize_mutation_audit,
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
    let unclosed = "Hypothesis: truncated fence\n```rust\nfn g(x: i32) -> i32 { x + 1 }\n";
    assert_eq!(
        extract_fenced_code(unclosed),
        "fn g(x: i32) -> i32 { x + 1 }"
    );
}

#[test]
fn multi_island_map_elites_migrates_and_checkpoints_losslessly() {
    let mut topo = IslandTopology::new(3, 6);
    assert_eq!(topo.islands()[0].niche, IslandNiche::Primary {});
    assert_eq!(topo.islands()[1].niche, IslandNiche::Robust {});
    assert_eq!(topo.islands()[2].niche, IslandNiche::Compact {});
    assert_eq!(behavior_cell_key(10.0, 90.0), "t0_s3");
    assert_eq!(behavior_cell_key(85.0, 60.0), "t3_s2");

    let seed = mk_cand(0, 40.0, 30.0, 15, 95.0, "fn seed(x: i32) -> i32 { x }");
    let v0 = vec![
        CaseVerdict {
            id: "A".into(),
            score: 1.0,
            detail: String::new(),
        },
        CaseVerdict {
            id: "B".into(),
            score: 0.0,
            detail: "miss".into(),
        },
    ];
    topo.seed(&seed, v0);

    let c1 = mk_cand(1, 82.0, 60.0, 30, 88.0, "fn p(x: i32) -> i32 { x * 3 + 7 }");
    let dup = c1.shingles.clone();
    assert_eq!(
        topo.insert(
            0,
            c1,
            vec![CaseVerdict {
                id: "A".into(),
                score: 1.0,
                detail: String::new()
            }]
        ),
        ArchiveInsert::Added {}
    );
    assert!(topo.is_global_duplicate(&dup, 0.95));

    let c2 = mk_cand(
        2,
        74.0,
        90.0,
        28,
        90.0,
        "fn r(x: i32) -> i32 { if x > 2 { x } else { 2 } }",
    );
    assert_eq!(topo.insert(1, c2, vec![]), ArchiveInsert::Added {});

    let moved = topo.migrate_ring();
    assert!(moved >= 1);
    assert_eq!(topo.migrations(), 1);
    assert_eq!(topo.global_champion().unwrap().cid, 1);
    assert!(topo.occupied_cells() >= 3);

    let (p, mate) = topo.select_parents(1, 0).unwrap();
    assert_eq!(p.cid, 2);
    assert!(mate.is_some());

    let snaps = topo.snapshot();
    let restored = IslandTopology::from_snapshot(3, 6, snaps);
    assert_eq!(restored.global_champion().unwrap().cid, 1);
    assert_eq!(restored.verdicts_of(0).len(), 2);

    assert_eq!(recommended_islands(6, 0), 1);
    assert_eq!(recommended_islands(12, 0), 2);
    assert_eq!(recommended_islands(18, 0), 3);
    assert_eq!(recommended_islands(6, 3), 3);
}

#[test]
fn counterfactual_diff_and_four_layer_adversarial_primitives() {
    let parent = vec![
        CaseVerdict {
            id: "C1".into(),
            score: 0.0,
            detail: "miss".into(),
        },
        CaseVerdict {
            id: "C2".into(),
            score: 1.0,
            detail: String::new(),
        },
        CaseVerdict {
            id: "C3".into(),
            score: 0.0,
            detail: "miss".into(),
        },
    ];
    let cand = vec![
        CaseVerdict {
            id: "C1".into(),
            score: 1.0,
            detail: String::new(),
        },
        CaseVerdict {
            id: "C2".into(),
            score: 0.0,
            detail: "reg".into(),
        },
        CaseVerdict {
            id: "C3".into(),
            score: 0.0,
            detail: "miss".into(),
        },
    ];
    let diff = diff_case_verdicts(&parent, &cand);
    assert_eq!(diff.fixed, vec!["C1"]);
    assert_eq!(diff.regressed, vec!["C2"]);
    assert_eq!(diff.still_failing, vec!["C3"]);
    assert!(format_case_diff(&diff, 4).contains("fixed(1): C1"));

    // Cross-family anti-poisoning consensus deduplicates same family.
    let same_fam = vec![
        JudgeVote {
            family: "deepseek".into(),
            label: "l3|interactive".into(),
        },
        JudgeVote {
            family: "DeepSeek".into(),
            label: "l3|interactive".into(),
        },
    ];
    assert_eq!(
        resolve_consensus(&same_fam, 2),
        ConsensusVerdict::RejectedInsufficientFamilies { count: 1 }
    );
    let split = vec![
        JudgeVote {
            family: "deepseek".into(),
            label: "l3|interactive".into(),
        },
        JudgeVote {
            family: "kimi".into(),
            label: "l2|interactive".into(),
        },
    ];
    assert!(matches!(
        resolve_consensus(&split, 2),
        ConsensusVerdict::RejectedDisagreement { .. }
    ));
    let agree = vec![
        JudgeVote {
            family: "deepseek".into(),
            label: "L3|Interactive".into(),
        },
        JudgeVote {
            family: "kimi".into(),
            label: "l3|interactive".into(),
        },
    ];
    assert_eq!(
        resolve_consensus(&agree, 2),
        ConsensusVerdict::Admitted {
            label: "l3|interactive".into(),
            families: vec!["deepseek".into(), "kimi".into()],
        }
    );
    assert_eq!(normalize_case_key("Fix #auth-flw!!"), "fixauthflw");
}

#[test]
fn metamorphic_mutation_and_paired_bootstrap_gates() {
    // Zero-label metamorphic invariance.
    let meta = score_metamorphic_invariance(&[
        MetamorphicCheck {
            base_id: "C1".into(),
            variant_id: "C1m".into(),
            base_out: "l1|async".into(),
            variant_out: "l1|async".into(),
        },
        MetamorphicCheck {
            base_id: "C2".into(),
            variant_id: "C2m".into(),
            base_out: "l3|interactive".into(),
            variant_out: "l2|interactive".into(),
        },
    ]);
    assert_eq!(meta.invariant_pairs, 1);
    assert!((meta.stability_pct - 50.0).abs() < 1e-6);
    assert_eq!(meta.flipped_ids, vec!["C2!=C2m"]);

    // Mutation-testing verifier audit.
    let src = "fn check(a: i32, b: i32) -> bool {\n    if a >= 4 && b <= 10 {\n        return a == b + 1;\n    }\n    false\n}\n";
    let mutants = generate_code_mutants(src, 4);
    assert!(mutants.len() >= 2);
    assert_ne!(mutants[0].code, src);
    let mut_rep = summarize_mutation_audit(&[
        ("m01".into(), true),
        ("m02".into(), true),
        ("m03".into(), false),
    ]);
    assert_eq!(mut_rep.killed, 2);
    assert_eq!(mut_rep.survived, vec!["m03"]);
    assert!((mut_rep.kill_rate_pct - 66.67).abs() < 0.02);

    // Paired bootstrap holdout gate (deterministic 1-bit verdict).
    let base_scores = vec![0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let better = vec![1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0];
    let promoted = paired_bootstrap_gate(&base_scores, &better, 1000, 42);
    assert_eq!(promoted.verdict, BootstrapVerdict::Promoted {});
    assert!(promoted.ci_low > 0.0);

    let noisy = vec![0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let rejected = paired_bootstrap_gate(&base_scores, &noisy, 1000, 42);
    assert!(matches!(
        rejected.verdict,
        BootstrapVerdict::Rejected { .. }
    ));
}
