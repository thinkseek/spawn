//! `spawn grade`: grading catalog, onboarding exams, calibration, and upkeep.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::grading::{
    CalibrationDecision, DifficultyClassification, ExamCaseResult, FRICTION_TOP_N, FrictionSummary,
    GradedPreset, PresetActivity, PresetState, Pv5SampleSummary, RoutingDecision, SkillGrade,
    TaskDifficulty, calibrate_preset, catalog_covers, evaluate_onboarding, evaluate_pv5_window,
    is_preset_id, is_quality_rejection, registered_profile, reprobe_plan, tier_role,
    topdown_default_stack,
};
use spawn_core::model_policy::ModelPolicy;
use spawn_postgres::{ModelPrice, PostgresStore};

use crate::model_prices::{Prices, declaration};
use crate::{Flags, open_store};

#[cfg(test)]
#[path = "grading/canary_routing_tests.rs"]
mod canary_routing_tests;
#[cfg(test)]
#[path = "grading/model_policy_tests.rs"]
mod model_policy_tests;
#[rustfmt::skip]
pub mod canary_routing_verified;
pub(crate) mod drift_matrix;
pub(crate) mod eval_router;
pub(crate) mod evaluator_report;
#[cfg(test)]
mod observability_tests;
pub(crate) mod pillars;
pub(crate) mod resource_routing;
pub(crate) mod semantic_classifier;
pub(crate) mod telemetry;
#[rustfmt::skip]
pub mod three_pillar_score_verified;

pub(crate) const USAGE: &str = "usage:
  spawn grade register <preset_id> --engine-label <label> --model-label <label> --cost-rank <n>
                       [--model-profile default|cheap] [--execution-profile <name>]
                       [--price <input,output,cache_write,cache_read> | --price-like <model> | --price-free]
      (a new graded preset, unexamined: never routed until onboarded. preset_id:
       [a-z0-9][a-z0-9_-]{0,63}; cost rank: 0 to 1000000, lower is cheaper; model profile:
       the --model switch its worker runs on, default unless named, and in phase 1 the only
       part of a preset a worker runs on: the two labels are for people. Execution profile:
       any name of a preset id's shape (opus-max, local-qwen, ...), the named profile the
       preset stands for, run on its model profile; carried by routing, task.assigned,
       task.rerouted, spawn grade list and /api/grading. default or cheap is that model
       profile itself)
  spawn grade list [--json]
  spawn grade exam --workspaces <dir> [--suite <dir>]
      (runs every case of the offline onboarding suite (default evals/onboarding, relative
       to the working directory) against <dir>/<case_id>, the preset's work on each case,
       each check at most 30 s, and prints the results as JSON for onboard; opens no store.
       A check that exits 2, dies by a signal or runs past 30 s is a harness fault: the
       exam stops and prints nothing to onboard with)
  spawn grade onboard <preset_id> --results <json file>
      (grades the preset on its exam results: the highest grade all of whose cases, and of
       every grade below it, passed. Without l1 it is disabled. A preset a person or
       calibration disabled is enabled first)
  spawn grade lock-grade <preset_id> --grade l1|l2|l3
  spawn grade unlock-grade <preset_id>
      (a locked grade is the one routing reads, and calibration leaves the preset alone;
       unlocking the only grade of a routed preset leaves it unexamined)
  spawn grade enable <preset_id>
  spawn grade disable <preset_id>
  spawn grade set-urgency <preset_id> --urgency any|async-only
      (restricts a preset to async-only tasks or allows any urgency; emits preset.urgency_changed)
  spawn grade calibrate [--apply] [--json]
      (each routed preset's newest 10 closed tasks first assigned to it at its calibrated
       grade, since its window started: demoted below 60% first pass (from 5 tasks;
       disabled at l1), restored one grade toward its onboarded grade from 90% (from 8
       tasks). Only a quality rejection fails a task: a cancel without one, a merge
       conflict or an incompatible head does not. Without --apply it records nothing)
  spawn grade upkeep [--apply] [--json]
      (what the fleet loop runs every SPAWN_GRADING_UPKEEP_SECS (default 21600, 0: never):
       calibrate (--apply records its decisions, as calibrate --apply), then list the presets
       due an anti-starvation re-probe: routable, not locked, and without a task first
       assigned to them at their calibrated grade for SPAWN_GRADING_REPROBE_SECS (default 0:
       off, opt-in; set whole seconds to enable), counted from their window's start. When
       enabled, the next unflagged assignment at that grade goes to such a preset (reprobe),
       at most one per preset per interval)
  spawn grade init-topdown [--with-l1] [--l1-model <label>] [--json]
      (idempotently seeds the top-down 3-tier default catalog: locked l3 top-decision preset
       topdown-l3-neon on agy / gemini-pro-orchestrator-neon, and locked l2 mainline preset
       topdown-l2-neon on agy / gemini-pro-orchestrator-neon; --with-l1 also seeds and
       onboards l1 mechanical-offload preset topdown-l1-mechanical on
       passthrough/deepseek-v4-1-flash-261214 or
       --l1-model, leaving existing presets untouched)
  spawn grade status [--json]
      (read-only catalog and PV5 28-day calibration window readiness status: presets with
       routing_grade, profile, driver, tier_role and reprobe_due, profiles, and
       calibration_window with samples_collected, window_days_elapsed, min_window_days (28),
       min_samples, ready_to_calibrate and per-tier sample counts l1/l2/l3)
  spawn grade route [--input <snapshot.json>] [--policy auto|subscription-first|quality-first|speed-first]
                    [--difficulty l1|l2|l3 | --brief <text>] [--urgency interactive|async] [--rework <n>]
                    [--lock-preset <id> | --lock-model <label> | --lock-engine <name> | --lock-node <name>]
                    [--budget-usd <usd>] [--subscription-only] [--data-scope public|internal|confidential|local_only]
                    [--require-cap <tags>] [--min-context <tokens>] [--min-mem-mb <mb>]
                    [--max-queue-secs <s>] [--require-free-slot] [--quota-ttl-secs <s>] [--require-fresh-quota] [--json]
      (deterministic execution resource selection over catalog, nodes, cooldowns, and peer evidence,
       with selected rationale, ranked alternatives, and hard-filter rejection reasons)
  spawn grade replay [--policy auto|subscription-first|quality-first|speed-first] [--input <sanitized.json>] [--json]
      (compare resource routing against baseline over sanitized historical episodes, reporting
       first-pass rate, delivery time quantiles, incremental spend, sample coverage, and isolated
       counterfactual estimates)
  spawn grade diagnose [--json]
      (semantic Model x Harness leaderboard, 4-bucket loss attribution, 6-cell scenario matrix,
       0-100 system score, and machine-readable RSI upgrade diagnostics)
  spawn grade eval-router [--cases <json>] [--replay-input <json>] [--policy auto|subscription-first|quality-first|speed-first] [--llm-classify|--cascade] [--skip-replay] [--enforce] [--json]
      (objective RSI regression gate: adversarial two-axis classifier accuracy + empirical-only matched replay delta)";

/// The one in-process episode replay behind `/api/grading`, `/api/episodes` and routing.
pub(crate) static GRADING_REPLAY_CACHE: spawn_postgres::MemoryReplayCache =
    spawn_postgres::MemoryReplayCache::new();

const SUITE: &str = "evals/onboarding";
const CASE_TIMEOUT: Duration = Duration::from_secs(30);

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn check_model_label(flag: &str, label: &str) -> Result<(), String> {
    if !spawn_core::command::is_model_label(label) {
        return Err(format!(
            "{flag} {label:?} is not a model label: 1 to 128 letters, digits, '.', '-', '_', ':' or '/', not starting with '-'"
        ));
    }
    Ok(())
}

pub(crate) fn command_with_proof(
    rest: &[String],
    proof_chain_provider: Option<telemetry::ProofChainProvider>,
) -> Result<i32, String> {
    let Some((verb, rest)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "list" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            only(&flags, &[])?;
            let catalog = open_store()?.grading_catalog().map_err(err_str)?;
            if flags.switch("json") {
                print(&json!(catalog));
            } else {
                println!("{}", table(&catalog));
            }
        }
        "calibrate" | "upkeep" => {
            let flags = Flags::parse_with_switches(rest, &["json", "apply"])?;
            only(&flags, &[])?;
            let store = open_store()?;
            let apply = flags.switch("apply");
            if verb == "calibrate" {
                let decided = calibrate(&store, apply)?;
                if flags.switch("json") {
                    print(&decided);
                } else {
                    for l in decided.as_array().into_iter().flatten() {
                        println!("{}", calibration_line(l));
                    }
                }
            } else {
                let report = upkeep(&store, apply, now_ms(), reprobe_interval_ms())?;
                if flags.switch("json") {
                    print(&report);
                } else {
                    for l in report["calibration"].as_array().into_iter().flatten() {
                        println!("{}", calibration_line(l));
                    }
                    println!(
                        "{}",
                        upkeep_line(&report)
                            .unwrap_or_else(|| "grading upkeep: nothing due".to_string())
                    );
                }
            }
            if apply {
                warn_if_default_uncovered(&store);
            }
        }
        "init-topdown" => {
            let flags = Flags::parse_with_switches(rest, &["with-l1", "json"])?;
            let (with_l1, l1_model) = validate_init_topdown_flags(rest)?;
            let answer = init_topdown(&open_store()?, with_l1, l1_model.as_deref())?;
            if flags.switch("json") {
                print(&answer);
            } else {
                println!("{}", init_topdown_summary(&answer));
            }
        }
        "status" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            only(&flags, &[])?;
            let report = status(&open_store()?, now_ms(), reprobe_interval_ms())?;
            if flags.switch("json") {
                print(&report);
            } else {
                println!("{}", status_text(&report));
            }
        }
        "route" => resource_routing::route_command(rest)?,
        "replay" => resource_routing::replay_command(rest)?,
        "diagnose" => evaluator_report::diagnose_command(rest, proof_chain_provider)?,
        "eval-router" => eval_router::eval_router_command(rest)?,
        "exam" => {
            let flags = Flags::parse(rest)?;
            only(&flags, &["workspaces", "suite"])?;
            let suite = PathBuf::from(flags.get("suite").unwrap_or_else(|| SUITE.to_string()));
            print(&exam(
                &suite,
                &PathBuf::from(flags.required("workspaces")?),
                CASE_TIMEOUT,
            )?);
        }
        verb @ ("register" | "onboard" | "lock-grade" | "unlock-grade" | "enable" | "disable"
        | "set-urgency") => {
            record_command(verb, rest)?;
        }
        other => return Err(format!("unknown grade command {other}\n{USAGE}")),
    }
    Ok(0)
}

fn record_command(verb: &str, rest: &[String]) -> Result<(), String> {
    let Some((preset_id, rest)) = rest.split_first() else {
        return Err(format!("spawn grade {verb} needs a preset id\n{USAGE}"));
    };
    if !is_preset_id(preset_id) {
        return Err(format!(
            "a preset id is [a-z0-9][a-z0-9_-]{{0,63}}, not '{preset_id}'"
        ));
    }
    let flags = if verb == "register" {
        Flags::parse_with_switches(rest, &["price-free"])?
    } else {
        Flags::parse(rest)?
    };
    let store = open_store()?;
    let mut record = if verb == "register" {
        registered(preset_id, &flags)?
    } else {
        let catalog = store.grading_catalog().map_err(err_str)?;
        let preset = catalog
            .iter()
            .find(|p| p.preset_id == *preset_id)
            .ok_or_else(|| format!("preset {preset_id} is not in the grading catalog"))?;
        if matches!(verb, "onboard" | "lock-grade" | "enable") {
            enforce_preset(preset, &active_model_policy())?;
        }
        match verb {
            "onboard" => {
                only(&flags, &["results"])?;
                let path = flags.required("results")?;
                let text =
                    std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
                onboarded(preset, &text)?
            }
            "lock-grade" => {
                only(&flags, &["grade"])?;
                let text = flags.required("grade")?;
                let grade = SkillGrade::parse(&text)
                    .ok_or_else(|| format!("--grade is l1, l2 or l3, not {text}"))?;
                grade_locked(preset, Some(grade))?
            }
            "unlock-grade" => {
                only(&flags, &[])?;
                grade_locked(preset, None)?
            }
            "set-urgency" => {
                only(&flags, &["urgency"])?;
                let text = flags.required("urgency")?;
                let async_only = parse_urgency_flag(&text)?;
                urgency_change(preset, async_only)?
            }
            _ => {
                only(&flags, &[])?;
                state_change(preset, verb == "enable")?
            }
        }
    };
    let event = if verb == "register" {
        store
            .cost_price(
                Prices::from_env()?.as_value(),
                &flags.required("model-label")?,
                &declaration(&flags)?,
                Some(&record),
            )
            .map_err(err_str)?
            .0
            .ok_or("missing registration event")?
    } else {
        store.grading_record(&record).map_err(err_str)?
    };
    if let Some(map) = record.as_object_mut() {
        map.insert("event".to_string(), json!(event));
    }
    print(&record);
    if matches!(verb, "disable" | "unlock-grade" | "onboard") {
        warn_if_default_uncovered(&store);
    }
    Ok(())
}

pub(crate) fn status(
    store: &PostgresStore,
    now_ms: i64,
    interval_ms: i64,
) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(err_str)?;
    let activity = store.grading_activity().map_err(err_str)?;
    let samples = store.grading_pv5_samples().map_err(err_str)?;
    let friction = system_friction_view_30d(store, &catalog, now_ms)?;
    Ok(api_catalog_with_friction_view(
        &catalog,
        &activity,
        &samples,
        &friction,
        now_ms,
        interval_ms,
    ))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FrictionRecency {
    pub(crate) incidents_24h: u64,
    pub(crate) incidents_7d: u64,
    pub(crate) affected_tasks_24h: u64,
    pub(crate) wasted_secs_24h: u64,
    pub(crate) last_incident_at_ms: Option<i64>,
    pub(crate) by_bucket: std::collections::BTreeMap<
        spawn_core::grading::FrictionBucket,
        (u64, Option<i64>, Option<String>),
    >,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SystemFrictionView {
    pub(crate) summary: FrictionSummary,
    pub(crate) since_ms: Option<i64>,
    pub(crate) recency: Option<FrictionRecency>,
}

impl SystemFrictionView {
    pub(crate) fn from_rows(
        rows: &[spawn_postgres::TaskFriction],
        judged: u64,
        since_ms: i64,
        now_ms: i64,
    ) -> Self {
        let summary = FrictionSummary::from_incidents(
            rows.iter().map(|r| (r.task_id, r.incident, r.judged)),
            judged,
            FRICTION_TOP_N,
        );
        let (cut_24h, cut_7d) = (
            now_ms.saturating_sub(drift_matrix::DAY_MS),
            now_ms.saturating_sub(7 * drift_matrix::DAY_MS),
        );
        let (mut rec, mut tasks_24h) = (
            FrictionRecency::default(),
            std::collections::BTreeSet::new(),
        );
        for r in rows {
            let (ts, d) = (r.recorded_at_ms, r.recorded_at_ms >= cut_24h);
            rec.last_incident_at_ms = Some(rec.last_incident_at_ms.map_or(ts, |c| c.max(ts)));
            if d {
                rec.incidents_24h += 1;
                tasks_24h.insert(r.task_id);
                rec.wasted_secs_24h = rec.wasted_secs_24h.saturating_add(r.incident.wasted_secs);
            }
            rec.incidents_7d += u64::from(ts >= cut_7d);
            let b = rec.by_bucket.entry(r.incident.bucket).or_default();
            b.0 += u64::from(d);
            if b.1.is_none_or(|c| ts >= c) {
                b.1 = Some(ts);
                let s = r.sample.as_deref().map(str::trim).filter(|s| !s.is_empty());
                if s.is_some() {
                    b.2 = s.map(str::to_string);
                }
            }
        }
        rec.affected_tasks_24h = tasks_24h.len() as u64;
        Self {
            summary,
            since_ms: Some(since_ms),
            recency: Some(rec),
        }
    }
}

pub(crate) fn reprobe_interval_secs_opt(ms: i64) -> Option<u64> {
    u64::try_from(ms / 1000)
        .ok()
        .filter(|&s| ms < i64::MAX && s > 0)
}

pub(crate) fn friction_since_ms(catalog: &[GradedPreset]) -> Option<i64> {
    catalog
        .iter()
        .filter(|p| p.is_routable())
        .map(|p| p.window_start_ms)
        .min()
}

/// Shared 30-day/preset-window floor for evaluator telemetry.
pub(crate) fn telemetry_floor_ms(catalog: &[GradedPreset], now_ms: i64) -> i64 {
    friction_since_ms(catalog)
        .unwrap_or(0)
        .max(now_ms.saturating_sub(30 * drift_matrix::DAY_MS))
}

pub(crate) fn system_friction_view_30d(
    store: &PostgresStore,
    catalog: &[GradedPreset],
    now_ms: i64,
) -> Result<SystemFrictionView, String> {
    match friction_since_ms(catalog) {
        Some(raw_since) => {
            let since = raw_since.max(now_ms.saturating_sub(30 * drift_matrix::DAY_MS));
            let rows = store.grading_frictions(since).map_err(err_str)?;
            let judged = store.grading_judged_tasks(since).map_err(err_str)?;
            Ok(SystemFrictionView::from_rows(&rows, judged, since, now_ms))
        }
        None => Ok(SystemFrictionView::default()),
    }
}

fn validate_init_topdown_flags(rest: &[String]) -> Result<(bool, Option<String>), String> {
    let flags = Flags::parse_with_switches(rest, &["with-l1", "json"])?;
    only(&flags, &["l1-model"])?;
    let (with_l1, l1_model) = (flags.switch("with-l1"), flags.get("l1-model"));
    if l1_model.is_some() && !with_l1 {
        return Err("--l1-model requires --with-l1".to_string());
    }
    if let Some(label) = l1_model.as_deref() {
        check_model_label("--l1-model", label)?;
    }
    Ok((with_l1, l1_model))
}

pub(crate) fn init_topdown(
    store: &PostgresStore,
    with_l1: bool,
    l1_model: Option<&str>,
) -> Result<Value, String> {
    if let Some(label) = l1_model {
        check_model_label("--l1-model", label)?;
    }
    let existing = store.grading_catalog().map_err(err_str)?;
    let specs = topdown_default_stack(with_l1, l1_model);
    let prices = Prices::from_env()?;
    let present = |id: &str| existing.iter().any(|p| p.preset_id == id);
    let lookup = |model: &str, rec: Option<&Value>| {
        store
            .cost_price(prices.as_value(), model, &ModelPrice::Lookup {}, rec)
            .map_err(err_str)
    };
    if let Some(l1) = specs
        .iter()
        .find(|s| s.preset_id == spawn_core::grading::TOPDOWN_L1_PRESET_ID)
        && !present(l1.preset_id)
    {
        lookup(&l1.model_label, None)?;
    }
    let (mut created, mut already_present) = (Vec::new(), Vec::new());
    let policy = active_model_policy();
    for spec in specs {
        if present(spec.preset_id) {
            already_present.push(json!({"preset_id": spec.preset_id, "tier": spec.tier.as_str()}));
            continue;
        }
        policy
            .check(spec.engine_label, Some(&spec.model_label))
            .into_result()?;
        let reg = json!({
            "type": "preset.registered", "preset_id": spec.preset_id,
            "engine_label": spec.engine_label, "model_label": spec.model_label,
            "model_profile": spec.model_profile, "cost_rank": spec.cost_rank,
            "execution_profile": spec.execution_profile,
        });
        lookup(&spec.model_label, Some(&reg))?;
        let find_preset = || -> Result<GradedPreset, String> {
            store
                .grading_catalog()
                .map_err(err_str)?
                .into_iter()
                .find(|p| p.preset_id == spec.preset_id)
                .ok_or_else(|| {
                    format!("preset {} missing right after registration", spec.preset_id)
                })
        };
        let p = find_preset()?;
        if spec.lock_initial_grade {
            store
                .grading_record(&grade_locked(&p, Some(spec.initial_grade))?)
                .map_err(err_str)?;
            store
                .grading_record(&state_change(&find_preset()?, true)?)
                .map_err(err_str)?;
        } else {
            let seed = json!({"suite": "topdown-seed", "cases": [{"case_id": "l1-seed", "grade": spec.initial_grade.as_str(), "passed": true}]}).to_string();
            store
                .grading_record(&onboarded(&p, &seed)?)
                .map_err(err_str)?;
        }
        created.push(json!({
            "preset_id": spec.preset_id, "tier": spec.tier.as_str(), "grade": spec.initial_grade,
            "locked": spec.lock_initial_grade, "engine_label": spec.engine_label,
            "model_label": spec.model_label, "model_profile": spec.model_profile,
            "execution_profile": spec.execution_profile,
        }));
    }
    Ok(json!({
        "stack": "top-down-3-tier", "with_l1": with_l1,
        "created": created, "already_present": already_present,
        "catalog": store.grading_catalog().map_err(err_str)?,
    }))
}

fn init_topdown_summary(answer: &Value) -> String {
    format!(
        "top-down catalog initialized (created {}, already present {}, with_l1={})",
        answer["created"].as_array().map_or(0, Vec::len),
        answer["already_present"].as_array().map_or(0, Vec::len),
        answer["with_l1"].as_bool().unwrap_or(false)
    )
}

fn print(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn only(flags: &Flags, allowed: &[&str]) -> Result<(), String> {
    match flags.names().find(|n| !allowed.contains(n)) {
        Some(other) => Err(format!("unknown flag --{other}\n{USAGE}")),
        None => Ok(()),
    }
}

fn warn_if_default_uncovered(store: &PostgresStore) {
    let default = TaskDifficulty::default();
    if let Ok(catalog) = store.grading_catalog()
        && !catalog.is_empty()
        && !catalog_covers(&catalog, default)
    {
        eprintln!(
            "spawn: agent grading: no routable preset is graded {} or above: unflagged task \
             assignments fall back to --model default (routing_fallback) until one is",
            default.required_grade()
        );
    }
}

pub(crate) fn active_model_policy() -> ModelPolicy {
    ModelPolicy::from_lookup(&crate::config::env_value)
}

pub(crate) fn enforce_preset(p: &GradedPreset, policy: &ModelPolicy) -> Result<(), String> {
    policy
        .check_preset(p)
        .into_result()
        .map_err(|r| format!("preset {} blocked by {r}", p.preset_id))
}

fn registered(preset_id: &str, flags: &Flags) -> Result<Value, String> {
    registered_with_policy(preset_id, flags, &active_model_policy())
}

fn registered_with_policy(
    preset_id: &str,
    flags: &Flags,
    policy: &ModelPolicy,
) -> Result<Value, String> {
    only(
        flags,
        &[
            "price",
            "price-like",
            "engine-label",
            "model-label",
            "cost-rank",
            "model-profile",
            "execution-profile",
        ],
    )?;
    let (engine_label, model_label) = (
        flags.required("engine-label")?,
        flags.required("model-label")?,
    );
    check_model_label("--model-label", &model_label)?;
    policy
        .check(&engine_label, Some(&model_label))
        .into_result()
        .map_err(|r| format!("preset {preset_id} blocked by {r}"))?;
    let rank_text = flags.required("cost-rank")?;
    let cost_rank: u32 = rank_text
        .parse()
        .ok()
        .filter(|&r| r <= 1_000_000)
        .ok_or_else(|| {
            format!("--cost-rank is a whole number from 0 to 1000000, not {rank_text}")
        })?;
    let (model_profile, execution_profile) = registered_profile(
        flags.get("model-profile").as_deref(),
        flags.get("execution-profile").as_deref(),
    )?;
    let mut record = json!({
        "type": "preset.registered", "preset_id": preset_id, "engine_label": engine_label,
        "model_label": model_label, "model_profile": model_profile, "cost_rank": cost_rank,
    });
    if let Some(profile) = execution_profile {
        record["execution_profile"] = json!(profile);
    }
    Ok(record)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Results {
    Suite {
        #[serde(default)]
        suite: Option<String>,
        cases: Vec<ExamCaseResult>,
    },
    Cases(Vec<ExamCaseResult>),
}

fn onboarded(preset: &GradedPreset, text: &str) -> Result<Value, String> {
    if preset.state == PresetState::Disabled
        && (preset.onboarded_grade.is_some()
            || preset.calibrated_grade.is_some()
            || preset.locked_grade.is_some())
    {
        return Err(format!(
            "preset {0} is disabled: enable it (spawn grade enable {0}) before onboarding it again",
            preset.preset_id
        ));
    }
    let (suite, cases) = match serde_json::from_str::<Results>(text) {
        Ok(Results::Suite { suite, cases }) => (suite, cases),
        Ok(Results::Cases(cases)) => (None, cases),
        Err(e) => {
            return Err(format!(
                "exam results are {{suite, cases: [{{case_id, grade, passed}}...]}} or that list: {e}"
            ));
        }
    };
    let mut seen = std::collections::BTreeSet::new();
    if let Some(c) = cases.iter().find(|c| !seen.insert(c.case_id.as_str())) {
        return Err(format!("exam case {} is named twice", c.case_id));
    }
    let v = evaluate_onboarding(&cases);
    Ok(json!({
        "type": "preset.onboarded", "preset_id": preset.preset_id,
        "from_state": preset.state, "to_state": v.state, "to_grade": v.onboarded_grade,
        "passed": v.passed, "total": v.total, "failed_cases": v.failed_cases,
        "suite": suite.unwrap_or_else(|| SUITE.to_string()),
    }))
}

fn grade_locked(preset: &GradedPreset, grade: Option<SkillGrade>) -> Result<Value, String> {
    if grade == preset.locked_grade {
        return Err(match grade {
            Some(g) => format!("preset {} has locked grade {g} already", preset.preset_id),
            None => format!("preset {} has no locked grade", preset.preset_id),
        });
    }
    let to_state =
        if grade.is_none() && preset.calibrated_grade.is_none() && preset.state.is_routable() {
            PresetState::Unexamined
        } else {
            preset.state
        };
    Ok(json!({
        "type": "preset.grade_locked", "preset_id": preset.preset_id,
        "from_grade": preset.locked_grade, "to_grade": grade,
        "from_state": preset.state, "to_state": to_state,
    }))
}

fn state_change(preset: &GradedPreset, enable: bool) -> Result<Value, String> {
    let to = if !enable {
        PresetState::Disabled
    } else if preset.locked_grade.or(preset.calibrated_grade).is_none() {
        return Err(format!(
            "preset {} has no grade: onboard it or lock its grade before enabling it",
            preset.preset_id
        ));
    } else if preset.calibrated_grade.is_none() || preset.calibrated_grade == preset.onboarded_grade
    {
        PresetState::Active
    } else {
        PresetState::Demoted
    };
    if preset.state == to {
        return Err(format!("preset {} is {to} already", preset.preset_id));
    }
    Ok(
        json!({"type": "preset.state_changed", "preset_id": preset.preset_id, "from_state": preset.state, "to_state": to}),
    )
}

fn parse_urgency_flag(raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "any" => Ok(false),
        "async-only" => Ok(true),
        other => Err(format!("--urgency is any or async-only, not {other}")),
    }
}

fn urgency_change(preset: &GradedPreset, async_only: bool) -> Result<Value, String> {
    if preset.async_only == async_only {
        let label = if async_only { "async-only" } else { "any" };
        return Err(format!("preset {} is {label} already", preset.preset_id));
    }
    Ok(json!({
        "type": "preset.urgency_changed",
        "preset_id": preset.preset_id,
        "from_async_only": preset.async_only,
        "to_async_only": async_only,
    }))
}

fn calibrate(store: &PostgresStore, apply: bool) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(err_str)?;
    let ep_meta: std::collections::BTreeMap<i64, (bool, Option<u64>)> = store
        .replay_episodes_in_memory(None, false, &GRADING_REPLAY_CACHE)
        .map(|(eps, _)| {
            eps.into_iter()
                .map(|e| {
                    let timed_out = e.outcome == spawn_core::control::EpisodeOutcome::OverBudget;
                    let start = e.first_delivered_at_ms().unwrap_or(e.assigned_at_ms);
                    let secs = e
                        .closed_at_ms
                        .map(|c| u64::try_from(c.saturating_sub(start).max(0)).unwrap_or(0) / 1000);
                    (e.task_id, (timed_out, secs))
                })
                .collect()
        })
        .unwrap_or_default();
    let (mut decided, mut recorded) = (Vec::new(), Vec::new());
    for preset in &catalog {
        let mut outcomes = match preset.calibrated_grade {
            Some(grade) if preset.locked_grade.is_none() && preset.state.is_routable() => store
                .grading_outcomes(
                    &preset.preset_id,
                    grade.difficulty(),
                    preset.window_start_ms,
                )
                .map_err(err_str)?,
            _ => Vec::new(),
        };
        for sample in &mut outcomes {
            if let Some(&(timed_out, exec_secs)) = ep_meta.get(&sample.task_id) {
                sample.timed_out = timed_out;
                sample.exec_secs = exec_secs;
            }
        }
        let decision = calibrate_preset(preset, &outcomes);
        let event =
            match (&decision, apply) {
                (CalibrationDecision::Hold { .. }, _) | (_, false) => None,
                (d, true) => Some(store.grading_record(&regraded_record(preset, d)).map_err(
                    |e| {
                        format!(
                            "calibration stopped at preset {}: {e} (recorded before it: {})",
                            preset.preset_id,
                            if recorded.is_empty() {
                                "none".to_string()
                            } else {
                                recorded.join(", ")
                            }
                        )
                    },
                )?),
            };
        if event.is_some() {
            recorded.push(preset.preset_id.as_str());
        }
        let mut line = json!({"preset_id": preset.preset_id, "window": outcomes.len(), "applied": event.is_some(), "event": event});
        if let (Some(map), Value::Object(fields)) = (
            line.as_object_mut(),
            serde_json::to_value(&decision).unwrap_or_default(),
        ) {
            map.extend(fields);
        }
        decided.push(line);
    }
    Ok(Value::Array(decided))
}

fn regraded_record(preset: &GradedPreset, decision: &CalibrationDecision) -> Value {
    let (name, from_grade, first_pass, total) = match decision {
        CalibrationDecision::Demote {
            from_grade,
            first_pass,
            total,
            ..
        } => ("demote", from_grade, first_pass, total),
        CalibrationDecision::Restore {
            from_grade,
            first_pass,
            total,
            ..
        } => ("restore", from_grade, first_pass, total),
        CalibrationDecision::Disable {
            from_grade,
            first_pass,
            total,
        } => ("disable", from_grade, first_pass, total),
        CalibrationDecision::Hold { .. } => unreachable!("a hold records nothing"),
    };
    let (to_grade, to_state) = decision
        .outcome(preset)
        .unwrap_or((*from_grade, preset.state));
    json!({
        "type": "preset.regraded", "preset_id": preset.preset_id, "decision": name,
        "from_grade": from_grade, "to_grade": to_grade, "from_state": preset.state,
        "to_state": to_state, "first_pass": first_pass, "total": total,
    })
}

fn calibration_line(line: &Value) -> String {
    let text = |k: &str| line[k].as_str().unwrap_or("-");
    let detail = match line["decision"].as_str() {
        Some("hold") => format!("hold ({})", text("reason")),
        Some(d) => format!(
            "{d} {} -> {} ({}/{} first pass){}",
            text("from_grade"),
            if d == "disable" {
                "off"
            } else {
                text("to_grade")
            },
            line["first_pass"],
            line["total"],
            if line["applied"] == json!(true) {
                ", applied"
            } else {
                ", not applied (--apply)"
            }
        ),
        None => "-".to_string(),
    };
    format!("{}: {detail}", text("preset_id"))
}

pub(crate) use spawn_core::time::now_ms;

fn reprobe_interval_from(text: Option<&str>) -> (i64, Option<String>) {
    let Some(t) = text else {
        return (i64::MAX, None);
    };
    match t.trim().parse::<u64>() {
        Ok(0) => (i64::MAX, None),
        Ok(secs) => (
            i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX),
            None,
        ),
        Err(_) => (
            i64::MAX,
            Some(format!(
                "SPAWN_GRADING_REPROBE_SECS: {t:?} is not a whole number of seconds; keeping re-probe off"
            )),
        ),
    }
}

pub(crate) fn reprobe_interval_ms() -> i64 {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let (ms, warning) =
        reprobe_interval_from(crate::config::env_value("SPAWN_GRADING_REPROBE_SECS").as_deref());
    if let Some(w) = warning {
        WARNED.call_once(|| eprintln!("spawn: agent grading: {w}"));
    }
    ms
}

pub(crate) fn preset_soft_cap() -> usize {
    match crate::config::env_value("SPAWN_PRESET_SOFT_CAP")
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => spawn_core::grading::DEFAULT_PRESET_SOFT_CAP,
        Some(raw) => raw
            .parse::<usize>()
            .unwrap_or(spawn_core::grading::DEFAULT_PRESET_SOFT_CAP),
    }
}

pub(crate) fn classification_record_with_axis(
    classified: &DifficultyClassification,
    decision: &RoutingDecision,
    axis: Option<&semantic_classifier::AxisClassification>,
) -> Value {
    let mut rec = json!(classified);
    rec["rationale"] = json!(classified.rationale());
    if let Some(a) = axis {
        rec["urgency"] = json!(a.urgency);
        rec["classifier"] = json!(a.source);
        if matches!(
            a.source,
            semantic_classifier::ClassifierSource::LlmTwoAxis { .. }
        ) {
            rec["rules"] = json!("llm-two-axis");
            rec["rationale"] = json!(format!("{} / {} (llm-two-axis)", a.difficulty, a.urgency));
        }
    }
    if decision.difficulty != classified.difficulty {
        rec["routed_at"] = json!(decision.difficulty);
    }
    rec
}

pub(crate) fn gate_reroute(
    store: &PostgresStore,
    task: i64,
    verdict: &str,
) -> Result<Option<crate::missions::ReworkReroute>, String> {
    if !is_quality_rejection(verdict) {
        return Ok(None);
    }
    crate::missions::quality_reroute(store, task, &["reported", "accepted"])
}

pub(crate) struct Upkeep {
    every_ms: i64,
    due_ms: i64,
}

pub(crate) const UPKEEP_EVERY_SECS: u64 = 6 * 60 * 60;
const UPKEEP_RETRY_MS: i64 = 60_000;

impl Upkeep {
    pub(crate) fn from_setting(text: Option<&str>, now_ms: i64) -> (Self, Option<String>) {
        let (secs, warning) = match text.map(|t| (t, t.trim().parse::<u64>())) {
            None => (UPKEEP_EVERY_SECS, None),
            Some((_, Ok(s))) => (s, None),
            Some((t, Err(_))) => (
                UPKEEP_EVERY_SECS,
                Some(format!(
                    "SPAWN_GRADING_UPKEEP_SECS: {t:?} is not a whole number of seconds; using {UPKEEP_EVERY_SECS}"
                )),
            ),
        };
        (
            Self {
                every_ms: i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX),
                due_ms: now_ms,
            },
            warning,
        )
    }

    pub(crate) fn from_env() -> (Self, Option<String>) {
        Self::from_setting(
            crate::config::env_value("SPAWN_GRADING_UPKEEP_SECS").as_deref(),
            now_ms(),
        )
    }

    pub(crate) fn due(&self, now_ms: i64) -> bool {
        self.every_ms > 0 && now_ms >= self.due_ms
    }

    pub(crate) fn check(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        if !self.due(now_ms) {
            return Ok(None);
        }
        match upkeep(store, true, now_ms, reprobe_interval_ms()) {
            Ok(report) => {
                self.due_ms = now_ms.saturating_add(self.every_ms);
                Ok(upkeep_line(&report))
            }
            Err(e) => {
                self.due_ms = now_ms.saturating_add(UPKEEP_RETRY_MS.min(self.every_ms));
                Err(format!("grading upkeep: {e}"))
            }
        }
    }
}

pub(crate) fn upkeep(
    store: &PostgresStore,
    apply: bool,
    now_ms: i64,
    interval_ms: i64,
) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(err_str)?;
    if catalog.is_empty() {
        return Ok(json!({"calibration": [], "reprobe_due": [], "uncovered": false}));
    }
    let calibration = calibrate(store, apply)?;
    let catalog = if apply {
        store.grading_catalog().map_err(err_str)?
    } else {
        catalog
    };
    let activity = store.grading_activity().map_err(err_str)?;
    Ok(json!({
        "calibration": calibration,
        "reprobe_due": reprobe_plan(&catalog, &activity, now_ms, interval_ms),
        "uncovered": !catalog_covers(&catalog, TaskDifficulty::default()),
    }))
}

fn upkeep_line(report: &Value) -> Option<String> {
    let applied: Vec<_> = report["calibration"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["applied"] == json!(true))
        .map(calibration_line)
        .collect();
    let due: Vec<_> = report["reprobe_due"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut parts = Vec::new();
    if !applied.is_empty() {
        parts.push(format!("calibrated {}", applied.join("; ")));
    }
    if !due.is_empty() {
        parts.push(format!("re-probe due: {}", due.join(", ")));
    }
    if report["uncovered"] == json!(true) {
        parts.push(format!(
            "no routable preset is graded {}: unflagged assignments fall back to --model default",
            TaskDifficulty::default().required_grade()
        ));
    }
    (!parts.is_empty()).then(|| format!("grading upkeep: {}", parts.join("; ")))
}

#[cfg(test)]
pub(crate) fn api_catalog(
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    now_ms: i64,
    interval_ms: i64,
) -> Value {
    let view = SystemFrictionView::default();
    api_catalog_with_friction_view(catalog, activity, &[], &view, now_ms, interval_ms)
}

pub(crate) fn api_catalog_with_friction_view(
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    samples: &[Pv5SampleSummary],
    friction: &SystemFrictionView,
    now_ms: i64,
    interval_ms: i64,
) -> Value {
    let presets: Vec<Value> = catalog
        .iter()
        .map(|p| {
            let mut v = json!(p);
            let d = p.driver_id();
            v["routing_grade"] = json!(p.routing_grade());
            v["profile"] = json!(p.profile_name());
            v["driver"] = json!(d.driver);
            v["label_only"] = json!(d.label_only);
            v["tier_role"] = json!(tier_role(p.routing_grade()));
            v["reprobe_due"] = json!(spawn_core::grading::reprobe_due(
                p,
                activity,
                now_ms,
                interval_ms
            ));
            v
        })
        .collect();
    let profiles: std::collections::BTreeSet<&str> =
        catalog.iter().map(GradedPreset::profile_name).collect();
    json!({
        "presets": presets,
        "profiles": profiles,
        "reprobe_interval_secs": reprobe_interval_secs_opt(interval_ms),
        "calibration_window": evaluate_pv5_window(catalog, samples, now_ms),
        "system_friction": friction_view_json(friction),
    })
}

fn friction_view_json(view: &SystemFrictionView) -> Value {
    let f = &view.summary;
    let top: Vec<_> = f.top.iter().map(|t| {
        let mut r = json!({"bucket": t.bucket.as_str(), "incidents": t.incidents, "affected_tasks": t.affected_tasks, "wasted_secs": t.wasted_secs});
        if let Some(rec) = &view.recency {
            let b = rec.by_bucket.get(&t.bucket);
            (r["incidents_24h"], r["last_incident_at_ms"], r["latest_sample"]) = (json!(b.map_or(0, |x| x.0)), json!(b.and_then(|x| x.1)), json!(b.and_then(|x| x.2.as_deref())));
        }
        r
    }).collect();
    let mut obj = json!({"incidents": f.incidents, "affected_tasks": f.affected_tasks, "judged_affected_tasks": f.judged_affected_tasks, "wasted_secs": f.wasted_secs, "judged_tasks": f.judged_tasks, "tax": f.tax_milli().map_or(Value::Null, |m| json!(f64::from(i32::try_from(m).unwrap_or(0)) / 1000.0)), "top": top});
    if let Some(s) = view.since_ms {
        obj["since_ms"] = json!(s);
    }
    if let Some(r) = &view.recency {
        for (k, v) in [
            ("incidents_24h", json!(r.incidents_24h)),
            ("incidents_7d", json!(r.incidents_7d)),
            ("affected_tasks_24h", json!(r.affected_tasks_24h)),
            ("wasted_secs_24h", json!(r.wasted_secs_24h)),
            ("last_incident_at_ms", json!(r.last_incident_at_ms)),
        ] {
            obj[k] = v;
        }
    }
    obj
}

fn friction_text(f: &Value) -> String {
    let u = |k: &str| f[k].as_u64().unwrap_or(0);
    let tax = f["tax"].as_f64().map_or_else(
        || "no judged task".to_string(),
        |t| format!("{:.1}% of {} judged tasks", t * 100.0, u("judged_tasks")),
    );
    let top: Vec<_> = f["top"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            format!(
                "{} {}",
                t["bucket"].as_str().unwrap_or("?").replace('_', " "),
                t["incidents"].as_u64().unwrap_or(0)
            )
        })
        .collect();
    let suffix = if top.is_empty() {
        String::new()
    } else {
        format!("; top: {}", top.join(", "))
    };
    format!(
        "system friction: tax {tax}; {} incident(s) hit {} task(s), {} s wasted{suffix}",
        u("incidents"),
        u("affected_tasks"),
        u("wasted_secs")
    )
}

fn status_text(report: &Value) -> String {
    let w = &report["calibration_window"];
    let ready = if w["ready_to_calibrate"] == json!(true) {
        "ready"
    } else {
        "not ready"
    };
    let t = &w["tier_samples"];
    let profiles: Vec<_> = report["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut lines = vec![
        format!(
            "grading catalog: {} preset(s), profiles: {}",
            report["presets"].as_array().map_or(0, Vec::len),
            if profiles.is_empty() {
                "-".to_string()
            } else {
                profiles.join(", ")
            }
        ),
        format!(
            "pv5 calibration window: {ready} ({}/{} days elapsed, {}/{} samples collected; tiers: l1={} l2={} l3={})",
            w["window_days_elapsed"].as_u64().unwrap_or(0),
            w["min_window_days"].as_u64().unwrap_or(28),
            w["samples_collected"].as_u64().unwrap_or(0),
            w["min_samples"].as_u64().unwrap_or(5),
            t["l1"].as_u64().unwrap_or(0),
            t["l2"].as_u64().unwrap_or(0),
            t["l3"].as_u64().unwrap_or(0),
        ),
        friction_text(&report["system_friction"]),
    ];
    for e in w["per_preset"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  {:<24} {:<2} ({:<18}) {}/{} first_pass",
            e["preset_id"].as_str().unwrap_or("-"),
            e["difficulty"].as_str().unwrap_or("-"),
            e["tier_role"].as_str().unwrap_or("-"),
            e["first_pass"].as_u64().unwrap_or(0),
            e["total"].as_u64().unwrap_or(0),
        ));
    }
    lines.join("\n")
}

fn table(catalog: &[GradedPreset]) -> String {
    let g = |grade: Option<SkillGrade>| grade.map_or("-", SkillGrade::as_str);
    let mut lines = vec![format!(
        "{:<24} {:<10} {:<7} {:<16} {:>4} {:<5} {:<5} {:<5} {:<5} {:<5} {}",
        "PRESET",
        "STATE",
        "MODEL",
        "PROFILE",
        "COST",
        "ONB",
        "CAL",
        "LOCK",
        "ROUTE",
        "URG",
        "ENGINE/MODEL LABEL"
    )];
    for p in catalog {
        lines.push(format!(
            "{:<24} {:<10} {:<7} {:<16} {:>4} {:<5} {:<5} {:<5} {:<5} {:<5} {}/{}",
            p.preset_id,
            p.state.as_str(),
            p.model_profile.as_str(),
            p.profile_name(),
            p.cost_rank,
            g(p.onboarded_grade),
            g(p.calibrated_grade),
            g(p.locked_grade),
            g(p.routing_grade()),
            if p.async_only { "async" } else { "any" },
            p.engine_label,
            p.model_label
        ));
    }
    if catalog.is_empty() {
        lines.push("(no presets: spawn task assign keeps its --model behaviour)".to_string());
    }
    lines.join("\n")
}

fn exam_cases(suite: &Path) -> Result<Vec<(String, SkillGrade, PathBuf)>, String> {
    let entries = std::fs::read_dir(suite).map_err(|e| format!("read {}: {e}", suite.display()))?;
    let mut cases = Vec::new();
    for entry in entries {
        let entry = entry.map_err(err_str)?;
        let name = entry.file_name().to_string_lossy().to_string();
        let check = entry.path().join("check.sh");
        if let Some(grade) = name.split('-').next().and_then(SkillGrade::parse)
            && check.is_file()
        {
            cases.push((name, grade, check));
        }
    }
    cases.sort();
    if cases.is_empty() {
        return Err(format!(
            "{} holds no exam case (l1-*/check.sh ...)",
            suite.display()
        ));
    }
    Ok(cases)
}

fn run_check(check: &Path, workspace: &Path, timeout: Duration) -> Result<i32, String> {
    use std::os::unix::process::CommandExt as _;
    let deadline = Instant::now() + timeout;
    let mut child = Command::new("sh")
        .arg(check)
        .arg(workspace)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("run {}: {e}", check.display()))?;
    let group = rustix::process::Pid::from_child(&child);
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                break Err(format!("ran past {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => break Err(format!("wait: {e}")),
        }
    };
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
    ended?.code().ok_or_else(|| "ended by a signal".to_string())
}

pub(crate) fn exam(suite: &Path, workspaces: &Path, timeout: Duration) -> Result<Value, String> {
    if !workspaces.is_dir() {
        return Err(format!(
            "--workspaces {} is not a directory",
            workspaces.display()
        ));
    }
    let mut results = Vec::new();
    for (case_id, grade, check) in exam_cases(suite)? {
        let workspace = workspaces.join(&case_id);
        let fault = |why: String| {
            format!("exam case {case_id}: its check {why}: a harness fault, the exam stopped")
        };
        let code = run_check(&check, &workspace, timeout).map_err(fault)?;
        let passed = match code {
            0 => workspace.is_dir(),
            1 => false,
            other => return Err(fault(format!("exited {other}"))),
        };
        results
            .push(json!({"case_id": case_id, "grade": grade, "passed": passed, "exit_code": code}));
    }
    Ok(json!({"suite": suite.display().to_string(), "cases": results}))
}

#[cfg(test)]
mod tests {
    use spawn_core::event::ModelProfile;

    use super::*;

    fn flags(words: &[&str]) -> Flags {
        Flags::parse(&words.iter().map(ToString::to_string).collect::<Vec<_>>()).unwrap()
    }

    fn graded_preset(state: PresetState, onboarded: Option<SkillGrade>) -> GradedPreset {
        GradedPreset {
            preset_id: "p".into(),
            engine_label: "claude".into(),
            model_label: "m".into(),
            model_profile: ModelProfile::Default,
            execution_profile: None,
            cost_rank: 1,
            state,
            onboarded_grade: onboarded,
            calibrated_grade: onboarded,
            locked_grade: None,
            window_start_ms: 0,
            created_at_ms: 0,
            updated_at_ms: 0,
            last_event: 0,
            cooling_until_ms: None,
            async_only: false,
        }
    }

    #[test]
    fn register_upkeep_and_init_topdown_flags_matrix() {
        let r = registered(
            "p",
            &flags(&[
                "--engine-label",
                "claude",
                "--model-label",
                "opus",
                "--cost-rank",
                "3",
                "--execution-profile",
                "opus-max",
            ]),
        )
        .unwrap();
        assert_eq!(
            (&r["model_profile"], &r["execution_profile"]),
            (&json!("default"), &json!("opus-max"))
        );
        let bi = registered(
            "p",
            &flags(&[
                "--engine-label",
                "claude",
                "--model-label",
                "opus",
                "--cost-rank",
                "0",
                "--execution-profile",
                "cheap",
            ]),
        )
        .unwrap();
        assert!(bi["model_profile"] == json!("cheap") && bi.get("execution_profile").is_none());
        for bad in [
            &[
                "--engine-label",
                "e",
                "--model-label",
                "m",
                "--cost-rank",
                "-1",
            ][..],
            &[
                "--engine-label",
                "e",
                "--model-label",
                "bad model",
                "--cost-rank",
                "1",
            ],
            &[
                "--engine-label",
                "e",
                "--model-label",
                "m",
                "--cost-rank",
                "1",
                "--execution-profile",
                "cheap",
                "--model-profile",
                "default",
            ],
        ] {
            assert!(registered("p", &flags(bad)).is_err(), "{bad:?}");
        }

        assert_eq!(reprobe_interval_from(Some("60")), (60_000, None));
        assert_eq!(reprobe_interval_from(Some("0")), (i64::MAX, None));
        assert!(reprobe_interval_from(Some("soon")).1.is_some());
        let (u, w) = Upkeep::from_setting(Some("30"), 1_000);
        assert!(w.is_none() && u.every_ms == 30_000 && !u.due(999) && u.due(1_000));
        assert_eq!(
            upkeep_line(
                &json!({"calibration": [{"preset_id":"a","decision":"hold","applied":false}], "reprobe_due": [], "uncovered": false})
            ),
            None
        );
        assert!(upkeep_line(&json!({"calibration": [{"preset_id":"a","decision":"demote","from_grade":"l2","to_grade":"l1","first_pass":1,"total":5,"applied":true}], "reprobe_due": ["b"], "uncovered": true})).unwrap().contains("re-probe due: b"));
        assert!(validate_init_topdown_flags(&["--l1-model".into(), "deepseek-v4".into()]).is_err());
        assert_eq!(
            validate_init_topdown_flags(&[
                "--with-l1".into(),
                "--l1-model".into(),
                "deepseek-v4.1-flash".into(),
                "--json".into()
            ])
            .unwrap(),
            (true, Some("deepseek-v4.1-flash".into()))
        );
    }

    #[test]
    fn api_catalog_onboarding_state_and_locks_matrix() {
        let mut l2 = graded_preset(PresetState::Active, Some(SkillGrade::L2));
        l2.preset_id = spawn_core::grading::TOPDOWN_L2_PRESET_ID.into();
        l2.execution_profile = spawn_core::grading::ExecutionProfile::parse("opus-max");
        let mut oc = graded_preset(PresetState::Active, Some(SkillGrade::L1));
        oc.preset_id = "oc".into();
        oc.engine_label = "opencode".into();
        let friction = FrictionSummary::from_incidents(
            [(
                1,
                spawn_core::grading::FrictionIncident {
                    bucket: spawn_core::grading::FrictionBucket::ControllerHostFault {},
                    wasted_secs: 30,
                },
                true,
            )],
            2,
            FRICTION_TOP_N,
        );
        let samples = vec![Pv5SampleSummary {
            preset_id: spawn_core::grading::TOPDOWN_L2_PRESET_ID.into(),
            difficulty: TaskDifficulty::L2,
            total: 5,
            first_pass: 4,
            earliest_at_ms: Some(100),
            latest_at_ms: Some(200),
        }];
        let view = SystemFrictionView {
            summary: friction,
            since_ms: friction_since_ms(&[l2.clone(), oc.clone()]),
            recency: None,
        };
        let api = api_catalog_with_friction_view(
            &[l2.clone(), oc],
            &[],
            &samples,
            &view,
            29 * spawn_core::grading::PV5_DAY_MS,
            1_000,
        );
        assert_eq!(
            (
                &api["presets"][0]["tier_role"],
                &api["presets"][0]["profile"],
                &api["presets"][1]["label_only"],
                &api["system_friction"]["tax"],
                &api["system_friction"]["since_ms"],
                &api["calibration_window"]["ready_to_calibrate"]
            ),
            (
                &json!("mainline"),
                &json!("opus-max"),
                &json!(true),
                &json!(0.5),
                &json!(l2.window_start_ms),
                &json!(true)
            )
        );
        assert!(status_text(&api).contains("system friction: tax 50.0%"));
        let classified = spawn_core::grading::classify_difficulty("Fix the authentication bypass");
        let dec =
            spawn_core::grading::route_preset_at(TaskDifficulty::L2, 0, None, &[l2], 0).unwrap();
        assert_eq!(
            classification_record_with_axis(&classified, &dec, None)["difficulty"],
            json!("l3")
        );

        let fresh = graded_preset(PresetState::Unexamined, None);
        let suite = r#"{"suite":"evals/onboarding","cases":[{"case_id":"a","grade":"l1","passed":true},{"case_id":"b","grade":"l2","passed":true},{"case_id":"c","grade":"l3","passed":false}]}"#;
        assert_eq!(onboarded(&fresh, suite).unwrap()["to_grade"], json!("l2"));
        assert!(onboarded(&fresh, r#"[{"case_id":"a","grade":"l1","passed":true},{"case_id":"a","grade":"l1","passed":true}]"#).is_err());
        let active = graded_preset(PresetState::Active, Some(SkillGrade::L2));
        assert_eq!(
            state_change(&active, false).unwrap()["to_state"],
            json!("disabled")
        );
        let mut locked = graded_preset(PresetState::Active, None);
        locked.locked_grade = Some(SkillGrade::L2);
        assert_eq!(
            grade_locked(&locked, None).unwrap()["to_state"],
            json!("unexamined")
        );
        let mut dem = graded_preset(PresetState::Demoted, Some(SkillGrade::L3));
        dem.calibrated_grade = Some(SkillGrade::L2);
        assert_eq!(
            regraded_record(
                &dem,
                &CalibrationDecision::Restore {
                    from_grade: SkillGrade::L2,
                    to_grade: SkillGrade::L3,
                    first_pass: 9,
                    total: 10
                }
            )["to_state"],
            json!("active")
        );
    }

    #[test]
    fn urgency_flag_record_api_catalog_and_table() {
        let active = graded_preset(PresetState::Active, Some(SkillGrade::L2));
        assert_eq!(parse_urgency_flag("any"), Ok(false));
        assert_eq!(parse_urgency_flag("async-only"), Ok(true));
        assert!(parse_urgency_flag("interactive").is_err());
        let ev = urgency_change(&active, true).unwrap();
        assert_eq!(
            ev,
            json!({
                "type": "preset.urgency_changed",
                "preset_id": "p",
                "from_async_only": false,
                "to_async_only": true,
            })
        );
        assert!(urgency_change(&active, false).is_err());

        let mut async_p = active.clone();
        async_p.preset_id = "async-p".into();
        async_p.async_only = true;
        let catalog_json = api_catalog(&[active.clone(), async_p.clone()], &[], 0, i64::MAX);
        assert_eq!(catalog_json["presets"][0]["async_only"], json!(false));
        assert_eq!(catalog_json["presets"][1]["async_only"], json!(true));
        let rendered = table(&[active, async_p]);
        assert!(rendered.contains("URG") && rendered.contains("async") && rendered.contains("any"));
    }

    #[test]
    fn onboarding_suite_references_and_harness_fault_bounds_matrix() {
        let root = std::env::temp_dir().join(format!("spawn-exam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/onboarding");
        let cases = exam_cases(&suite).unwrap();
        assert_eq!(
            cases
                .iter()
                .map(|(_, g, _)| *g)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        let (refs, empty) = (root.join("refs"), root.join("empty"));
        for (cid, _, check) in &cases {
            std::fs::create_dir_all(refs.join(cid)).unwrap();
            std::fs::create_dir_all(empty.join(cid)).unwrap();
            for f in std::fs::read_dir(check.parent().unwrap().join("reference")).unwrap() {
                let f = f.unwrap();
                std::fs::copy(f.path(), refs.join(cid).join(f.file_name())).unwrap();
            }
        }
        let passed = exam(&suite, &refs, CASE_TIMEOUT).unwrap();
        let failed = exam(&suite, &empty, CASE_TIMEOUT).unwrap();
        let fresh = graded_preset(PresetState::Unexamined, None);
        assert_eq!(
            onboarded(&fresh, &passed.to_string()).unwrap()["to_grade"],
            json!("l3")
        );
        assert_eq!(
            onboarded(&fresh, &failed.to_string()).unwrap()["to_state"],
            json!("disabled")
        );

        // Harness faults (exit 2, signal, timeout killing child).
        let ws = root.join("work");
        let mk = |s: &Path, name: &str, body: &str| {
            std::fs::create_dir_all(s.join(name)).unwrap();
            std::fs::write(s.join(name).join("check.sh"), body).unwrap();
            std::fs::create_dir_all(ws.join(name)).unwrap();
        };
        mk(&root.join("broken"), "l1-b", "exit 2\n");
        assert!(
            exam(&root.join("broken"), &ws, CASE_TIMEOUT)
                .unwrap_err()
                .contains("harness fault")
        );
        mk(&root.join("sig"), "l1-k", "kill -KILL $$\n");
        assert!(
            exam(&root.join("sig"), &ws, CASE_TIMEOUT)
                .unwrap_err()
                .contains("ended by a signal")
        );
        let marker = root.join("still-running");
        mk(
            &root.join("slow"),
            "l1-s",
            &format!(
                "(sleep 2; : > '{}') &\nwhile :; do sleep 1; done\n",
                marker.display()
            ),
        );
        assert!(
            exam(&root.join("slow"), &ws, Duration::from_secs(1))
                .unwrap_err()
                .contains("ran past 1 s")
        );
        std::thread::sleep(Duration::from_secs(2));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod database_tests {
    use serde_json::{Value, json};
    use spawn_core::grading::{PresetState, SkillGrade};
    use spawn_postgres::PostgresStore;
    use spawn_postgres::testing::TestSchema;

    use super::calibrate;
    use crate::Flags;
    use crate::missions::{assign, reject};

    fn flags(words: &[&str]) -> Flags {
        Flags::parse_with_switches(
            &words.iter().map(ToString::to_string).collect::<Vec<_>>(),
            &["again", "pin"],
        )
        .unwrap()
    }

    fn preset(
        store: &PostgresStore,
        id: &str,
        model: &str,
        profile: Option<&str>,
        rank: u32,
        grade: &str,
    ) {
        let mut reg = json!({"type":"preset.registered","preset_id":id,"engine_label":"claude","model_label":id,"model_profile":model,"cost_rank":rank});
        if let Some(p) = profile {
            reg["execution_profile"] = json!(p);
        }
        store.grading_record(&reg).unwrap();
        store.grading_record(&json!({"type":"preset.onboarded","preset_id":id,"from_state":"unexamined","to_state":"active","to_grade":grade,"passed":1,"total":1,"failed_cases":[],"suite":"s"})).unwrap();
    }

    fn assigned(store: &PostgresStore, mission: i64, words: &[&str]) -> Result<Value, String> {
        let m = mission.to_string();
        let mut all = vec!["--mission", &m, "--worker", "w"];
        if !words.contains(&"--kind") {
            all.extend_from_slice(&["--kind", "ephemeral"]);
        }
        all.extend_from_slice(words);
        assign(store, &flags(&all))
    }

    fn report(store: &PostgresStore, task: i64, cmd: i64) {
        store.task_delivered(task, cmd).unwrap();
        assert!(store.task_reported(task, "done").unwrap());
    }

    fn sent_back(store: &PostgresStore, task: i64) -> Value {
        let id = task.to_string();
        reject(store, &flags(&["--id", &id, "--note", "again"])).unwrap()
    }

    #[test]
    fn pg_routing_classification_profiles_gate_reroute_and_refold_matrix() {
        let schema = TestSchema::new("cli_grading_route_matrix");
        let store = schema.store();
        let mission = store.mission_add("Matrix", &json!([]), "human").unwrap();

        // 1. Empty catalog: plain assign works, strict routing flags refused.
        let plain = assigned(&store, mission, &["--brief", "one"]).unwrap();
        assert_eq!(plain["model"], json!("default"));
        for bad in [
            &["--brief", "3", "--model", "cheap", "--difficulty", "l1"][..],
            &["--brief", "5", "--difficulty", "l2"],
            &["--brief", "6", "--difficulty", "l4"],
            &["--brief", "7", "--preset", "nobody"],
        ] {
            assert!(assigned(&store, mission, bad).is_err(), "{bad:?}");
        }

        // 2. Partial l1-only catalog: unflagged falls back; resident stays unrouted; l3 refuses downgrade to l2.
        preset(&store, "qwen", "cheap", Some("local-qwen"), 0, "l1");
        let fb = assigned(&store, mission, &["--brief", "a"]).unwrap();
        assert!(fb["model"] == json!("default") && fb["routing_fallback"].is_string());
        store.resident_propose("keeper", "r").unwrap();
        store.resident_approve("keeper").unwrap();
        assert_eq!(
            assigned(
                &store,
                mission,
                &[
                    "--kind",
                    "resident",
                    "--worker",
                    "keeper",
                    "--brief",
                    "Write schema migration"
                ]
            )
            .unwrap()["model"],
            json!("default")
        );

        preset(&store, "opus", "default", Some("opus-max"), 1, "l2");
        assert!(assigned(&store, mission, &["--brief", "Write the schema migration"]).unwrap()["routing_fallback"].as_str().unwrap().contains("refusing to downgrade l3 to l2"));
        preset(&store, "strong", "default", Some("gemini-pro"), 2, "l3");

        // 3. Classifier + execution profile + review/gate step-up + disabled preset reroute + refold parity.
        let easy = assigned(&store, mission, &["--brief", "Fix the typo in README.md"]).unwrap();
        assert_eq!(
            (
                &easy["difficulty"],
                &easy["preset_id"],
                &easy["execution_profile"]
            ),
            (&json!("l1"), &json!("qwen"), &json!("local-qwen"))
        );
        let t1 = easy["task"].as_i64().unwrap();
        report(&store, t1, 1);
        assert!(
            super::gate_reroute(&store, t1, "conflict")
                .unwrap()
                .is_none()
        );
        let r1 = crate::integrate::record_gated(&store, &json!({"type":"task.gated","id":t1,"revision":0,"verdict":"rejected","base":"b","note":"fail"})).unwrap().expect("rerouted");
        assert_eq!(
            (&r1["preset_id"], &r1["execution_profile"]),
            (&json!("opus"), &json!("opus-max"))
        );
        report(&store, t1, 2);
        assert_eq!(sent_back(&store, t1)["sent_back"], json!(true));
        report(&store, t1, 3);
        assert_eq!(
            sent_back(&store, t1)["rerouted"]["preset_id"],
            json!("strong")
        );

        // Disabling active preset moves rework off it; refold preserves mission_tasks.
        store.grading_record(&json!({"type":"preset.state_changed","preset_id":"opus","from_state":"active","to_state":"disabled"})).unwrap();
        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let before: Value = client
            .query_one(
                "select jsonb_agg(to_jsonb(t) order by t.id) from mission_tasks t",
                &[],
            )
            .unwrap()
            .get(0);
        client
            .batch_execute("select spawn_control_refold()")
            .unwrap();
        let after: Value = client
            .query_one(
                "select jsonb_agg(to_jsonb(t) order by t.id) from mission_tasks t",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(before, after);
    }

    #[test]
    fn pg_calibration_demote_restore_upkeep_reprobe_topdown_and_pv5_matrix() {
        let schema = TestSchema::new("cli_grading_cal_matrix");
        let store = schema.store();
        let mission = store.mission_add("Cal", &json!([]), "human").unwrap();
        preset(&store, "mid", "default", None, 1, "l2");
        let mut cmd = 0;
        for (n, b) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            let t = assigned(&store, mission, &["--brief", b]).unwrap()["task"]
                .as_i64()
                .unwrap();
            cmd += 1;
            report(&store, t, cmd);
            if n == 0 {
                store.task_review(t, true, "", None).unwrap();
            } else {
                store.task_review(t, false, "wrong", None).unwrap();
                store.task_cancel(t).unwrap();
            }
        }
        assert_eq!(
            calibrate(&store, false).unwrap()[0]["decision"],
            json!("demote")
        );
        let interval = spawn_core::grading::REPROBE_INTERVAL_MS;
        let dem = super::upkeep(&store, true, super::now_ms(), interval).unwrap();
        assert_eq!(
            (&dem["calibration"][0]["applied"], &dem["uncovered"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(
            store.grading_catalog().unwrap()[0].state,
            PresetState::Demoted
        );
        assert_eq!(
            super::upkeep(&store, false, super::now_ms() + interval, interval).unwrap()["reprobe_due"],
            json!(["mid"])
        );

        // Refill at l1 restores preset back to Active/L2.
        for n in 0..8 {
            let t = assigned(
                &store,
                mission,
                &["--brief", &format!("Fix the typo in README.md {n}")],
            )
            .unwrap()["task"]
                .as_i64()
                .unwrap();
            cmd += 1;
            report(&store, t, cmd);
            store.task_review(t, true, "", None).unwrap();
        }
        // PV5 window readiness against live tasks before restore resets window_start_ms.
        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let start: i64 = client
            .query_one("select min(window_start_ms) from grading_presets", &[])
            .unwrap()
            .get(0);
        assert_eq!(
            (
                super::status(
                    &store,
                    start + 10 * spawn_core::grading::PV5_DAY_MS,
                    i64::MAX
                )
                .unwrap()["calibration_window"]["ready_to_calibrate"]
                    .clone(),
                super::status(
                    &store,
                    start + 28 * spawn_core::grading::PV5_DAY_MS,
                    i64::MAX
                )
                .unwrap()["calibration_window"]["ready_to_calibrate"]
                    .clone()
            ),
            (json!(false), json!(true))
        );
        assert_eq!(
            super::upkeep(&store, true, super::now_ms(), interval).unwrap()["calibration"][0]["decision"],
            json!("restore")
        );
        assert_eq!(
            store.grading_catalog().unwrap()[0].calibrated_grade,
            Some(SkillGrade::L2)
        );
        let catalog = store.grading_catalog().unwrap();
        let cat = super::api_catalog(&catalog, &[], super::now_ms(), i64::MAX);
        assert_eq!(cat["presets"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn pg_topdown_init_idempotency_and_price_check() {
        let s2 = TestSchema::new("cli_grading_topdown");
        let st2 = s2.store();
        assert!(
            super::init_topdown(&st2, true, Some("missing-price"))
                .unwrap_err()
                .contains("no price")
        );
        let seeded = super::init_topdown(&st2, true, Some("deepseek-v4-1-flash")).unwrap();
        assert_eq!(seeded["created"].as_array().unwrap().len(), 3);
        let again = super::init_topdown(&st2, true, Some("deepseek-v4-1-flash")).unwrap();
        assert_eq!(
            (
                again["created"].as_array().unwrap().len(),
                again["already_present"].as_array().unwrap().len()
            ),
            (0, 3)
        );
    }

    #[test]
    fn pg_set_urgency_emits_event_serializes_api_and_filters_live_route() {
        use spawn_core::grading::resource_router::{
            BudgetConstraint, PaidMode, ResourceRoutingRequest, RoutingPolicy,
        };
        use spawn_core::grading::{TaskDifficulty, TaskUrgency};

        let schema = TestSchema::new("cli_grading_urgency");
        let store = schema.store();
        preset(&store, "cheap-slow", "default", None, 1, "l2");
        preset(&store, "fast-std", "default", None, 5, "l2");

        let before = store
            .grading_catalog()
            .unwrap()
            .into_iter()
            .find(|p| p.preset_id == "cheap-slow")
            .unwrap();
        let restrict = super::urgency_change(&before, true).unwrap();
        assert_eq!(restrict["type"], json!("preset.urgency_changed"));
        store.grading_record(&restrict).unwrap();

        let catalog = store.grading_catalog().unwrap();
        let api = super::api_catalog(&catalog, &[], super::now_ms(), i64::MAX);
        let entry = api["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["preset_id"] == "cheap-slow")
            .unwrap();
        assert_eq!(entry["async_only"], json!(true));
        let other = api["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["preset_id"] == "fast-std")
            .unwrap();
        assert_eq!(other["async_only"], json!(false));

        let unbounded = BudgetConstraint {
            paid_mode: PaidMode::AllowPaidUnbounded {},
            max_incremental_cash_micro_usd: None,
        };
        let interactive = crate::grading::resource_routing::evaluate_live_route(
            &store,
            &ResourceRoutingRequest {
                difficulty: TaskDifficulty::L2,
                policy: RoutingPolicy::Auto,
                urgency: TaskUrgency::Interactive,
                budget: unbounded,
                ..ResourceRoutingRequest::default()
            },
            super::now_ms(),
        )
        .unwrap();
        assert_eq!(
            interactive.selected.as_ref().unwrap().summary.preset_id,
            "fast-std"
        );
        assert!(
            interactive
                .rejected
                .iter()
                .any(|r| r.preset_id == "cheap-slow" && r.summary.contains("async-only"))
        );

        let async_route = crate::grading::resource_routing::evaluate_live_route(
            &store,
            &ResourceRoutingRequest {
                difficulty: TaskDifficulty::L2,
                policy: RoutingPolicy::Auto,
                urgency: TaskUrgency::Async,
                budget: unbounded,
                ..ResourceRoutingRequest::default()
            },
            super::now_ms(),
        )
        .unwrap();
        assert_eq!(
            async_route.selected.as_ref().unwrap().summary.preset_id,
            "cheap-slow"
        );

        // Relax back to any urgency and verify interactive routing selects it again.
        let after = catalog
            .into_iter()
            .find(|p| p.preset_id == "cheap-slow")
            .unwrap();
        assert!(super::urgency_change(&after, true).is_err());
        store
            .grading_record(&super::urgency_change(&after, false).unwrap())
            .unwrap();
        let relaxed = crate::grading::resource_routing::evaluate_live_route(
            &store,
            &ResourceRoutingRequest {
                difficulty: TaskDifficulty::L2,
                policy: RoutingPolicy::Auto,
                urgency: TaskUrgency::Interactive,
                budget: unbounded,
                ..ResourceRoutingRequest::default()
            },
            super::now_ms(),
        )
        .unwrap();
        assert_eq!(
            relaxed.selected.as_ref().unwrap().summary.preset_id,
            "cheap-slow"
        );
    }
}
