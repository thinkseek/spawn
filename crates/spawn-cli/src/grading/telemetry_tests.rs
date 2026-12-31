use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::control::TaskEpisode;
use spawn_core::event::ModelProfile;
use spawn_core::grading::{GradedPreset, PresetState, SkillGrade};
use spawn_postgres::{EvalFunnelSample, EvalGateEvent, EvalReviewRejection};

use super::*;
use crate::grading::SystemFrictionView;
use crate::grading::drift_matrix::DAY_MS;
use crate::grading::evaluator_report::{LiveEvalContext, api_evaluation_live_with_telemetry};
use crate::model_prices::Prices;

fn preset(id: &str, model: &str, grade: SkillGrade, since: i64) -> GradedPreset {
    GradedPreset {
        preset_id: id.into(),
        engine_label: "claude".into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 10,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: Some(grade),
        window_start_ms: since,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        async_only: false,
    }
}

fn ep(
    id: i64,
    preset_id: &str,
    difficulty: &str,
    assigned: i64,
    closed: i64,
    rework: u32,
    outcome: &str,
) -> TaskEpisode {
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": difficulty, "preset_id": preset_id, "first_preset_id": preset_id,
        "pinned": false, "state": "landed", "outcome": outcome,
        "rework": rework, "quality_rejections": rework, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": assigned,
        "first_delivered_at_ms": assigned, "delivered_at_ms": assigned,
        "closed_at_ms": closed, "updated_at_ms": closed, "stages": []
    }))
    .expect("valid test episode")
}

fn telemetry(floor_ms: i64) -> EvaluationTelemetry {
    EvaluationTelemetry {
        floor_ms: Some(floor_ms),
        ..Default::default()
    }
}

#[test]
fn funnel_percentiles_from_pg_samples_and_empty_graceful() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let mut t = telemetry(since);
    for i in 0..5i64 {
        let base = since + 1_000_000 + i * 10_000_000;
        let sec = |s: i64| base + s * 1_000;
        t.funnel.push(EvalFunnelSample {
            task_id: i + 1,
            created_at_ms: base,
            leased_at_ms: Some(sec(1 + i)),
            reported_at_ms: Some(sec(11 + i + 60)),
            gate_start_at_ms: Some(sec(11 + i + 60 + 10 + i)),
            gate_enqueued_at_ms: None,
            gate_verdict_at_ms: Some(sec(11 + i + 60 + 10 + i + 30 + i)),
            landed_at_ms: Some(sec(11 + i + 60 + 10 + i + 30 + i + 10 + i)),
        });
    }
    let f = build_funnel(&catalog, &[], now, &t);
    assert_eq!(f["sample_tasks"], json!(5));
    assert_eq!(f["window_since_ms"], json!(since));
    let queue = &f["queue_wait_s"];
    assert_eq!(queue["n"], json!(5));
    assert_eq!(queue["p50_secs"], json!(3.0));
    assert_eq!(queue["p95_secs"], json!(5.0));
    assert_eq!(queue["p99_secs"], json!(5.0));
    assert_eq!(f["agent_exec_s"]["p50_secs"], json!(70.0));
    assert_eq!(f["gate_wait_s"]["p50_secs"], json!(12.0));
    assert_eq!(f["gate_exec_s"]["p50_secs"], json!(32.0));
    assert_eq!(f["land_lag_s"]["p50_secs"], json!(12.0));
    assert_eq!(f["total_cycle_s"]["p50_secs"], json!(129.0));

    let empty = build_funnel(&catalog, &[], now, &telemetry(since));
    assert_eq!(empty["sample_tasks"], json!(0));
    for stage in [
        "queue_wait_s",
        "agent_exec_s",
        "gate_wait_s",
        "gate_exec_s",
        "land_lag_s",
        "total_cycle_s",
    ] {
        assert_eq!(empty[stage]["n"], json!(0), "{stage}");
        assert_eq!(empty[stage]["p50_secs"], json!(null), "{stage}");
        assert_eq!(empty[stage]["p95_secs"], json!(null), "{stage}");
        assert_eq!(empty[stage]["p99_secs"], json!(null), "{stage}");
    }
}

#[test]
fn funnel_derives_loop_stages_from_replayed_episode_stages() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let base = 39 * DAY_MS;
    let mut e = ep(1, "p-l2", "l2", base, base + 120_000, 0, "landed");
    e.first_delivered_at_ms = Some(base + 10_000);
    e.delivered_at_ms = Some(base + 10_000);
    e.stages = serde_json::from_value(json!([
        {"event_seq": 1, "at_ms": base + 10_000, "kind": "TaskDelivered"},
        {"event_seq": 2, "at_ms": base + 70_000, "kind": "TaskReported"},
        {"event_seq": 3, "at_ms": base + 100_000, "kind": "TaskGated"},
        {"event_seq": 4, "at_ms": base + 120_000, "kind": "TaskLanded"}
    ]))
    .expect("stages");
    e.gate_verdicts = serde_json::from_value(json!([{
        "event_seq": 3, "at_ms": base + 100_000, "revision": 0,
        "verdict": "accepted", "class": "code"
    }]))
    .expect("gate verdict");
    let f = build_funnel(&catalog, &[e], now, &telemetry(since));
    assert_eq!(f["sample_tasks"], json!(1));
    assert_eq!(f["queue_wait_s"]["p50_secs"], json!(10.0));
    assert_eq!(f["agent_exec_s"]["p50_secs"], json!(60.0));
    assert_eq!(f["land_lag_s"]["p50_secs"], json!(20.0));
    assert_eq!(f["total_cycle_s"]["p50_secs"], json!(120.0));
    assert_eq!(f["gate_wait_s"]["n"], json!(0));
    assert_eq!(f["gate_exec_s"]["n"], json!(0));
}

fn gate_event(verdict: &str, evidence: Option<&str>, reason: Option<&str>) -> EvalGateEvent {
    EvalGateEvent {
        at_ms: 1,
        verdict: verdict.into(),
        scenario: None,
        evidence: evidence.map(Into::into),
        reason: reason.map(Into::into),
        note: None,
        refusal_kind: None,
        exit_code: None,
        wasted_secs: None,
    }
}

fn attribution_fixture(since: i64) -> (EvaluationTelemetry, Vec<TaskEpisode>) {
    let mut t = telemetry(since);
    let mut aborted = |scenario: &str, exit: Option<i32>, wasted: Option<u64>| {
        let mut ev = gate_event("aborted", None, None);
        ev.scenario = Some(scenario.into());
        ev.exit_code = exit;
        ev.wasted_secs = wasted;
        t.gate_events.push(ev);
    };
    aborted("check-tests.sh", Some(3), Some(12));
    aborted("check-tests.sh", Some(3), Some(8));
    aborted("check-fmt.sh", None, None);
    let mut hf = |evidence: &str, reason: Option<&str>, wasted: Option<u64>| {
        let mut ev = gate_event("host_fault", Some(evidence), reason);
        ev.wasted_secs = wasted;
        t.gate_events.push(ev);
    };
    hf("tmpfs_budget_exceeded", None, Some(5));
    hf("main_red", None, Some(2));
    hf(
        "gate",
        Some("the gate cargo registry is missing anstream v1.0.0 required by the lock"),
        None,
    );
    for (verdict, reason, wasted) in [
        ("rejected", "cargo fmt --check failed", Some(3)),
        ("rejected", "clippy denied warnings", Some(4)),
        ("rejected", "tsc --noEmit failed", Some(5)),
        ("rejected", "check-tests.sh failed: test x", Some(6)),
        ("conflict", "merge conflict against main", Some(7)),
        ("incompatible", "something else", Some(1)),
    ] {
        let mut ev = gate_event(verdict, None, Some(reason));
        ev.wasted_secs = wasted;
        t.gate_events.push(ev);
    }
    t.review_rejections.push(EvalReviewRejection {
        at_ms: 2,
        text: Some("rustfmt failed".into()),
        wasted_secs: None,
    });
    let base = 39 * DAY_MS;
    let eps = (0..4)
        .map(|i| {
            let rework = u32::from(i >= 2) + u32::from(i == 3);
            ep(
                i + 1,
                "p-l2",
                "l2",
                base + i * 1_000,
                base + 60_000 + i * 1_000,
                rework,
                "landed",
            )
        })
        .collect();
    (t, eps)
}

#[test]
fn attribution_groups_aborts_host_faults_rejections_and_landing_rates() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let (t, eps) = attribution_fixture(since);
    let a = build_attribution(&catalog, &eps, now, &t);
    assert_eq!(a["gate_aborts"]["total"], json!(3));
    assert_eq!(a["gate_aborts"]["wasted_secs"], json!(20));
    let groups = a["gate_aborts"]["by_scenario_exit_code"]
        .as_array()
        .expect("groups");
    assert_eq!(
        groups[0],
        json!({"scenario": "check-tests.sh", "exit_code": 3, "count": 2, "wasted_secs": 20})
    );
    assert_eq!(
        groups[1],
        json!({"scenario": "check-fmt.sh", "exit_code": null, "count": 1, "wasted_secs": null})
    );
    assert_eq!(a["gate_host_faults"]["total"], json!(3));
    assert_eq!(a["gate_host_faults"]["wasted_secs"], json!(7));
    let reasons = a["gate_host_faults"]["by_reason"]
        .as_array()
        .expect("reasons");
    let reason_counts: BTreeMap<&str, u64> = reasons
        .iter()
        .map(|r| (r["reason"].as_str().unwrap(), r["count"].as_u64().unwrap()))
        .collect();
    assert_eq!(reason_counts["tmpfs_budget_exceeded"], 1);
    assert_eq!(reason_counts["main_red"], 1);
    assert_eq!(reason_counts["registry_gap"], 1);
    assert_eq!(a["quality_rejections"]["total"], json!(7));
    assert_eq!(a["quality_rejections"]["wasted_secs"], json!(26));
    let causes = &a["quality_rejections"]["by_cause"];
    for (cause, count, wasted) in [
        ("fmt", 2, 3),
        ("clippy", 1, 4),
        ("tsc", 1, 5),
        ("test", 1, 6),
        ("merge_conflict", 1, 7),
        ("other", 1, 1),
    ] {
        assert_eq!(causes[cause]["count"], json!(count), "{cause}");
        assert_eq!(causes[cause]["wasted_secs"], json!(wasted), "{cause}");
    }
    assert_eq!(a["landed_tasks"], json!(4));
    assert_eq!(a["rework_revisions"], json!(3));
    assert_eq!(a["rework_ratio"], json!(0.75));
    assert_eq!(a["first_pass_landed_tasks"], json!(2));
    assert_eq!(a["first_pass_land_rate_bps"], json!(5000));
}

#[test]
fn attribution_guards_zero_landed_and_episode_fallback() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let empty = build_attribution(&catalog, &[], now, &telemetry(since));
    assert_eq!(empty["rework_ratio"], json!(null));
    assert_eq!(empty["first_pass_land_rate_bps"], json!(null));
    assert_eq!(empty["gate_aborts"]["total"], json!(0));
    assert_eq!(empty["gate_host_faults"]["total"], json!(0));
    for cause in QUALITY_CAUSES {
        assert_eq!(
            empty["quality_rejections"]["by_cause"][cause]["count"],
            json!(0)
        );
    }
    let base = 39 * DAY_MS;
    let mut e = ep(1, "p-l2", "l2", base, base + 60_000, 0, "landed");
    e.scenario = Some("check-tests.sh".into());
    e.gate_verdicts = serde_json::from_value(json!([
        {"event_seq": 1, "at_ms": base + 10_000, "revision": 0, "verdict": "aborted", "class": "infrastructure"},
        {"event_seq": 2, "at_ms": base + 20_000, "revision": 1, "verdict": "rejected", "class": "code", "note": "check-fmt.sh failed"},
        {"event_seq": 3, "at_ms": base + 30_000, "revision": 1, "verdict": "host_fault", "class": "infrastructure", "note": "main of /repo is red on check-tests.sh"}
    ]))
    .expect("gates");
    let a = build_attribution(&catalog, &[e], now, &telemetry(since));
    assert_eq!(a["gate_aborts"]["total"], json!(1));
    assert_eq!(
        a["gate_host_faults"]["by_reason"][0]["reason"],
        json!("main_red")
    );
    assert_eq!(
        a["quality_rejections"]["by_cause"]["fmt"]["count"],
        json!(1)
    );
}

#[test]
fn counterfactual_rows_regret_costs_canary_and_post_revise_rates() {
    let since = 30 * DAY_MS;
    let catalog = vec![
        preset("cheap-l2", "gemini-helium", SkillGrade::L2, since),
        preset("pricey-l2", "claude-opus-5-5", SkillGrade::L2, since),
    ];
    let base = 39 * DAY_MS;
    let mut eps = Vec::new();
    for i in 0..5 {
        eps.push(ep(
            i + 1,
            "cheap-l2",
            "l2",
            base + i * 1_000,
            base + 60_000 + i * 1_000,
            0,
            "landed",
        ));
        let rework = u32::from(i == 0);
        let dur = if i == 4 { 200_000 } else { 120_000 };
        eps.push(ep(
            100 + i,
            "pricey-l2",
            "l2",
            base + i * 1_000,
            base + dur + i * 1_000,
            rework,
            "landed",
        ));
    }
    let cf = build_counterfactual(&catalog, &eps, &Prices::built_in());
    assert_eq!(cf["min_evidence_samples"], json!(MIN_EVIDENCE_SAMPLES));
    assert_eq!(cf["rows_total"], json!(2));
    assert_eq!(cf["truncated"], json!(false));
    let rows = cf["rows"].as_array().expect("rows");
    let cheap = rows.iter().find(|r| r["preset_id"] == "cheap-l2").unwrap();
    let pricey = rows.iter().find(|r| r["preset_id"] == "pricey-l2").unwrap();
    assert_eq!(cheap["difficulty"], json!("l2"));
    assert_eq!(cheap["judged_samples"], json!(5));
    assert_eq!(cheap["clean_first_pass_bps"], json!(10_000));
    assert_eq!(cheap["post_revise_land_bps"], json!(null));
    assert_eq!(cheap["p80_duration_secs"], json!(60));
    assert_eq!(cheap["tokens_per_landed"], json!(188_000));
    assert_eq!(cheap["canary_samples"], json!(5));
    assert_eq!(cheap["canary_min_samples"], json!(5));
    assert_eq!(cheap["canary_progress"], json!("5/5"));
    assert_eq!(cheap["evidence_sufficient"], json!(true));
    assert_eq!(pricey["clean_first_pass_bps"], json!(8000));
    assert_eq!(pricey["post_revise_land_bps"], json!(10_000));
    assert_eq!(pricey["revised_samples"], json!(1));
    assert_eq!(pricey["p80_duration_secs"], json!(120));
    assert_eq!(pricey["tokens_per_landed"], json!(225_600));
    let (cheap_cash, pricey_cash) = (
        cheap["cash_micro_usd_per_landed"].as_u64().unwrap(),
        pricey["cash_micro_usd_per_landed"].as_u64().unwrap(),
    );
    assert!(pricey_cash > cheap_cash);
    assert_eq!(cheap["cost_regret_micro_usd"], json!(0));
    assert_eq!(cheap["latency_regret_secs"], json!(0));
    assert_eq!(
        pricey["cost_regret_micro_usd"],
        json!(pricey_cash - cheap_cash)
    );
    assert_eq!(pricey["latency_regret_secs"], json!(60));
    assert_eq!(
        cf["best_eligible"]["l2"]["cost_preset_id"],
        json!("cheap-l2")
    );
    assert_eq!(
        cf["best_eligible"]["l2"]["latency_preset_id"],
        json!("cheap-l2")
    );
}

#[test]
fn proof_chain_snapshot_uses_counts_and_episode_fallback() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let mut t = telemetry(since);
    t.gate_verdicts_total = Some(10);
    t.main_red_gate_events = Some(2);
    t.proof_chain = ProofChainInputs {
        cairn_kernels_verified: Some(11),
        cairn_kernels_total: Some(11),
        cairn_verified_ok: Some(true),
        feature_truth_counts: Some(FeatureTruthCounts {
            undefined: 1,
            unproven: 2,
            verified: 3,
            live: 4,
            unverified_live_drift: 5,
        }),
        feature_missions: Some(1),
        baseline_ttl_state: Some("fresh".into()),
        blocking_task_id: None,
        baseline_signed: Some(true),
        remediation_hint: None,
    };
    let pc = build_proof_chain(&catalog, &[], now, &t);
    assert_eq!(pc["cairn_kernels_verified"], json!(11));
    assert_eq!(pc["cairn_kernels_total"], json!(11));
    assert_eq!(pc["cairn_verified_ok"], json!(true));
    assert_eq!(
        pc["feature_truth_counts"],
        json!({"undefined": 1, "unproven": 2, "verified": 3, "live": 4, "unverified_live_drift": 5})
    );
    assert_eq!(pc["main_green_ratio_bps"], json!(8000));
    assert_eq!(pc["baseline_ttl_state"], json!("fresh"));
    assert_eq!(pc["blocking_task_id"], json!(null));
    assert_eq!(pc["baseline_signed"], json!(true));
    assert_eq!(pc["remediation_hint"], json!(null));

    let base = 39 * DAY_MS;
    let mut e = ep(1, "p-l2", "l2", base, base + 60_000, 0, "landed");
    e.gate_verdicts = serde_json::from_value(json!([
        {"event_seq": 1, "at_ms": base + 10_000, "revision": 0, "verdict": "accepted", "class": "code"},
        {"event_seq": 2, "at_ms": base + 20_000, "revision": 1, "verdict": "host_fault", "class": "infrastructure", "note": "main red on check-tests.sh"}
    ]))
    .expect("gates");
    let fallback = build_proof_chain(&catalog, &[e], now, &telemetry(since));
    assert_eq!(fallback["gate_verdicts_total"], json!(2));
    assert_eq!(fallback["main_red_gate_events"], json!(1));
    assert_eq!(fallback["main_green_ratio_bps"], json!(5000));
    assert_eq!(fallback["baseline_ttl_state"], json!(null));
    assert_eq!(fallback["cairn_kernels_total"], json!(null));
    assert_eq!(fallback["blocking_task_id"], json!(null));
    assert_eq!(fallback["baseline_signed"], json!(null));
    assert_eq!(fallback["remediation_hint"], json!(null));
}

#[test]
fn proof_chain_exposes_reanchor_diagnostics_for_legacy_gap_and_healthy() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let sha = "ed93f743e5630000000000000000000000000000";
    let expected_cmd = format!("spawn features verify --commit {sha}");

    let gap_snapshot = json!({
        "cairn_kernels_verified": 17,
        "cairn_kernels_total": 17,
        "cairn_verified_ok": true,
        "feature_truth_counts": {
            "undefined": 0, "unproven": 53, "verified": 0, "live": 0, "unverified_live_drift": 0
        },
        "feature_missions": 1,
        "baseline_ttl_state": "missing_timestamp",
        "blocking_task_id": 29,
        "baseline_signed": false,
        "remediation_hint": expected_cmd,
    });
    let mut gap_tel = telemetry(since);
    gap_tel.proof_chain = proof_chain_from_snapshot(&gap_snapshot);
    let gap_pc = build_proof_chain(&catalog, &[], now, &gap_tel);
    assert_eq!(gap_pc["blocking_task_id"], json!(29));
    assert_eq!(gap_pc["baseline_signed"], json!(false));
    assert_eq!(
        gap_pc["remediation_hint"],
        json!(format!("spawn features verify --commit {sha}"))
    );
    assert_eq!(gap_pc["cairn_verified_ok"], json!(true));
    assert_eq!(gap_pc["feature_truth_counts"]["unproven"], json!(53));

    let healthy_snapshot = json!({
        "cairn_kernels_verified": 17,
        "cairn_kernels_total": 17,
        "cairn_verified_ok": true,
        "feature_truth_counts": {
            "undefined": 0, "unproven": 0, "verified": 0, "live": 53, "unverified_live_drift": 0
        },
        "feature_missions": 1,
        "baseline_ttl_state": "fresh",
        "blocking_task_id": null,
        "baseline_signed": true,
        "remediation_hint": null,
    });
    let mut healthy_tel = telemetry(since);
    healthy_tel.proof_chain = proof_chain_from_snapshot(&healthy_snapshot);
    let healthy_pc = build_proof_chain(&catalog, &[], now, &healthy_tel);
    assert_eq!(healthy_pc["blocking_task_id"], json!(null));
    assert_eq!(healthy_pc["baseline_signed"], json!(true));
    assert_eq!(healthy_pc["remediation_hint"], json!(null));
    assert_eq!(healthy_pc["baseline_ttl_state"], json!("fresh"));
    assert_eq!(healthy_pc["feature_truth_counts"]["live"], json!(53));
}

#[test]
fn host_fault_and_rejection_classifiers_cover_real_reason_strings() {
    assert_eq!(
        host_fault_reason(Some("tmpfs_budget_exceeded"), None),
        "tmpfs_budget_exceeded"
    );
    assert_eq!(
        host_fault_reason(Some("agent_drained"), None),
        "agent_drained"
    );
    assert_eq!(
        host_fault_reason(
            Some("gate"),
            Some("the gate cargo registry is missing foo v1.2.3 required by the lock")
        ),
        "registry_gap"
    );
    assert_eq!(
        host_fault_reason(
            None,
            Some("host fault: the base disagrees with itself: 001.sh")
        ),
        "base_disagrees"
    );
    assert_eq!(rejection_cause(Some("conflict"), ""), "merge_conflict");
    assert_eq!(rejection_cause(None, "cargo fmt --check"), "fmt");
    assert_eq!(rejection_cause(None, "clippy denied"), "clippy");
    assert_eq!(rejection_cause(None, "tsc --noEmit"), "tsc");
    assert_eq!(rejection_cause(None, "test foo FAILED"), "test");
    assert_eq!(rejection_cause(None, "unknown failure"), "other");
}

#[test]
fn evaluation_payload_includes_new_fields_alongside_pillars() {
    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let friction = SystemFrictionView::default();
    let ctx = LiveEvalContext {
        friction: &friction,
        activity: &[],
        now_ms: now,
        classifier_status: None,
        reprobe_interval_secs: None,
    };
    let rep = api_evaluation_live_with_telemetry(
        &catalog,
        &[],
        &[],
        &Prices::built_in(),
        &ctx,
        &telemetry(since),
    );
    for key in [
        "pillars",
        "rsi_diagnostics",
        "funnel",
        "attribution",
        "counterfactual",
        "proof_chain",
        "missions_summary",
    ] {
        assert!(rep.get(key).is_some(), "missing {key}");
    }
    assert_eq!(rep["funnel"]["sample_tasks"], json!(0));
    assert_eq!(rep["attribution"]["landed_tasks"], json!(0));
    assert_eq!(rep["counterfactual"]["rows"], json!([]));
    assert_eq!(rep["missions_summary"], json!([]));
}

fn mission_ep(
    id: i64,
    mission_id: i64,
    assigned: i64,
    rework: u32,
    state: &str,
    outcome: &str,
) -> TaskEpisode {
    let mut e = ep(
        id,
        "p-l2",
        "l2",
        assigned,
        assigned + 60_000,
        rework,
        outcome,
    );
    e.mission_id = mission_id;
    e.state = state.parse().expect("valid task state");
    e
}

fn gate_wait_sample(task_id: i64, base: i64, wait_ms: i64) -> EvalFunnelSample {
    EvalFunnelSample {
        task_id,
        created_at_ms: base,
        leased_at_ms: Some(base + 1_000),
        reported_at_ms: Some(base + 10_000),
        gate_start_at_ms: Some(base + 10_000 + wait_ms),
        gate_enqueued_at_ms: None,
        gate_verdict_at_ms: Some(base + 10_000 + wait_ms + 5_000),
        landed_at_ms: Some(base + 10_000 + wait_ms + 10_000),
    }
}

#[test]
fn funnel_and_missions_gate_wait_prefer_gate_enqueued_over_round1_reported() {
    let (now, since, base) = (40 * DAY_MS, 30 * DAY_MS, 39 * DAY_MS);
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let eps = vec![
        mission_ep(1, 1, base, 0, "landed", "landed"),
        mission_ep(2, 2, base, 0, "landed", "landed"),
    ];
    let mut t = telemetry(since);
    t.funnel = vec![
        // Round-1 reported 2h before final gate lease, but matched gate job waited only 8s.
        EvalFunnelSample {
            task_id: 1,
            created_at_ms: base,
            leased_at_ms: Some(base + 1_000),
            reported_at_ms: Some(base + 10_000),
            gate_start_at_ms: Some(base + 7_218_000),
            gate_enqueued_at_ms: Some(base + 7_210_000),
            gate_verdict_at_ms: Some(base + 7_248_000),
            landed_at_ms: Some(base + 7_250_000),
        },
        // Missing gate_enqueued_at_ms falls back to reported_at_ms (14s).
        gate_wait_sample(2, base, 14_000),
    ];
    let funnel = build_funnel(&catalog, &eps, now, &t);
    assert_eq!(funnel["gate_wait_s"]["p50_secs"], json!(8.0));
    assert_eq!(funnel["gate_wait_s"]["p95_secs"], json!(14.0));

    let rows = crate::grading::evaluator_report::build_missions_summary(&catalog, &eps, now, &t);
    assert_eq!(rows[0]["gate_wait_p50"], json!(8.0));
    assert_eq!(rows[1]["gate_wait_p50"], json!(14.0));
}

#[test]
fn missions_summary_multi_mission_metrics_and_gate_wait() {
    let (now, since, base) = (40 * DAY_MS, 30 * DAY_MS, 39 * DAY_MS);
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let eps = vec![
        mission_ep(1, 1, base, 0, "landed", "landed"),
        mission_ep(2, 1, base + 1_000, 1, "landed", "landed"),
        mission_ep(3, 1, since - 1_000, 0, "landed", "landed"),
        mission_ep(4, 1, since - 5_000, 0, "delivered", "in_flight"),
        mission_ep(5, 1, base + 2_000, 0, "revise", "in_flight"),
        mission_ep(6, 1, base + 3_000, 0, "cancelled", "cancelled"),
        mission_ep(7, 2, base, 0, "landed", "landed"),
        mission_ep(8, 2, base + 1_000, 0, "landed", "landed"),
        mission_ep(9, 2, base + 2_000, 0, "landed", "landed"),
        mission_ep(10, 2, base + 3_000, 0, "accepted", "accepted"),
        mission_ep(11, 2, base + 4_000, 0, "landing", "in_flight"),
    ];
    let mut t = telemetry(since);
    t.missions = vec![
        MissionSummaryMeta {
            mission_id: 1,
            sources: vec!["/data01/sources/spawn.git".into()],
        },
        MissionSummaryMeta {
            mission_id: 2,
            sources: vec!["/data01/sources/game-10001.git/".into()],
        },
    ];
    t.funnel = vec![
        gate_wait_sample(1, base, 12_000),
        gate_wait_sample(2, base, 18_500),
        gate_wait_sample(5, base, 30_000),
        gate_wait_sample(7, base, 9_000),
    ];
    let rows = crate::grading::evaluator_report::build_missions_summary(&catalog, &eps, now, &t);
    assert_eq!(
        rows,
        json!([
            {
                "mission_id": 1,
                "repo": "spawn.git",
                "landed": 2,
                "first_pass_bps": 5000,
                "gate_wait_p50": 18.5,
                "active_tasks": 2,
            },
            {
                "mission_id": 2,
                "repo": "game-10001.git",
                "landed": 3,
                "first_pass_bps": 10000,
                "gate_wait_p50": 9.0,
                "active_tasks": 1,
            },
        ])
    );
    let attr = build_attribution(&catalog, &eps, now, &t);
    let landed_sum: u64 = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["landed"].as_u64().unwrap())
        .sum();
    assert_eq!(Some(landed_sum), attr["landed_tasks"].as_u64());
}

#[test]
fn missions_summary_handles_empty_no_source_and_missing_meta() {
    let (now, since, base) = (40 * DAY_MS, 30 * DAY_MS, 39 * DAY_MS);
    let catalog = vec![preset("p-l2", "model-l2", SkillGrade::L2, since)];
    let eps = vec![mission_ep(99, 4, base, 0, "assigned", "in_flight")];
    let mut t = telemetry(since);
    t.missions = vec![
        MissionSummaryMeta {
            mission_id: 3,
            sources: vec![],
        },
        MissionSummaryMeta {
            mission_id: 5,
            sources: vec!["   ".into(), "/".into(), "/tmp/.".into(), "/tmp/..".into()],
        },
    ];
    let rows = crate::grading::evaluator_report::build_missions_summary(&catalog, &eps, now, &t);
    assert_eq!(
        rows,
        json!([
            {
                "mission_id": 3,
                "repo": "mission-3",
                "landed": 0,
                "first_pass_bps": null,
                "gate_wait_p50": null,
                "active_tasks": 0,
            },
            {
                "mission_id": 4,
                "repo": "mission-4",
                "landed": 0,
                "first_pass_bps": null,
                "gate_wait_p50": null,
                "active_tasks": 1,
            },
            {
                "mission_id": 5,
                "repo": "mission-5",
                "landed": 0,
                "first_pass_bps": null,
                "gate_wait_p50": null,
                "active_tasks": 0,
            },
        ])
    );
    let basename = crate::grading::evaluator_report::repo_basename;
    assert_eq!(
        basename("https://github.com/thinkseek/spawn.git").as_deref(),
        Some("spawn.git")
    );
    assert_eq!(
        basename("git@github.com:thinkseek/game-10001.git").as_deref(),
        Some("game-10001.git")
    );
    assert_eq!(
        basename("/foo/bar/spawn.git/").as_deref(),
        Some("spawn.git")
    );
    assert_eq!(basename("/foo/.."), None);
    assert_eq!(basename("   "), None);
}

#[test]
fn missions_from_board_parses_defensively() {
    let board = json!({
        "missions": [
            {"id": 1, "sources": ["/srv/spawn.git", 42, null]},
            {"id": 2, "sources": "not-an-array"},
            {"sources": ["/srv/ignored.git"]},
            "malformed"
        ]
    });
    assert_eq!(
        missions_from_board(&board),
        vec![
            MissionSummaryMeta {
                mission_id: 1,
                sources: vec!["/srv/spawn.git".into()],
            },
            MissionSummaryMeta {
                mission_id: 2,
                sources: vec![],
            },
        ]
    );
    assert!(missions_from_board(&json!({})).is_empty());
    assert!(missions_from_board(&json!({"missions": "bad"})).is_empty());
}

#[test]
fn live_candidate_context_shared_across_routing_and_evaluation_matches_legacy() {
    use spawn_core::grading::TaskDifficulty;
    use spawn_core::grading::resource_router::{
        ResourceRoutingRequest, RoutingPolicy, select_resource,
    };

    use crate::grading::evaluator_report::{
        api_evaluation_live_with_prepared, api_evaluation_live_with_telemetry,
    };
    use crate::grading::resource_routing::{
        LiveCandidateContext, api_resource_routing, build_live_candidates,
    };

    let now = 40 * DAY_MS;
    let since = 30 * DAY_MS;
    let catalog = vec![
        preset("p-l1", "model-l1", SkillGrade::L1, since),
        preset("p-l2", "model-l2", SkillGrade::L2, since),
        preset("p-l3", "model-l3", SkillGrade::L3, since),
    ];
    let nodes = Vec::new();
    let mut episodes = Vec::new();
    for i in 0..30i64 {
        let diff = ["l1", "l2", "l3"][usize::try_from(i % 3).unwrap()];
        let outcome = if i % 5 == 0 { "over_budget" } else { "landed" };
        episodes.push(ep(
            i + 1,
            &format!("p-{diff}"),
            diff,
            since + 1_000_000 + i * 600_000,
            since + 1_060_000 + i * 600_000,
            u32::from(i % 4 == 0),
            outcome,
        ));
    }
    let prices = Prices::built_in();
    let ctx = LiveCandidateContext::new(&catalog, &nodes, &episodes, now);

    for difficulty in TaskDifficulty::ALL {
        assert_eq!(
            ctx.candidates_for(&catalog, &nodes, &prices, difficulty, now),
            build_live_candidates(&catalog, &nodes, &episodes, &prices, difficulty, now).0,
            "shared context candidates for {difficulty:?}"
        );
    }

    let routing = api_resource_routing(&catalog, &nodes, &episodes, &prices, now, &ctx);
    for difficulty in TaskDifficulty::ALL {
        let (legacy_cands, legacy_pools) =
            build_live_candidates(&catalog, &nodes, &episodes, &prices, difficulty, now);
        for &policy in &RoutingPolicy::ALL {
            let req = ResourceRoutingRequest {
                difficulty,
                policy,
                ..ResourceRoutingRequest::default()
            };
            assert_eq!(
                routing["decisions"][difficulty.as_str()][policy.as_str()],
                json!(select_resource(&req, &legacy_cands, &legacy_pools, now)),
            );
        }
    }

    let friction = SystemFrictionView::default();
    let activity = Vec::new();
    let eval_ctx = LiveEvalContext {
        friction: &friction,
        activity: &activity,
        now_ms: now,
        classifier_status: None,
        reprobe_interval_secs: None,
    };
    let telemetry = EvaluationTelemetry::default();
    let legacy_eval = api_evaluation_live_with_telemetry(
        &catalog, &nodes, &episodes, &prices, &eval_ctx, &telemetry,
    );
    let shared_eval = api_evaluation_live_with_prepared(
        &catalog,
        &nodes,
        &episodes,
        &prices,
        &eval_ctx,
        &telemetry,
        Some(&ctx),
    );
    assert_eq!(shared_eval, legacy_eval);
    assert_eq!(routing["decisions"]["l1"]["auto"]["policy"], json!("auto"));
}
