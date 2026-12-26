//! Objective RSI regression gate (`spawn grade eval-router`): adversarial two-axis
//! classifier checks plus empirical-only matched-subset replay deltas.

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::grading::resource_replay::{SanitizedReplayRecord, evaluate_replay};
use spawn_core::grading::resource_router::RoutingPolicy;
use spawn_core::grading::{TaskDifficulty, TaskUrgency};

use super::resource_routing::{build_sanitized_replay, load_live_routing_inputs};
use super::semantic_classifier::{ClassifierSource, classify_task_axes};
use crate::{Flags, open_store};

const DEFAULT_CASES: &str = "evals/routing/adversarial_60.json";
const EMP_PROMOTE_MIN: u64 = 5;

#[derive(Deserialize)]
struct EvalCase {
    id: String,
    prompt: String,
    difficulty: TaskDifficulty,
    urgency: TaskUrgency,
    #[serde(default)]
    trap_type: String,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {path}: {e}"))
}

pub(crate) fn eval_router_command(rest: &[String]) -> Result<(), String> {
    let sw = &["json", "llm-classify", "enforce", "skip-replay"];
    let flags = Flags::parse_with_switches(rest, sw)?;
    super::only(&flags, &["cases", "replay-input", "policy"])?;
    let policy = flags.get("policy").map_or(Ok(RoutingPolicy::Auto), |r| {
        RoutingPolicy::parse(&r).ok_or_else(|| format!("unknown --policy {r}"))
    })?;
    let cases_path = flags.get("cases").unwrap_or_else(|| DEFAULT_CASES.into());
    let cases: Vec<EvalCase> = read_json(&cases_path)?;
    let force_llm = flags.switch("llm-classify");
    let cls = eval_classifier(&cases, force_llm);
    let recs: Option<Vec<SanitizedReplayRecord>> = if flags.switch("skip-replay") {
        None
    } else if let Some(p) = flags.get("replay-input") {
        Some(read_json(&p)?)
    } else {
        open_store()
            .ok()
            .and_then(|s| load_live_routing_inputs(&s, true).ok())
            .map(|l| build_sanitized_replay(&l.catalog, &l.nodes, &l.episodes, &l.prices))
    };
    let report = build_gate_report(&cls, recs.as_deref(), policy, force_llm);
    if flags.switch("json") {
        super::print(&report);
    } else {
        println!(
            "eval-router verdict={} | diff={}bps urg={}bps joint={}bps l3->l1={}",
            report["verdict"],
            cls["difficulty_acc_bps"],
            cls["urgency_acc_bps"],
            cls["joint_acc_bps"],
            cls["fatal_l3_to_l1_misses"]
        );
    }
    if flags.switch("enforce") && report["verdict"] == "reject_regression" {
        return Err(format!(
            "eval-router rejected regression: {}",
            report["reason"].as_str().unwrap_or("failed")
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn eval_classifier_json(cases_json: &str, force_llm: bool) -> Result<Value, String> {
    Ok(eval_classifier(
        &serde_json::from_str::<Vec<EvalCase>>(cases_json).map_err(|e| e.to_string())?,
        force_llm,
    ))
}

fn eval_classifier(cases: &[EvalCase], force_llm: bool) -> Value {
    let (mut d_ok, mut u_ok, mut j_ok, mut fatal) = (0u64, 0u64, 0u64, 0u64);
    let (mut method, mut miss) = ("rule-two-axis", Vec::new());
    for c in cases {
        let out = classify_task_axes(&c.prompt, force_llm);
        if matches!(out.source, ClassifierSource::LlmTwoAxis { .. }) {
            method = "llm-two-axis";
        }
        let (dm, um) = (out.difficulty == c.difficulty, out.urgency == c.urgency);
        d_ok += u64::from(dm);
        u_ok += u64::from(um);
        j_ok += u64::from(dm && um);
        if c.difficulty == TaskDifficulty::L3 && out.difficulty == TaskDifficulty::L1 {
            fatal += 1;
        }
        if (!dm || !um) && miss.len() < 10 {
            miss.push(json!({"id":c.id,"expected":[c.difficulty,c.urgency],"got":[out.difficulty,out.urgency],"trap_type":c.trap_type}));
        }
    }
    let n = (cases.len() as u64).max(1);
    json!({"total":cases.len(),"method":method,"difficulty_acc_bps":d_ok*10_000/n,"urgency_acc_bps":u_ok*10_000/n,"joint_acc_bps":j_ok*10_000/n,"fatal_l3_to_l1_misses":fatal,"mismatches":miss})
}

pub(super) fn build_gate_report(
    cls: &Value,
    records: Option<&[SanitizedReplayRecord]>,
    policy: RoutingPolicy,
    force_llm: bool,
) -> Value {
    let (df, uf) = if force_llm {
        (8_500, 9_000)
    } else {
        (4_500, 8_000)
    };
    let u = |k: &str| cls[k].as_u64().unwrap_or(0);
    let cls_ok = u("fatal_l3_to_l1_misses") == 0
        && u("difficulty_acc_bps") >= df
        && u("urgency_acc_bps") >= uf;
    let Some(recs) = records else {
        let (v, r) = if cls_ok {
            ("promote", "classifier passed")
        } else {
            (
                "reject_regression",
                "classifier below floor or fatal l3->l1 miss",
            )
        };
        return json!({"verdict":v,"reason":r,"classifier_gate":cls,"replay_gate":{"status":"skipped_no_store"}});
    };
    let cf = evaluate_replay(recs, policy).counterfactual_estimates;
    let base = cf.baseline_on_empirical_switched_observed;
    let cp_d = cf
        .empirical_switched_first_pass_bps
        .zip(base.and_then(|m| m.first_pass_bps))
        .map(|(a, b)| i64::from(a) - i64::from(b));
    let p90_d = cf
        .empirical_switched_delivery_quantiles
        .zip(base.and_then(|m| m.delivery_time_quantiles))
        .map(|(a, b)| {
            i64::try_from(a.p90_secs).unwrap_or(0) - i64::try_from(b.p90_secs).unwrap_or(0)
        });
    let reg = cp_d.is_some_and(|d| d < -200) || p90_d.is_some_and(|d| d > 30);
    let low = cf.empirical_switched_count < EMP_PROMOTE_MIN;
    let (v, r) = if !cls_ok {
        (
            "reject_regression",
            "classifier below floor or fatal l3->l1 miss",
        )
    } else if reg {
        ("reject_regression", "empirical switched subset regressed")
    } else if low {
        (
            "hold_insufficient_empirical",
            "insufficient empirical switched samples",
        )
    } else {
        ("promote", "empirical net gain verified")
    };
    json!({"verdict":v,"reason":r,"classifier_gate":cls,"replay_gate":{"status":"evaluated","policy":policy,"empirical_switched_count":cf.empirical_switched_count,"prior_quarantined_count":cf.prior_backed_switched_count,"empirical_clean_pass_delta_bps":cp_d,"empirical_p90_delta_secs":p90_d,"regressed":reg}})
}
