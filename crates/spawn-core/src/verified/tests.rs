use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{
    GateSuite, GateVerdict, QuotaAdmitVerdict, TaskEvent, TaskStep, UpgradeDecision,
    admit_node_quota, can_commit_landing, can_enter_landing, decide_upgrade, evaluate_gate_policy,
    gate_suite_for, is_terminal_task_state, step_task_lifecycle, task_state_from_step,
    task_step_from_state, transition_task_state,
};
use crate::mission::TaskState;

const ALL_STEPS: [TaskStep; 7] = [
    TaskStep::Assigned,
    TaskStep::Reported,
    TaskStep::Gated,
    TaskStep::Landing,
    TaskStep::Landed,
    TaskStep::Revise,
    TaskStep::Cancelled,
];

const ALL_EVENTS: [TaskEvent; 7] = [
    TaskEvent::SubmitReport,
    TaskEvent::GateAccept,
    TaskEvent::GateReject,
    TaskEvent::BeginLand,
    TaskEvent::LandCommit,
    TaskEvent::LandAbort,
    TaskEvent::Cancel,
];

const EMBEDDED_CAIRN_VERIFIED_RS: &[u8] = include_bytes!("cairn_verified.rs");

/// Deterministic `i32` representative domain used by cairnc's native machine-code
/// verifier (see cairn `verify.rs`: `i32::MIN, -1, 0, 1, i32::MAX`).
const I32_BOUNDARIES: [i32; 5] = [i32::MIN, -1, 0, 1, i32::MAX];

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn expected_step(cur: TaskStep, ev: TaskEvent, gate_accepted: bool) -> TaskStep {
    if matches!(cur, TaskStep::Landed | TaskStep::Cancelled) {
        return cur;
    }
    match (cur, ev, gate_accepted) {
        (_, TaskEvent::Cancel, _) => TaskStep::Cancelled,
        (TaskStep::Assigned | TaskStep::Revise, TaskEvent::SubmitReport, _) => TaskStep::Reported,
        (TaskStep::Reported, TaskEvent::GateAccept, _) => TaskStep::Gated,
        (TaskStep::Reported | TaskStep::Gated, TaskEvent::GateReject, _)
        | (TaskStep::Landing, TaskEvent::LandAbort, _) => TaskStep::Revise,
        (TaskStep::Gated, TaskEvent::BeginLand, true) => TaskStep::Landing,
        (TaskStep::Landing, TaskEvent::LandCommit, true) => TaskStep::Landed,
        _ => cur,
    }
}

#[test]
fn task_lifecycle_exhaustive_98_inputs_and_invariants() {
    for (idx, step) in ALL_STEPS.into_iter().enumerate() {
        let disc = i32::try_from(idx).expect("step discriminant fits i32");
        assert_eq!(TaskStep::from_i32(disc), Some(step));
        assert_eq!(step.as_i32(), disc);
    }
    assert_eq!(TaskStep::from_i32(-1), None);
    assert_eq!(TaskStep::from_i32(7), None);

    for (idx, ev) in ALL_EVENTS.into_iter().enumerate() {
        let disc = i32::try_from(idx).expect("event discriminant fits i32");
        assert_eq!(TaskEvent::from_i32(disc), Some(ev));
        assert_eq!(ev.as_i32(), disc);
    }
    assert_eq!(TaskEvent::from_i32(-1), None);
    assert_eq!(TaskEvent::from_i32(7), None);

    let mut cases = 0usize;
    for cur in ALL_STEPS {
        for ev in ALL_EVENTS {
            for gate_accepted in [false, true] {
                let got = step_task_lifecycle(cur, ev, gate_accepted);
                let want = expected_step(cur, ev, gate_accepted);
                assert_eq!(got, want, "mismatch for ({cur:?}, {ev:?}, {gate_accepted})");

                // Terminal absorbing states never leave.
                if matches!(cur, TaskStep::Landed | TaskStep::Cancelled) {
                    assert_eq!(got, cur, "terminal state {cur:?} moved on {ev:?}");
                }
                // Cancel moves every non-terminal state to Cancelled.
                if !matches!(cur, TaskStep::Landed | TaskStep::Cancelled) && ev == TaskEvent::Cancel
                {
                    assert_eq!(got, TaskStep::Cancelled);
                }
                // BeginLand enters Landing iff cur == Gated && gate_accepted.
                if ev == TaskEvent::BeginLand {
                    if cur == TaskStep::Gated && gate_accepted {
                        assert_eq!(got, TaskStep::Landing);
                    } else {
                        assert_eq!(got, cur);
                    }
                }
                if cur != TaskStep::Landing && got == TaskStep::Landing {
                    assert_eq!(cur, TaskStep::Gated);
                    assert_eq!(ev, TaskEvent::BeginLand);
                    assert!(gate_accepted);
                }
                // LandCommit enters Landed iff cur == Landing && gate_accepted.
                if ev == TaskEvent::LandCommit {
                    if cur == TaskStep::Landing && gate_accepted {
                        assert_eq!(got, TaskStep::Landed);
                    } else {
                        assert_eq!(got, cur);
                    }
                }
                if cur != TaskStep::Landed && got == TaskStep::Landed {
                    assert_eq!(cur, TaskStep::Landing);
                    assert_eq!(ev, TaskEvent::LandCommit);
                    assert!(gate_accepted);
                }
                // GateReject moves Reported/Gated to Revise and never produces Landed.
                if ev == TaskEvent::GateReject {
                    if matches!(cur, TaskStep::Reported | TaskStep::Gated) {
                        assert_eq!(got, TaskStep::Revise);
                    }
                    if cur != TaskStep::Landed {
                        assert_ne!(got, TaskStep::Landed);
                    }
                }
                // LandAbort moves Landing back to Revise and is a no-op elsewhere.
                if ev == TaskEvent::LandAbort {
                    if cur == TaskStep::Landing {
                        assert_eq!(got, TaskStep::Revise);
                    } else {
                        assert_eq!(got, cur);
                    }
                }

                cases += 1;
            }
        }
    }
    assert_eq!(cases, 98);
}

#[test]
fn task_state_transition_helpers_enforce_gate_and_terminal_invariants() {
    // Roundtrip mapping for canonical TaskStep values.
    for step in ALL_STEPS {
        assert_eq!(task_step_from_state(task_state_from_step(step)), step);
    }

    // Happy path through review, gate, landing, and terminal commit.
    let s0 = TaskState::Assigned;
    let s1 = TaskState::Delivered;
    assert_eq!(
        transition_task_state(s0, TaskEvent::SubmitReport, false),
        TaskState::Reported
    );
    assert_eq!(
        transition_task_state(s1, TaskEvent::BeginLand, true),
        TaskState::Delivered
    );
    let s2 = transition_task_state(s1, TaskEvent::SubmitReport, false);
    assert_eq!(s2, TaskState::Reported);
    let s3 = transition_task_state(s2, TaskEvent::GateAccept, true);
    assert_eq!(s3, TaskState::Accepted);
    assert!(!can_enter_landing(s3, false));
    assert!(can_enter_landing(s3, true));
    let s4 = transition_task_state(s3, TaskEvent::BeginLand, true);
    assert_eq!(s4, TaskState::Landing);
    assert!(!can_commit_landing(s4, false));
    assert!(can_commit_landing(s4, true));
    let s5 = transition_task_state(s4, TaskEvent::LandCommit, true);
    assert_eq!(s5, TaskState::Landed);

    // Rework paths from Reported, Gated, and Landing.
    assert_eq!(
        transition_task_state(TaskState::Reported, TaskEvent::GateReject, false),
        TaskState::Revise
    );
    assert_eq!(
        transition_task_state(TaskState::Accepted, TaskEvent::GateReject, true),
        TaskState::Revise
    );
    assert_eq!(
        transition_task_state(TaskState::Landing, TaskEvent::LandAbort, true),
        TaskState::Revise
    );
    assert_eq!(
        transition_task_state(TaskState::Revise, TaskEvent::SubmitReport, false),
        TaskState::Reported
    );

    // Terminal state checks.
    for state in TaskState::ALL {
        let terminal = is_terminal_task_state(state);
        assert_eq!(
            terminal,
            matches!(state, TaskState::Landed | TaskState::Cancelled)
        );
        if terminal {
            for ev in ALL_EVENTS {
                for gate_accepted in [false, true] {
                    assert_eq!(transition_task_state(state, ev, gate_accepted), state);
                }
            }
        }
    }
}

/// Independent reference encoding the fixed precedence of `node_upgrade.ca`.
fn expected_upgrade_decision(
    current_seq: i32,
    offered_seq: i32,
    trial_attempts: i32,
    max_attempts: i32,
    hash_ok: bool,
) -> UpgradeDecision {
    if offered_seq < current_seq {
        return UpgradeDecision::RejectRollback;
    }
    if offered_seq == current_seq {
        return UpgradeDecision::IgnoreAlreadyAtSeq;
    }
    if trial_attempts >= max_attempts {
        return UpgradeDecision::RollbackTrialExceeded;
    }
    if !hash_ok {
        return UpgradeDecision::RejectRollback;
    }
    UpgradeDecision::ApplyOffer
}

#[test]
fn node_upgrade_decision_discriminants_are_stable() {
    let variants = [
        UpgradeDecision::ApplyOffer,
        UpgradeDecision::IgnoreAlreadyAtSeq,
        UpgradeDecision::RejectRollback,
        UpgradeDecision::RollbackTrialExceeded,
    ];
    for (idx, decision) in variants.into_iter().enumerate() {
        let disc = i32::try_from(idx).expect("decision discriminant fits i32");
        assert_eq!(UpgradeDecision::from_i32(disc), Some(decision));
        assert_eq!(decision.as_i32(), disc);
    }
    assert_eq!(UpgradeDecision::from_i32(-1), None);
    assert_eq!(UpgradeDecision::from_i32(4), None);
}

#[test]
fn node_upgrade_boundary_and_precedence_contract_table() {
    // Anti-rollback is absolute: any older offer is rejected, even when the
    // trial budget is exhausted or the hash fails.
    assert_eq!(
        decide_upgrade(5, 4, 9, 3, false),
        UpgradeDecision::RejectRollback
    );
    assert_eq!(
        decide_upgrade(i32::MAX, i32::MIN, 0, 0, false),
        UpgradeDecision::RejectRollback
    );

    // Equal sequence is already at the offer; equality precedes strike/hash.
    assert_eq!(
        decide_upgrade(5, 5, 9, 3, false),
        UpgradeDecision::IgnoreAlreadyAtSeq
    );
    assert_eq!(
        decide_upgrade(0, 0, 0, 0, false),
        UpgradeDecision::IgnoreAlreadyAtSeq
    );

    // Newer offer with exhausted trial budget -> strike rollback.
    assert_eq!(
        decide_upgrade(1, 2, 3, 3, true),
        UpgradeDecision::RollbackTrialExceeded
    );
    assert_eq!(
        decide_upgrade(1, 2, 3, 3, false),
        UpgradeDecision::RollbackTrialExceeded
    );
    // max_attempts == 0 exhausts the budget for every non-negative attempt count.
    assert_eq!(
        decide_upgrade(0, 1, 0, 0, true),
        UpgradeDecision::RollbackTrialExceeded
    );
    // Boundary: attempts == max - 1 still has a trial left.
    assert_eq!(
        decide_upgrade(1, 2, 2, 3, true),
        UpgradeDecision::ApplyOffer
    );

    // Hash fail-closed: a newer offer with trials left and a bad hash is rejected.
    assert_eq!(
        decide_upgrade(1, 2, 0, 3, false),
        UpgradeDecision::RejectRollback
    );
    // Happy path: newer sequence, trials remaining, hash verified.
    assert_eq!(
        decide_upgrade(1, 2, 0, 3, true),
        UpgradeDecision::ApplyOffer
    );
}

#[test]
fn node_upgrade_exhaustive_1250_inputs_and_invariants() {
    let mut cases = 0usize;
    for current_seq in I32_BOUNDARIES {
        for offered_seq in I32_BOUNDARIES {
            for trial_attempts in I32_BOUNDARIES {
                for max_attempts in I32_BOUNDARIES {
                    for hash_ok in [false, true] {
                        let got = decide_upgrade(
                            current_seq,
                            offered_seq,
                            trial_attempts,
                            max_attempts,
                            hash_ok,
                        );
                        let want = expected_upgrade_decision(
                            current_seq,
                            offered_seq,
                            trial_attempts,
                            max_attempts,
                            hash_ok,
                        );
                        assert_eq!(
                            got, want,
                            "kernel diverged from reference at ({current_seq},{offered_seq},\
                             {trial_attempts},{max_attempts},{hash_ok})"
                        );

                        // Invariant 1: a failed hash NEVER yields ApplyOffer.
                        if !hash_ok {
                            assert_ne!(
                                got,
                                UpgradeDecision::ApplyOffer,
                                "hash-failed offer was applied: ({current_seq},{offered_seq},\
                                 {trial_attempts},{max_attempts})"
                            );
                        }
                        // Invariant 2: an older offer ALWAYS rejects as rollback.
                        if offered_seq < current_seq {
                            assert_eq!(
                                got,
                                UpgradeDecision::RejectRollback,
                                "older offer was not rejected: ({current_seq},{offered_seq},\
                                 {trial_attempts},{max_attempts},{hash_ok})"
                            );
                        }
                        // Invariant 3: a newer offer at/over the strike limit rolls back.
                        if offered_seq > current_seq && trial_attempts >= max_attempts {
                            assert_eq!(
                                got,
                                UpgradeDecision::RollbackTrialExceeded,
                                "strike limit not enforced: ({current_seq},{offered_seq},\
                                 {trial_attempts},{max_attempts},{hash_ok})"
                            );
                        }

                        cases += 1;
                    }
                }
            }
        }
    }
    // 5 i32 values ^ 4 integer params * 2 bool values == cairnc's 1250 cases.
    assert_eq!(cases, 1250);
}

#[test]
fn quota_routing_boundary_inputs_and_invariants() {
    let verdicts = [
        QuotaAdmitVerdict::Admit,
        QuotaAdmitVerdict::CoolUntilReset,
        QuotaAdmitVerdict::RejectExhausted,
        QuotaAdmitVerdict::DeferBusy,
    ];
    for (idx, verdict) in verdicts.into_iter().enumerate() {
        let disc = i32::try_from(idx).expect("verdict discriminant fits i32");
        assert_eq!(QuotaAdmitVerdict::from_i32(disc), Some(verdict));
        assert_eq!(verdict.as_i32(), disc);
    }
    assert_eq!(QuotaAdmitVerdict::from_i32(-1), None);
    assert_eq!(QuotaAdmitVerdict::from_i32(4), None);

    for remaining_pct in [i32::MIN, -100, -1, 0, 1, 50, 100, i32::MAX] {
        for disabled in [false, true] {
            for reset_in_future in [false, true] {
                for has_free_slot in [false, true] {
                    let got =
                        admit_node_quota(remaining_pct, disabled, reset_in_future, has_free_slot);
                    if disabled || remaining_pct <= 0 {
                        assert_ne!(got, QuotaAdmitVerdict::Admit);
                        let want = if reset_in_future {
                            QuotaAdmitVerdict::CoolUntilReset
                        } else {
                            QuotaAdmitVerdict::RejectExhausted
                        };
                        assert_eq!(got, want);
                    } else if !has_free_slot {
                        assert_eq!(got, QuotaAdmitVerdict::DeferBusy);
                    } else {
                        assert_eq!(got, QuotaAdmitVerdict::Admit);
                    }
                }
            }
        }
    }
}

#[test]
fn sealed_cairn_proof_matches_generated_rust_and_artifacts() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let proof_path = repo_root.join("spec/intent/cairn.proof.json");
    let proof_raw = fs::read_to_string(&proof_path).expect("read spec/intent/cairn.proof.json");
    let proof: serde_json::Value =
        serde_json::from_str(&proof_raw).expect("parse spec/intent/cairn.proof.json");

    assert_eq!(proof["schema"].as_str(), Some("cairn.proof.v1"));
    assert_eq!(proof["extern_policy"].as_str(), Some("require_real"));
    assert_eq!(
        proof["extern_stubbed"].as_array().map(Vec::len),
        Some(0),
        "extern_stubbed must be empty"
    );
    // The glob build seals every intent unit: gate_policy (264 cases:
    // evaluate_gate_policy 200 + gate_suite_for 64), node_upgrade (1250 cases),
    // quota_routing (40 cases), and task_lifecycle (98 cases) == 1652 cases.
    assert_eq!(proof["verified_cases"].as_u64(), Some(1652));

    // Every source listed in the proof must hash-match the committed `.ca`.
    let sources = proof["sources"]
        .as_array()
        .expect("cairn.proof.json sources array");
    for expected_source in [
        "gate_policy.ca",
        "node_upgrade.ca",
        "quota_routing.ca",
        "task_lifecycle.ca",
    ] {
        let source_entry = sources
            .iter()
            .find(|entry| entry["path"].as_str() == Some(expected_source))
            .unwrap_or_else(|| panic!("{expected_source} entry in cairn.proof.json sources"));
        let expected_src_sha = source_entry["sha256"]
            .as_str()
            .unwrap_or_else(|| panic!("{expected_source} sha256"));
        let disk_src = fs::read(repo_root.join("spec/intent").join(expected_source))
            .unwrap_or_else(|e| panic!("read spec/intent/{expected_source}: {e}"));
        assert_eq!(
            sha256_hex(&disk_src),
            expected_src_sha,
            "spec/intent/{expected_source} drifted from cairn.proof.json"
        );
    }
    assert_eq!(sources.len(), 4);

    // The aggregate header and release LLVM IR are the combined glob lowering.
    let expected_header_sha = proof["header_sha256"]
        .as_str()
        .expect("cairn.proof.json header_sha256");
    let disk_header = fs::read(repo_root.join("spec/intent/cairn.h")).expect("read cairn.h");
    assert_eq!(sha256_hex(&disk_header), expected_header_sha);

    let expected_release_ll_sha = proof["release_llvm_ir_sha256"]
        .as_str()
        .expect("cairn.proof.json release_llvm_ir_sha256");
    let disk_release_ll =
        fs::read(repo_root.join("spec/intent/cairn.release.ll")).expect("read cairn.release.ll");
    assert_eq!(sha256_hex(&disk_release_ll), expected_release_ll_sha);

    // The sealed cairn_verified.rs covers all three intent units verbatim and
    // must match proof rust_sha256 byte-for-byte with zero unsafe code.
    let expected_rust_sha = proof["rust_sha256"]
        .as_str()
        .expect("cairn.proof.json rust_sha256");
    let embedded_rust_sha = sha256_hex(EMBEDDED_CAIRN_VERIFIED_RS);
    assert_eq!(
        embedded_rust_sha, expected_rust_sha,
        "embedded crates/spawn-core/src/verified/cairn_verified.rs drifted from cairn.proof.json"
    );

    let disk_rust = fs::read(repo_root.join("crates/spawn-core/src/verified/cairn_verified.rs"))
        .expect("read generated cairn_verified.rs");
    assert_eq!(
        sha256_hex(&disk_rust),
        expected_rust_sha,
        "on-disk cairn_verified.rs drifted from cairn.proof.json"
    );
    let text = String::from_utf8_lossy(EMBEDDED_CAIRN_VERIFIED_RS);
    assert!(
        text.starts_with("#![forbid(unsafe_code)]"),
        "cairn_verified.rs must forbid unsafe code"
    );
    for unit_marker in [
        "spawn.gate_policy (v1)",
        "spawn.node_upgrade (v1)",
        "spawn.quota_routing (v1)",
        "spawn.task_lifecycle (v1)",
    ] {
        assert!(
            text.contains(unit_marker),
            "cairn_verified.rs missing {unit_marker}"
        );
    }
}

/// Independent reference encoding the fixed precedence of `gate_policy.ca`.
fn expected_gate_verdict(
    paired_required: bool,
    prod_net_loc: i32,
    loc_cap: i32,
    improved: bool,
    regressed: bool,
) -> GateVerdict {
    if regressed {
        return GateVerdict::RejectRegressed;
    }
    if paired_required && prod_net_loc > loc_cap && !improved {
        return GateVerdict::RejectLowRoiBloat;
    }
    GateVerdict::Accept
}

#[test]
fn gate_policy_verdict_discriminants_are_stable() {
    let variants = [
        GateVerdict::Accept,
        GateVerdict::RejectRegressed,
        GateVerdict::RejectLowRoiBloat,
    ];
    for (idx, verdict) in variants.into_iter().enumerate() {
        let disc = i32::try_from(idx).expect("verdict discriminant fits i32");
        assert_eq!(GateVerdict::from_i32(disc), Some(verdict));
        assert_eq!(verdict.as_i32(), disc);
    }
    assert_eq!(GateVerdict::from_i32(-1), None);
    assert_eq!(GateVerdict::from_i32(3), None);
}

#[test]
fn gate_policy_contract_table_enforces_both_invariants() {
    // Invariant 1: a regression ALWAYS rejects, regardless of paired mode,
    // LOC cap, or improvement flag.
    for paired in [false, true] {
        for improved in [false, true] {
            assert_eq!(
                evaluate_gate_policy(paired, 10_000, 1, improved, true),
                GateVerdict::RejectRegressed
            );
            assert_eq!(
                evaluate_gate_policy(paired, i32::MIN, i32::MAX, improved, true),
                GateVerdict::RejectRegressed
            );
        }
    }

    // Invariant 2: paired requirement + over-cap net LOC + no improvement
    // rejects as low-ROI bloat (with regressed == false; the overlap with a
    // regression is fixed to RejectRegressed by the absolute veto precedence).
    assert_eq!(
        evaluate_gate_policy(true, 201, 200, false, false),
        GateVerdict::RejectLowRoiBloat
    );
    assert_eq!(
        evaluate_gate_policy(true, 200, 200, false, false),
        GateVerdict::Accept,
        "LOC equal to the cap is not over cap"
    );
    assert_eq!(
        evaluate_gate_policy(true, 201, 200, true, false),
        GateVerdict::Accept,
        "a measured improvement justifies the LOC expansion"
    );
    assert_eq!(
        evaluate_gate_policy(false, 201, 200, false, false),
        GateVerdict::Accept,
        "direct_verify mode does not impose the paired LOC cap"
    );

    // A regression on top of the bloat condition is labeled the regression.
    assert_eq!(
        evaluate_gate_policy(true, 201, 200, false, true),
        GateVerdict::RejectRegressed
    );

    // Acceptance paths: within cap, or improved, or direct-verify.
    assert_eq!(
        evaluate_gate_policy(true, 100, 200, false, false),
        GateVerdict::Accept
    );
    assert_eq!(
        evaluate_gate_policy(true, 10_000, 200, true, false),
        GateVerdict::Accept
    );
    assert_eq!(
        evaluate_gate_policy(false, i32::MAX, i32::MIN, false, false),
        GateVerdict::Accept
    );
}

#[test]
fn gate_policy_exhaustive_200_inputs_and_invariants() {
    let mut cases = 0usize;
    for prod_net_loc in I32_BOUNDARIES {
        for loc_cap in I32_BOUNDARIES {
            for paired_required in [false, true] {
                for improved in [false, true] {
                    for regressed in [false, true] {
                        let got = evaluate_gate_policy(
                            paired_required,
                            prod_net_loc,
                            loc_cap,
                            improved,
                            regressed,
                        );
                        let want = expected_gate_verdict(
                            paired_required,
                            prod_net_loc,
                            loc_cap,
                            improved,
                            regressed,
                        );
                        assert_eq!(
                            got, want,
                            "kernel diverged from reference at ({paired_required},\
                             {prod_net_loc},{loc_cap},{improved},{regressed})"
                        );

                        // Invariant 1: regressed == true ALWAYS -> RejectRegressed.
                        if regressed {
                            assert_eq!(
                                got,
                                GateVerdict::RejectRegressed,
                                "regression was not rejected: ({paired_required},\
                                 {prod_net_loc},{loc_cap},{improved})"
                            );
                        }
                        // Invariant 2: the bloat predicate (non-regressed domain).
                        if !regressed && paired_required && prod_net_loc > loc_cap && !improved {
                            assert_eq!(
                                got,
                                GateVerdict::RejectLowRoiBloat,
                                "low-ROI bloat not rejected: ({prod_net_loc},{loc_cap})"
                            );
                        }
                        // No verdict may appear without its guard condition.
                        match got {
                            GateVerdict::Accept => {
                                assert!(!regressed);
                                assert!(!paired_required || prod_net_loc <= loc_cap || improved);
                            }
                            GateVerdict::RejectRegressed => assert!(regressed),
                            GateVerdict::RejectLowRoiBloat => {
                                assert!(!regressed);
                                assert!(paired_required);
                                assert!(prod_net_loc > loc_cap);
                                assert!(!improved);
                            }
                        }

                        cases += 1;
                    }
                }
            }
        }
    }
    // 5 i32 boundary values ^ 2 integer params * 2 bool values ^ 3 bool params
    // == cairnc's 200 cases.
    assert_eq!(cases, 200);
}

#[test]
fn gate_suite_discriminants_are_stable() {
    assert_eq!(GateSuite::from_i32(0), Some(GateSuite::Full));
    assert_eq!(GateSuite::from_i32(1), Some(GateSuite::WebDocsFastPath));
    assert_eq!(GateSuite::Full.as_i32(), 0);
    assert_eq!(GateSuite::WebDocsFastPath.as_i32(), 1);
    assert_eq!(GateSuite::from_i32(-1), None);
    assert_eq!(GateSuite::from_i32(2), None);
}

#[test]
fn gate_suite_for_exhaustive_64_inputs_and_invariants() {
    let mut cases = 0usize;
    for changed_rust in [false, true] {
        for changed_sql in [false, true] {
            for changed_script in [false, true] {
                for changed_other in [false, true] {
                    for changed_web in [false, true] {
                        for changed_docs in [false, true] {
                            let got = gate_suite_for(
                                changed_rust,
                                changed_sql,
                                changed_script,
                                changed_other,
                                changed_web,
                                changed_docs,
                            );
                            let pure_web_or_docs = !changed_rust
                                && !changed_sql
                                && !changed_script
                                && !changed_other
                                && (changed_web || changed_docs);
                            let want = if pure_web_or_docs {
                                GateSuite::WebDocsFastPath
                            } else {
                                GateSuite::Full
                            };
                            assert_eq!(
                                got, want,
                                "mismatch for ({changed_rust},{changed_sql},{changed_script},\
                                 {changed_other},{changed_web},{changed_docs})"
                            );
                            match got {
                                GateSuite::WebDocsFastPath => assert!(pure_web_or_docs),
                                GateSuite::Full => assert!(!pure_web_or_docs),
                            }
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 64);
}

#[test]
fn mission_halt_fence_proof_matches_source_and_rust_artifact() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let ca_bytes = fs::read(repo_root.join("spec/cairn/mission_halt_fence.ca")).expect("read .ca");
    let proof_raw = fs::read_to_string(repo_root.join("spec/cairn/mission_halt_fence.proof.json"))
        .expect("read .proof.json");
    let proof: serde_json::Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["sources"][0]["path"], "mission_halt_fence.ca");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 100);
    assert_eq!(
        sha256_hex(&ca_bytes),
        proof["sources"][0]["sha256"].as_str().unwrap()
    );
    let rs_bytes = include_bytes!("mission_halt_fence.rs");
    assert_eq!(sha256_hex(rs_bytes), proof["rust_sha256"].as_str().unwrap());
}

#[test]
fn mission_halt_fence_strike_increments_and_enum_roundtrip() {
    use super::mission_halt_fence::{
        SpawnMissionHaltFenceAutoResumeVerdict as AutoResumeVerdict,
        SpawnMissionHaltFenceSettlementKind as SettlementKind,
        spawn_mission_halt_fence_halt_strike_increments as halt_strike_increments,
        spawn_mission_halt_fence_settlement_strikes as settlement_strikes,
    };

    let all_kinds = [
        SettlementKind::CandidateAborted,
        SettlementKind::HostFault,
        SettlementKind::MainRed,
        SettlementKind::OfflineRegistryGap,
        SettlementKind::NoRoom,
        SettlementKind::Stale,
        SettlementKind::Unknown,
    ];
    for (idx, kind) in all_kinds.into_iter().enumerate() {
        let disc = i32::try_from(idx).unwrap();
        assert_eq!(SettlementKind::from_i32(disc), Some(kind));
        assert_eq!(kind.as_i32(), disc);
        assert_eq!(
            settlement_strikes(kind),
            kind == SettlementKind::CandidateAborted
        );
    }
    assert_eq!(SettlementKind::from_i32(-1), None);
    assert_eq!(SettlementKind::from_i32(7), None);

    let all_verdicts = [
        AutoResumeVerdict::Resume,
        AutoResumeVerdict::StayHaltedPaused,
        AutoResumeVerdict::StayHaltedBudgetExhausted,
        AutoResumeVerdict::StayHaltedCooldown,
        AutoResumeVerdict::StayHaltedNotAbortStreak,
    ];
    for (idx, v) in all_verdicts.into_iter().enumerate() {
        let disc = i32::try_from(idx).unwrap();
        assert_eq!(AutoResumeVerdict::from_i32(disc), Some(v));
        assert_eq!(v.as_i32(), disc);
    }
    assert_eq!(AutoResumeVerdict::from_i32(-1), None);
    assert_eq!(AutoResumeVerdict::from_i32(5), None);

    // Non-candidate settlements NEVER increment gate_aborts across all strikes.
    for strikes in [i32::MIN, -1, 0, 1, 2, 3, 4, i32::MAX] {
        for kind in all_kinds {
            let next = halt_strike_increments(strikes, kind);
            let expected = if kind == SettlementKind::CandidateAborted {
                if strikes < 0 {
                    1
                } else {
                    strikes.saturating_add(1).min(3)
                }
            } else {
                strikes.max(0)
            };
            assert_eq!(next, expected, "kind={kind:?} strikes={strikes}");
        }
    }
}

#[test]
fn mission_halt_fence_auto_resume_and_saturating_elapsed_exhaustive() {
    use super::mission_halt_fence::{
        SpawnMissionHaltFenceAutoResumeVerdict as AutoResumeVerdict,
        spawn_mission_halt_fence_auto_resume_allowed as auto_resume_allowed,
        spawn_mission_halt_fence_saturating_elapsed_ms as saturating_elapsed_ms,
    };

    // Saturating elapsed ms matches i64::saturating_sub across extremes.
    let i64_bounds = [
        i64::MIN,
        i64::MIN + 1,
        -1,
        0,
        1,
        600_000,
        i64::MAX - 1,
        i64::MAX,
    ];
    for now in i64_bounds {
        for since in i64_bounds {
            assert_eq!(
                saturating_elapsed_ms(now, since),
                now.saturating_sub(since),
                "now={now} since={since}"
            );
        }
    }

    // Exhaustive auto-resume admissibility fence parity.
    for halted_streak in [false, true] {
        for paused in [false, true] {
            for count in [-1, 0, 1, 2, 3, 4, i32::MAX] {
                for max in [-1, 0, 1, 3, i32::MAX] {
                    for elapsed in [i64::MIN, -1, 0, 599_999, 600_000, i64::MAX] {
                        for cooldown in [-1, 0, 600_000, i64::MAX] {
                            let got = auto_resume_allowed(
                                halted_streak,
                                paused,
                                count,
                                max,
                                elapsed,
                                cooldown,
                            );
                            let want = if !halted_streak {
                                AutoResumeVerdict::StayHaltedNotAbortStreak
                            } else if paused {
                                AutoResumeVerdict::StayHaltedPaused
                            } else if max <= 0 || count < 0 || count >= max {
                                AutoResumeVerdict::StayHaltedBudgetExhausted
                            } else if elapsed < 0 || elapsed < cooldown {
                                AutoResumeVerdict::StayHaltedCooldown
                            } else {
                                AutoResumeVerdict::Resume
                            };
                            assert_eq!(
                                got, want,
                                "({halted_streak},{paused},{count},{max},{elapsed},{cooldown})"
                            );
                        }
                    }
                }
            }
        }
    }
}
