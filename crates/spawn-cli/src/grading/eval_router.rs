//! Objective RSI regression gate (`spawn grade eval-router`): adversarial two-axis
//! classifier checks plus empirical-only matched-subset replay deltas.

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::grading::resource_replay::{SanitizedReplayRecord, evaluate_replay};
use spawn_core::grading::resource_router::RoutingPolicy;
use spawn_core::grading::{TaskDifficulty, TaskUrgency};

use super::resource_routing::{build_sanitized_replay, load_live_routing_inputs};
use super::semantic_classifier::{
    AxisClassification, ClassifierSource, classify_cascade, classify_rules_only, classify_task_axes,
};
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
    #[serde(default)]
    metamorphic_variant: Option<String>,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {path}: {e}"))
}

pub(super) fn load_replay_records<F>(
    skip_replay: bool,
    replay_input: Option<&str>,
    load_live: F,
) -> Result<Option<Vec<SanitizedReplayRecord>>, String>
where
    F: FnOnce() -> Result<Vec<SanitizedReplayRecord>, String>,
{
    if skip_replay && replay_input.is_some() {
        return Err("cannot combine --skip-replay and --replay-input".into());
    }
    if skip_replay {
        return Ok(None);
    }
    match replay_input {
        Some(path) => read_json(path).map(Some),
        None => load_live().map(Some),
    }
}

pub(crate) fn eval_router_command(rest: &[String]) -> Result<(), String> {
    let sw = &["json", "llm-classify", "cascade", "enforce", "skip-replay"];
    let flags = Flags::parse_with_switches(rest, sw)?;
    super::only(&flags, &["cases", "replay-input", "policy"])?;
    if flags.switch("llm-classify") && flags.switch("cascade") {
        return Err("cannot combine --llm-classify and --cascade".into());
    }
    let policy = flags.get("policy").map_or(Ok(RoutingPolicy::Auto), |r| {
        RoutingPolicy::parse(&r).ok_or_else(|| format!("unknown --policy {r}"))
    })?;
    let cases_path = flags.get("cases").unwrap_or_else(|| DEFAULT_CASES.into());
    let cases: Vec<EvalCase> = read_json(&cases_path)?;
    let recs = load_replay_records(
        flags.switch("skip-replay"),
        flags.get("replay-input").as_deref(),
        || {
            let store = open_store().map_err(|e| {
                format!(
                    "eval-router: live store unavailable ({e}); pass --replay-input <json> or --skip-replay"
                )
            })?;
            let live = load_live_routing_inputs(&store, true)
                .map_err(|e| format!("eval-router: failed to load live routing inputs ({e})"))?;
            Ok(build_sanitized_replay(
                &live.catalog,
                &live.nodes,
                &live.episodes,
                &live.prices,
            ))
        },
    )?;
    let mode = if flags.switch("cascade") {
        EvalMode::Cascade { force_llm: true }
    } else if flags.switch("llm-classify") {
        EvalMode::Llm {}
    } else {
        EvalMode::Rules {}
    };
    let cls = eval_classifier(&cases, mode);
    let report = build_gate_report(&cls, recs.as_deref(), policy);
    if flags.switch("json") {
        super::print(&report);
    } else {
        println!(
            "eval-router verdict={} | method={} diff={}bps urg={}bps joint={}bps l3->l1={}",
            report["verdict"].as_str().unwrap_or("unknown"),
            cls["method"].as_str().unwrap_or("unknown"),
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

#[derive(Clone, Copy)]
enum EvalMode {
    Rules {},
    Llm {},
    Cascade { force_llm: bool },
}

#[cfg(test)]
pub(super) fn eval_classifier_json(cases_json: &str, force_llm: bool) -> Result<Value, String> {
    let mode = if force_llm {
        EvalMode::Llm {}
    } else {
        EvalMode::Rules {}
    };
    Ok(eval_classifier(
        &serde_json::from_str::<Vec<EvalCase>>(cases_json).map_err(|e| e.to_string())?,
        mode,
    ))
}

fn eval_classifier(cases: &[EvalCase], mode: EvalMode) -> Value {
    let classify_one = |prompt: &str| match mode {
        EvalMode::Rules {} => classify_rules_only(prompt),
        EvalMode::Llm {} => classify_task_axes(prompt, true),
        EvalMode::Cascade { force_llm } => classify_cascade(prompt, force_llm),
    };
    let eval_one = |c: &EvalCase| -> (AxisClassification, Option<AxisClassification>) {
        let out = classify_one(&c.prompt);
        let m_out = c.metamorphic_variant.as_deref().map(classify_one);
        (out, m_out)
    };
    let evaluated: Vec<(AxisClassification, Option<AxisClassification>)> =
        if matches!(mode, EvalMode::Rules {}) || cases.len() <= 1 {
            cases.iter().map(eval_one).collect()
        } else {
            let mut acc = Vec::with_capacity(cases.len());
            for chunk in cases.chunks(6) {
                let batch: Vec<_> = std::thread::scope(|s| {
                    let hs: Vec<_> = chunk.iter().map(|c| s.spawn(|| eval_one(c))).collect();
                    hs.into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| (classify_rules_only(""), None)))
                        .collect()
                });
                acc.extend(batch);
            }
            acc
        };
    let (mut d_ok, mut u_ok, mut j_ok, mut fatal) = (0u64, 0u64, 0u64, 0u64);
    let (mut llm_cases, mut fast_cases, mut rule_cases, mut miss) = (0u64, 0u64, 0u64, Vec::new());
    let mut meta_checks = Vec::new();
    for (c, (out, m_out)) in cases.iter().zip(evaluated) {
        match out.source {
            ClassifierSource::LlmTwoAxis { .. } => llm_cases += 1,
            ClassifierSource::CompiledFastPath {} => fast_cases += 1,
            ClassifierSource::RuleTwoAxis {} => rule_cases += 1,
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
        if let Some(m_out) = m_out {
            meta_checks.push(spawn_core::evolve::MetamorphicCheck {
                base_id: c.id.clone(),
                variant_id: format!("{}m", c.id),
                base_out: format!("{}|{}", out.difficulty, out.urgency),
                variant_out: format!("{}|{}", m_out.difficulty, m_out.urgency),
            });
        }
    }
    let method = match (mode, llm_cases, fast_cases, rule_cases) {
        (EvalMode::Cascade { .. }, l, f, _) if l > 0 && f > 0 => "cascade-compiled-llm",
        (EvalMode::Cascade { .. }, 0, f, r) if f > 0 && r > 0 => "cascade-fast-path-rules",
        (_, l, _, _) if l > 0 => "llm-two-axis",
        (_, _, f, _) if f > 0 => "compiled-fast-path",
        _ => "rule-two-axis",
    };
    let n = (cases.len() as u64).max(1);
    let meta = spawn_core::evolve::score_metamorphic_invariance(&meta_checks);
    json!({"total":cases.len(),"method":method,"requested_llm":matches!(mode, EvalMode::Llm {}),"llm_cases":llm_cases,"fast_path_cases":fast_cases,"rule_fallback_cases":rule_cases,"llm_saved_bps":fast_cases*10_000/n,"difficulty_acc_bps":d_ok*10_000/n,"urgency_acc_bps":u_ok*10_000/n,"joint_acc_bps":j_ok*10_000/n,"fatal_l3_to_l1_misses":fatal,"metamorphic_pairs":meta.total_pairs,"metamorphic_stability_pct":meta.stability_pct,"metamorphic_flips":meta.flipped_ids,"mismatches":miss})
}

pub(super) fn build_gate_report(
    cls: &Value,
    records: Option<&[SanitizedReplayRecord]>,
    policy: RoutingPolicy,
) -> Value {
    let u = |k: &str| cls[k].as_u64().unwrap_or(0);
    let req_llm = cls["requested_llm"].as_bool().unwrap_or(false);
    let llm_missing = req_llm && u("llm_cases") == 0;
    let (df, uf) = (8_500, 9_000);
    let cls_ok = !llm_missing
        && u("fatal_l3_to_l1_misses") == 0
        && u("difficulty_acc_bps") >= df
        && u("urgency_acc_bps") >= uf;
    let cls_fail = if llm_missing {
        "llm-classify requested but 0 cases used llm-two-axis"
    } else {
        "classifier below floor or fatal l3->l1 miss"
    };
    let Some(recs) = records else {
        let (v, r) = if cls_ok {
            ("promote", "classifier passed")
        } else {
            ("reject_regression", cls_fail)
        };
        return json!({"verdict":v,"reason":r,"difficulty_floor_bps":df,"urgency_floor_bps":uf,"classifier_gate":cls,"replay_gate":{"status":"skipped_by_flag"}});
    };
    let cf = evaluate_replay(recs, policy).counterfactual_estimates;
    let base = cf.baseline_on_empirical_switched_observed;
    let base_judged = base.map_or(0, |m| m.judged_count);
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
    let low = cf.empirical_switched_count < EMP_PROMOTE_MIN
        || base_judged < EMP_PROMOTE_MIN
        || cp_d.is_none();
    let (v, r) = if !cls_ok {
        ("reject_regression", cls_fail)
    } else if low {
        (
            "hold_insufficient_empirical",
            "insufficient judged empirical switched samples",
        )
    } else if reg {
        ("reject_regression", "empirical switched subset regressed")
    } else {
        ("promote", "empirical net gain verified")
    };
    json!({"verdict":v,"reason":r,"difficulty_floor_bps":df,"urgency_floor_bps":uf,"classifier_gate":cls,"replay_gate":{"status":"evaluated","policy":policy,"empirical_switched_count":cf.empirical_switched_count,"baseline_judged_count":base_judged,"prior_quarantined_count":cf.prior_backed_switched_count,"empirical_clean_pass_delta_bps":cp_d,"empirical_p90_delta_secs":p90_d,"regressed":reg}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm_prompt(raw: &str) -> String {
        raw.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }

    #[test]
    fn compiled_rule_classifier_passes_dev_and_non_leaking_holdout_within_budget() {
        let dev_raw = include_str!("../../../../evals/routing/adversarial_60.json");
        let holdout_raw = include_str!("../../../../evals/routing/holdout_60.json");
        let dev: Vec<EvalCase> = serde_json::from_str(dev_raw).unwrap();
        let holdout: Vec<EvalCase> = serde_json::from_str(holdout_raw).unwrap();
        assert_eq!(dev.len(), 60);
        assert_eq!(holdout.len(), 60);
        let dev_keys: Vec<(String, String)> = dev
            .iter()
            .map(|c| (c.id.clone(), norm_prompt(&c.prompt)))
            .collect();
        for c in &holdout {
            let p = norm_prompt(&c.prompt);
            assert!(
                !dev_keys.iter().any(|(id, dp)| id == &c.id || dp == &p),
                "leak detected between adversarial_60 and holdout_60 on {}",
                c.id
            );
        }
        let start = std::time::Instant::now();
        let dev_cls = eval_classifier(&dev, EvalMode::Rules {});
        let holdout_cls = eval_classifier(&holdout, EvalMode::Rules {});
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "120 compiled classifications exceeded 200ms: {:?}",
            start.elapsed()
        );
        for (label, cls) in [("dev", &dev_cls), ("holdout", &holdout_cls)] {
            assert_eq!(cls["fatal_l3_to_l1_misses"], 0, "{label}: {cls}");
            assert!(
                cls["difficulty_acc_bps"].as_u64().unwrap() >= 8_500,
                "{label}: {cls}"
            );
            assert!(
                cls["urgency_acc_bps"].as_u64().unwrap() >= 9_000,
                "{label}: {cls}"
            );
            assert_eq!(
                build_gate_report(cls, None, RoutingPolicy::Auto)["verdict"],
                "promote",
                "{label}: {cls}"
            );
        }
    }

    #[test]
    fn compiled_rule_classifier_passes_cross_family_adversarial_and_metamorphic_vault() {
        let dev: Vec<EvalCase> = serde_json::from_str(include_str!(
            "../../../../evals/routing/adversarial_60.json"
        ))
        .unwrap();
        let holdout: Vec<EvalCase> =
            serde_json::from_str(include_str!("../../../../evals/routing/holdout_60.json"))
                .unwrap();
        let vault: Vec<EvalCase> = serde_json::from_str(include_str!(
            "../../../../evals/routing/adversarial_vault.json"
        ))
        .unwrap();
        assert!(vault.len() >= 15);
        let prior: std::collections::BTreeSet<String> = dev
            .iter()
            .chain(&holdout)
            .map(|c| norm_prompt(&c.prompt))
            .collect();
        for c in &vault {
            assert!(
                !prior.contains(&norm_prompt(&c.prompt)),
                "vault prompt leaked from dev/holdout: {}",
                c.id
            );
        }
        let meta_cases: Vec<EvalCase> = vault
            .iter()
            .filter_map(|c| {
                c.metamorphic_variant.as_ref().map(|mv| EvalCase {
                    id: format!("{}m", c.id),
                    prompt: mv.clone(),
                    difficulty: c.difficulty,
                    urgency: c.urgency,
                    trap_type: c.trap_type.clone(),
                    metamorphic_variant: None,
                })
            })
            .collect();
        assert!(meta_cases.len() >= 10);
        let v_cls = eval_classifier(&vault, EvalMode::Rules {});
        let m_cls = eval_classifier(&meta_cases, EvalMode::Rules {});
        for (label, cls) in [("adversarial_vault", &v_cls), ("metamorphic_vault", &m_cls)] {
            assert_eq!(cls["fatal_l3_to_l1_misses"], 0, "{label}: {cls}");
            assert!(
                cls["difficulty_acc_bps"].as_u64().unwrap() >= 8_500,
                "{label}: {cls}"
            );
            assert!(
                cls["urgency_acc_bps"].as_u64().unwrap() >= 9_000,
                "{label}: {cls}"
            );
            assert_eq!(
                build_gate_report(cls, None, RoutingPolicy::Auto)["verdict"],
                "promote",
                "{label}: {cls}"
            );
        }
        let checks: Vec<spawn_core::evolve::MetamorphicCheck> = vault
            .iter()
            .filter_map(|c| {
                let mv = c.metamorphic_variant.as_ref()?;
                let a = classify_task_axes(&c.prompt, false);
                let b = classify_task_axes(mv, false);
                Some(spawn_core::evolve::MetamorphicCheck {
                    base_id: c.id.clone(),
                    variant_id: format!("{}m", c.id),
                    base_out: format!("{}|{}", a.difficulty, a.urgency),
                    variant_out: format!("{}|{}", b.difficulty, b.urgency),
                })
            })
            .collect();
        let meta_rep = spawn_core::evolve::score_metamorphic_invariance(&checks);
        assert!(
            meta_rep.stability_pct >= 90.0,
            "metamorphic stability too low: {meta_rep:?}"
        );
    }

    #[test]
    fn cascade_eval_uses_compiled_fast_path_for_clear_briefs_and_escalates_ambiguous() {
        let cases = vec![
            EvalCase {
                id: "clear_l1".into(),
                prompt: "Fix typo in README badge link".into(),
                difficulty: TaskDifficulty::L1,
                urgency: TaskUrgency::Interactive,
                trap_type: String::new(),
                metamorphic_variant: None,
            },
            EvalCase {
                id: "clear_l3".into(),
                prompt: "Audit sandbox escape and privilege escalation in worker".into(),
                difficulty: TaskDifficulty::L3,
                urgency: TaskUrgency::Interactive,
                trap_type: String::new(),
                metamorphic_variant: None,
            },
            EvalCase {
                id: "uncertain_zero_signal".into(),
                prompt: "Handle quarterly ledger reconciliation edge behavior".into(),
                difficulty: TaskDifficulty::L2,
                urgency: TaskUrgency::Interactive,
                trap_type: String::new(),
                metamorphic_variant: None,
            },
        ];
        // Run offline (force_llm=false): clear briefs hit CompiledFastPath, ambiguous falls back.
        let rep = eval_classifier(&cases, EvalMode::Cascade { force_llm: false });
        assert_eq!(rep["method"], "cascade-fast-path-rules", "{rep}");
        assert_eq!(rep["fast_path_cases"], 2, "{rep}");
        assert_eq!(rep["rule_fallback_cases"], 1, "{rep}");
        assert_eq!(rep["llm_cases"], 0, "{rep}");
        assert_eq!(rep["llm_saved_bps"], 6_666, "{rep}");
        assert_eq!(rep["fatal_l3_to_l1_misses"], 0, "{rep}");
    }
}
