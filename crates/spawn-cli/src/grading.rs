//! `spawn grade`: the grading catalog (docs/agent-grading.md).
//!
//! A person (the owner's login) registers each graded preset a task may be
//! routed to, onboards it with the offline exam suite (`evals/onboarding/`),
//! locks or unlocks its grade, enables or disables it, and runs calibration
//! over its recent outcomes. Every change is one `grading.recorded` event
//! (`spawn_grading_record`). The rules are `spawn_core::grading`'s; routing
//! a task to a preset happens in `spawn task assign` and `spawn task
//! reject` (crate::missions).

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
use spawn_postgres::{ModelPrice, PostgresStore};

use crate::model_prices::{Prices, declaration};
use crate::{Flags, open_store};

pub(crate) mod resource_routing;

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
       topdown-l3-fable on claude / claude-fable-5-2, and locked l2 mainline preset
       topdown-l2-neon on agy / gemini-pro-orchestrator-neon; --with-l1 also seeds and
       onboards l1 mechanical-offload preset topdown-l1-mechanical on deepseek-v4 or
       --l1-model, leaving existing presets untouched)
  spawn grade status [--json]
      (read-only catalog and PV5 28-day calibration window readiness status: presets with
       routing_grade, profile, driver, tier_role and reprobe_due, profiles, and
       calibration_window with samples_collected, window_days_elapsed, min_window_days (28),
       min_samples, ready_to_calibrate and per-tier sample counts l1/l2/l3)
  spawn grade route [--input <snapshot.json>] [--policy auto|subscription-first|quality-first|speed-first]
                    [--difficulty l1|l2|l3 | --brief <text>] [--rework <n>]
                    [--lock-preset <id> | --lock-model <label> | --lock-engine <name> | --lock-node <name>]
                    [--budget-usd <usd>] [--subscription-only] [--data-scope public|internal|confidential|local_only]
                    [--require-cap <tags>] [--min-context <tokens>] [--min-mem-mb <mb>]
                    [--max-queue-secs <s>] [--require-free-slot] [--quota-ttl-secs <s>] [--require-fresh-quota] [--json]
      (deterministic execution resource selection over catalog, nodes, cooldowns, and peer evidence,
       with selected rationale, ranked alternatives, and hard-filter rejection reasons)
  spawn grade replay [--policy auto|subscription-first|quality-first|speed-first] [--input <sanitized.json>] [--json]
      (compare resource routing against baseline over sanitized historical episodes, reporting
       first-pass rate, delivery time quantiles, incremental spend, sample coverage, and isolated
       counterfactual estimates)";

/// The onboarding suite's place in a Spawn tree.
const SUITE: &str = "evals/onboarding";

/// The longest one exam check may run.
const CASE_TIMEOUT: Duration = Duration::from_secs(30);

/// `spawn grade ...`
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some((verb, rest)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "list" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            only(&flags, &[])?;
            let catalog = open_store()?
                .grading_catalog()
                .map_err(|error| error.to_string())?;
            if flags.switch("json") {
                print(&json!(catalog));
            } else {
                println!("{}", table(&catalog));
            }
        }
        "calibrate" => {
            let flags = Flags::parse_with_switches(rest, &["json", "apply"])?;
            only(&flags, &[])?;
            let store = open_store()?;
            let decided = calibrate(&store, flags.switch("apply"))?;
            if flags.switch("json") {
                print(&decided);
            } else {
                for line in decided.as_array().into_iter().flatten() {
                    println!("{}", calibration_line(line));
                }
            }
            if flags.switch("apply") {
                warn_if_default_uncovered(&store);
            }
        }
        "upkeep" => upkeep_command(rest)?,
        "init-topdown" => init_topdown_command(rest)?,
        "status" => status_command(rest)?,
        "route" => resource_routing::route_command(rest)?,
        "replay" => resource_routing::replay_command(rest)?,
        "exam" => {
            let flags = Flags::parse(rest)?;
            only(&flags, &["workspaces", "suite"])?;
            let suite = PathBuf::from(flags.get("suite").unwrap_or_else(|| SUITE.to_string()));
            let workspaces = PathBuf::from(flags.required("workspaces")?);
            print(&exam(&suite, &workspaces, CASE_TIMEOUT)?);
        }
        verb @ ("register" | "onboard" | "lock-grade" | "unlock-grade" | "enable" | "disable") => {
            record_command(verb, rest)?;
        }
        other => return Err(format!("unknown grade command {other}\n{USAGE}")),
    }
    Ok(0)
}

/// Handles `spawn grade register|onboard|lock-grade|unlock-grade|enable|disable`.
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
    let record = if verb == "register" {
        registered(preset_id, &flags)?
    } else {
        let catalog = store.grading_catalog().map_err(|e| e.to_string())?;
        let preset = catalog
            .iter()
            .find(|p| p.preset_id == *preset_id)
            .ok_or_else(|| format!("preset {preset_id} is not in the grading catalog"))?;
        match verb {
            "onboard" => {
                only(&flags, &["results"])?;
                let path = flags.required("results")?;
                let text = std::fs::read_to_string(&path)
                    .map_err(|error| format!("read {path}: {error}"))?;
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
            .map_err(|e| e.to_string())?
            .0
            .ok_or("missing registration event")?
    } else {
        store.grading_record(&record).map_err(|e| e.to_string())?
    };
    let mut answer = record;
    if let Some(map) = answer.as_object_mut() {
        map.insert("event".to_string(), json!(event));
    }
    print(&answer);
    if matches!(verb, "disable" | "unlock-grade" | "onboard") {
        warn_if_default_uncovered(&store);
    }
    Ok(())
}

/// `spawn grade upkeep [--apply] [--json]`.
fn upkeep_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["json", "apply"])?;
    only(&flags, &[])?;
    let store = open_store()?;
    let report = upkeep(
        &store,
        flags.switch("apply"),
        now_ms(),
        reprobe_interval_ms(),
    )?;
    if flags.switch("json") {
        print(&report);
    } else {
        for line in report["calibration"].as_array().into_iter().flatten() {
            println!("{}", calibration_line(line));
        }
        println!(
            "{}",
            upkeep_line(&report).unwrap_or_else(|| "grading upkeep: nothing due".to_string())
        );
    }
    if flags.switch("apply") {
        warn_if_default_uncovered(&store);
    }
    Ok(())
}

/// `spawn grade status [--json]`.
fn status_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["json"])?;
    only(&flags, &[])?;
    let store = open_store()?;
    let report = status(&store, now_ms(), reprobe_interval_ms())?;
    if flags.switch("json") {
        print(&report);
    } else {
        println!("{}", status_text(&report));
    }
    Ok(())
}

/// Read-only grading catalog and PV5 28-day calibration window readiness snapshot.
pub(crate) fn status(
    store: &PostgresStore,
    now_ms: i64,
    interval_ms: i64,
) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(|error| error.to_string())?;
    let activity = store
        .grading_activity()
        .map_err(|error| error.to_string())?;
    let samples = store
        .grading_pv5_samples()
        .map_err(|error| error.to_string())?;
    let friction = system_friction(store, &catalog)?;
    Ok(api_catalog_with_samples(
        &catalog,
        &activity,
        &samples,
        &friction,
        now_ms,
        interval_ms,
    ))
}

/// The fleet's system friction book (objective 680), read from the record
/// at or after the catalog's earliest calibration window start: what the
/// system cost, beside what the agents' own book says and never mixed into
/// it. A catalog with no routable preset names no window, so nothing is
/// read and the book is empty.
pub(crate) fn system_friction(
    store: &PostgresStore,
    catalog: &[GradedPreset],
) -> Result<FrictionSummary, String> {
    let Some(since) = catalog
        .iter()
        .filter(|preset| preset.is_routable())
        .map(|preset| preset.window_start_ms)
        .min()
    else {
        return Ok(FrictionSummary::default());
    };
    let frictions = store
        .grading_frictions(since)
        .map_err(|error| error.to_string())?;
    let judged = store
        .grading_judged_tasks(since)
        .map_err(|error| error.to_string())?;
    Ok(FrictionSummary::from_incidents(
        frictions
            .iter()
            .map(|row| (row.task_id, row.incident, row.judged)),
        judged,
        FRICTION_TOP_N,
    ))
}

fn validate_init_topdown_flags(rest: &[String]) -> Result<(bool, Option<String>), String> {
    let flags = Flags::parse_with_switches(rest, &["with-l1", "json"])?;
    only(&flags, &["l1-model"])?;
    let with_l1 = flags.switch("with-l1");
    let l1_model = flags.get("l1-model");
    if l1_model.is_some() && !with_l1 {
        return Err("--l1-model requires --with-l1".to_string());
    }
    if let Some(label) = l1_model.as_deref()
        && !spawn_core::command::is_model_label(label)
    {
        return Err(format!(
            "--l1-model {label:?} is not a model label: 1 to 128 letters, digits, '.', '-', '_', ':' or '/', not starting with '-'"
        ));
    }
    Ok((with_l1, l1_model))
}

/// `spawn grade init-topdown [--with-l1] [--l1-model <label>] [--json]`.
fn init_topdown_command(rest: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(rest, &["with-l1", "json"])?;
    let (with_l1, l1_model) = validate_init_topdown_flags(rest)?;
    let store = open_store()?;
    let answer = init_topdown(&store, with_l1, l1_model.as_deref())?;
    if flags.switch("json") {
        print(&answer);
    } else {
        println!("{}", init_topdown_summary(&answer));
    }
    Ok(())
}

/// Idempotently seed the top-down 3-tier default presets (`T3` Fable 5.2,
/// `T2` Neon mainline, and optional `T1` mechanical offload).
pub(crate) fn init_topdown(
    store: &PostgresStore,
    with_l1: bool,
    l1_model: Option<&str>,
) -> Result<Value, String> {
    if let Some(label) = l1_model
        && !spawn_core::command::is_model_label(label)
    {
        return Err(format!(
            "--l1-model {label:?} is not a model label: 1 to 128 letters, digits, '.', '-', '_', ':' or '/', not starting with '-'"
        ));
    }
    let existing = store.grading_catalog().map_err(|error| error.to_string())?;
    let specs = topdown_default_stack(with_l1, l1_model);
    let prices = Prices::from_env()?;
    let present = |id: &str| existing.iter().any(|preset| preset.preset_id == id);
    let lookup = |model: &str, record: Option<&Value>| {
        store
            .cost_price(prices.as_value(), model, &ModelPrice::Lookup {}, record)
            .map_err(|e| e.to_string())
    };
    // Reject an unknown optional model before seeding either built-in tier.
    if let Some(l1) = specs
        .iter()
        .find(|s| s.preset_id == spawn_core::grading::TOPDOWN_L1_PRESET_ID)
        && !present(l1.preset_id)
    {
        lookup(&l1.model_label, None)?;
    }
    let mut created = Vec::new();
    let mut already_present = Vec::new();

    for spec in specs {
        if present(spec.preset_id) {
            already_present.push(json!({
                "preset_id": spec.preset_id,
                "tier": spec.tier.as_str(),
            }));
            continue;
        }
        let reg = json!({
            "type": "preset.registered",
            "preset_id": spec.preset_id,
            "engine_label": spec.engine_label,
            "model_label": spec.model_label,
            "model_profile": spec.model_profile,
            "cost_rank": spec.cost_rank,
            "execution_profile": spec.execution_profile,
        });
        lookup(&spec.model_label, Some(&reg))?;
        let find_preset = || -> Result<GradedPreset, String> {
            store
                .grading_catalog()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|preset| preset.preset_id == spec.preset_id)
                .ok_or_else(|| {
                    format!("preset {} missing right after registration", spec.preset_id)
                })
        };
        let registered_preset = find_preset()?;
        if spec.lock_initial_grade {
            let locked_record = grade_locked(&registered_preset, Some(spec.initial_grade))?;
            store
                .grading_record(&locked_record)
                .map_err(|error| error.to_string())?;
            let after_lock = find_preset()?;
            let enabled_record = state_change(&after_lock, true)?;
            store
                .grading_record(&enabled_record)
                .map_err(|error| error.to_string())?;
        } else {
            let seed_results = json!({
                "suite": "topdown-seed",
                "cases": [{
                    "case_id": "l1-seed",
                    "grade": spec.initial_grade.as_str(),
                    "passed": true,
                }],
            })
            .to_string();
            let onboard_record = onboarded(&registered_preset, &seed_results)?;
            store
                .grading_record(&onboard_record)
                .map_err(|error| error.to_string())?;
        }
        created.push(json!({
            "preset_id": spec.preset_id,
            "tier": spec.tier.as_str(),
            "grade": spec.initial_grade,
            "locked": spec.lock_initial_grade,
            "engine_label": spec.engine_label,
            "model_label": spec.model_label,
            "model_profile": spec.model_profile,
            "execution_profile": spec.execution_profile,
        }));
    }

    let catalog = store.grading_catalog().map_err(|error| error.to_string())?;
    Ok(json!({
        "stack": "top-down-3-tier",
        "with_l1": with_l1,
        "created": created,
        "already_present": already_present,
        "catalog": catalog,
    }))
}

fn init_topdown_summary(answer: &Value) -> String {
    let created = answer["created"].as_array().map_or(0, Vec::len);
    let skipped = answer["already_present"].as_array().map_or(0, Vec::len);
    format!(
        "top-down catalog initialized (created {created}, already present {skipped}, with_l1={})",
        answer["with_l1"].as_bool().unwrap_or(false)
    )
}

fn print(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

/// Refuse any flag not in `allowed`.
fn only(flags: &Flags, allowed: &[&str]) -> Result<(), String> {
    match flags.names().find(|name| !allowed.contains(name)) {
        Some(other) => Err(format!("unknown flag --{other}\n{USAGE}")),
        None => Ok(()),
    }
}

/// Say on stderr when the catalog holds presets but none routable is
/// graded for the default difficulty: unflagged assignments then fall back
/// to `--model default` (crate::missions `placement`), which an operator
/// should notice without the fleet stopping.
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

/// The `preset.registered` record `spawn grade register` asks for.
fn registered(preset_id: &str, flags: &Flags) -> Result<Value, String> {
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
    let engine_label = flags.required("engine-label")?;
    let model_label = flags.required("model-label")?;
    if !spawn_core::command::is_model_label(&model_label) {
        return Err(format!(
            "--model-label {model_label:?} is not a model label: 1 to 128 letters, digits, '.', '-', '_', ':' or '/', not starting with '-'"
        ));
    }
    let rank_text = flags.required("cost-rank")?;
    let cost_rank: u32 = rank_text
        .parse()
        .ok()
        .filter(|rank| *rank <= 1_000_000)
        .ok_or_else(|| {
            format!("--cost-rank is a whole number from 0 to 1000000, not {rank_text}")
        })?;
    let (model_profile, execution_profile) = registered_profile(
        flags.get("model-profile").as_deref(),
        flags.get("execution-profile").as_deref(),
    )?;
    let mut record = json!({"type": "preset.registered", "preset_id": preset_id,
                            "engine_label": engine_label, "model_label": model_label,
                            "model_profile": model_profile, "cost_rank": cost_rank});
    // Phase 2: named only when it is one, so a phase-1 registration's
    // record is as it was.
    if let Some(profile) = execution_profile {
        record["execution_profile"] = json!(profile);
    }
    Ok(record)
}

/// Exam results as a file holds them: `{suite, cases: [...]}` (what
/// `spawn grade exam` prints) or the bare list of cases.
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

/// The `preset.onboarded` record exam results `text` decide for `preset`
/// ([`evaluate_onboarding`]). A preset disabled with a grade (by a person
/// or by calibration) is enabled first: onboarding never overrides that.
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
        Err(error) => {
            return Err(format!(
                "exam results are {{suite, cases: [{{case_id, grade, passed}}...]}} or that list: {error}"
            ));
        }
    };
    let mut seen = std::collections::BTreeSet::new();
    if let Some(case) = cases
        .iter()
        .find(|case| !seen.insert(case.case_id.as_str()))
    {
        return Err(format!("exam case {} is named twice", case.case_id));
    }
    let verdict = evaluate_onboarding(&cases);
    Ok(
        json!({"type": "preset.onboarded", "preset_id": preset.preset_id,
              "from_state": preset.state, "to_state": verdict.state,
              "to_grade": verdict.onboarded_grade,
              "passed": verdict.passed, "total": verdict.total,
              "failed_cases": verdict.failed_cases,
              "suite": suite.unwrap_or_else(|| SUITE.to_string())}),
    )
}

/// The `preset.grade_locked` record that locks `preset` at `grade`, or
/// unlocks it (none). Unlocking the only grade of a routed preset leaves
/// it unexamined.
fn grade_locked(preset: &GradedPreset, grade: Option<SkillGrade>) -> Result<Value, String> {
    if grade == preset.locked_grade {
        return Err(match grade {
            Some(grade) => format!(
                "preset {} has locked grade {grade} already",
                preset.preset_id
            ),
            None => format!("preset {} has no locked grade", preset.preset_id),
        });
    }
    let to_state =
        if grade.is_none() && preset.calibrated_grade.is_none() && preset.state.is_routable() {
            PresetState::Unexamined
        } else {
            preset.state
        };
    Ok(
        json!({"type": "preset.grade_locked", "preset_id": preset.preset_id,
              "from_grade": preset.locked_grade, "to_grade": grade,
              "from_state": preset.state, "to_state": to_state}),
    )
}

/// The `preset.state_changed` record that enables or disables `preset`.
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
        json!({"type": "preset.state_changed", "preset_id": preset.preset_id,
              "from_state": preset.state, "to_state": to}),
    )
}

/// Calibrate every preset in the catalog: its decision and the window it
/// read; with `apply`, each decision that is not a hold recorded
/// (`preset.regraded`). A refusal part way names the presets already
/// recorded.
fn calibrate(store: &PostgresStore, apply: bool) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(|error| error.to_string())?;
    let mut decided = Vec::new();
    let mut recorded: Vec<&str> = Vec::new();
    for preset in &catalog {
        let outcomes = match preset.calibrated_grade {
            Some(grade) if preset.locked_grade.is_none() && preset.state.is_routable() => store
                .grading_outcomes(
                    &preset.preset_id,
                    grade.difficulty(),
                    preset.window_start_ms,
                )
                .map_err(|error| error.to_string())?,
            _ => Vec::new(),
        };
        let decision = calibrate_preset(preset, &outcomes);
        let event = match (&decision, apply) {
            (CalibrationDecision::Hold { .. }, _) | (_, false) => None,
            (decision, true) => Some(
                store
                    .grading_record(&regraded_record(preset, decision))
                    .map_err(|error| {
                        format!(
                            "calibration stopped at preset {}: {error} (recorded before it: {})",
                            preset.preset_id,
                            if recorded.is_empty() {
                                "none".to_string()
                            } else {
                                recorded.join(", ")
                            }
                        )
                    })?,
            ),
        };
        if event.is_some() {
            recorded.push(&preset.preset_id);
        }
        let mut line = json!({"preset_id": preset.preset_id,
                              "window": outcomes.len(), "applied": event.is_some(),
                              "event": event});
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

/// The `preset.regraded` record of a calibration decision (never a hold).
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
    json!({"type": "preset.regraded", "preset_id": preset.preset_id, "decision": name,
           "from_grade": from_grade, "to_grade": to_grade, "from_state": preset.state,
           "to_state": to_state, "first_pass": first_pass, "total": total})
}

fn calibration_line(line: &Value) -> String {
    let text = |key: &str| line[key].as_str().unwrap_or("-").to_string();
    let detail = match line["decision"].as_str() {
        Some("hold") => format!("hold ({})", text("reason")),
        Some(decision) => format!(
            "{decision} {} -> {} ({}/{} first pass){}",
            text("from_grade"),
            if decision == "disable" {
                "off".to_string()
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

/// This host's clock in epoch milliseconds.
pub(crate) fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// The anti-starvation re-probe's interval (`SPAWN_GRADING_REPROBE_SECS`,
/// whole seconds, default off [`i64::MAX`]; `0`: never), in ms, and the
/// warning a setting that is no whole number of seconds gets.
fn reprobe_interval_from(text: Option<&str>) -> (i64, Option<String>) {
    let Some(text) = text else {
        return (i64::MAX, None);
    };
    match text.trim().parse::<u64>() {
        Ok(0) => (i64::MAX, None),
        Ok(secs) => (
            i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX),
            None,
        ),
        Err(_) => (
            i64::MAX,
            Some(format!(
                "SPAWN_GRADING_REPROBE_SECS: {text:?} is not a whole number of seconds; keeping re-probe off"
            )),
        ),
    }
}

/// [`reprobe_interval_from`] the environment, saying on stderr (once a
/// process) when the setting is no whole number of seconds (the default is
/// used), as the loop says of `SPAWN_GRADING_UPKEEP_SECS`.
pub(crate) fn reprobe_interval_ms() -> i64 {
    // Once a process: `spawn serve` reads it on every `/api/grading`.
    static WARNED: std::sync::Once = std::sync::Once::new();
    let (ms, warning) =
        reprobe_interval_from(crate::config::env_value("SPAWN_GRADING_REPROBE_SECS").as_deref());
    if let Some(warning) = warning {
        WARNED.call_once(|| eprintln!("spawn: agent grading: {warning}"));
    }
    ms
}

/// What `task.assigned` records of the difficulty classifier
/// (`classification`): its decision, its rules and their evidence, the
/// line a person reads, and the difficulty the task was routed at when
/// the catalog could not take the classified one.
pub(crate) fn classification_record(
    classified: &DifficultyClassification,
    decision: &RoutingDecision,
) -> Value {
    let mut record = json!(classified);
    record["rationale"] = json!(classified.rationale());
    if decision.difficulty != classified.difficulty {
        record["routed_at"] = json!(decision.difficulty);
    }
    record
}

/// The step-up a gate's verdict on `task` gives its rework, if any: only a
/// quality rejection ([`is_quality_rejection`], `rejected`) of a task
/// routed through the catalog whose stepped-up difficulty its preset no
/// longer takes, judged in a state a gate judges (`reported`, or
/// `accepted` before its gate). The same rule as `spawn task reject`
/// (crate::missions `quality_reroute`); the integrator records it in the
/// verdict's own statement.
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

/// The fleet loop's grading upkeep (`SPAWN_GRADING_UPKEEP_SECS`): on its
/// own clock, [`upkeep`] with `--apply`. Bounded: one run a period, each a
/// read of the catalog and one window per routed preset, and at most one
/// record per preset; idempotent: a regraded preset's window starts afresh,
/// so the next run holds it, and a re-probe is a fact of the tasks, not a
/// record. A failed run is tried again a minute later; it never fails a
/// pass.
pub(crate) struct Upkeep {
    /// The period, in ms; `0`: never.
    every_ms: i64,
    /// When the next run is due.
    due_ms: i64,
}

/// The default period of the grading upkeep: 6 hours.
pub(crate) const UPKEEP_EVERY_SECS: u64 = 6 * 60 * 60;

/// The retry of a failed upkeep run.
const UPKEEP_RETRY_MS: i64 = 60_000;

impl Upkeep {
    /// The upkeep `text` (`SPAWN_GRADING_UPKEEP_SECS`) sets, first due at
    /// `now_ms`, and the warning a setting that is no whole number of
    /// seconds gets.
    pub(crate) fn from_setting(text: Option<&str>, now_ms: i64) -> (Self, Option<String>) {
        let (secs, warning) = match text.map(|text| (text, text.trim().parse::<u64>())) {
            None => (UPKEEP_EVERY_SECS, None),
            Some((_, Ok(secs))) => (secs, None),
            Some((text, Err(_))) => (
                UPKEEP_EVERY_SECS,
                Some(format!(
                    "SPAWN_GRADING_UPKEEP_SECS: {text:?} is not a whole number of seconds; \
                     using {UPKEEP_EVERY_SECS}"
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

    /// [`Self::from_setting`] the environment.
    pub(crate) fn from_env() -> (Self, Option<String>) {
        Self::from_setting(
            crate::config::env_value("SPAWN_GRADING_UPKEEP_SECS").as_deref(),
            now_ms(),
        )
    }

    /// Whether a run is due at `now_ms`.
    pub(crate) fn due(&self, now_ms: i64) -> bool {
        self.every_ms > 0 && now_ms >= self.due_ms
    }

    /// Run [`upkeep`] when due: its line when it changed something or
    /// found a preset due a re-probe, none otherwise.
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
            Err(error) => {
                self.due_ms = now_ms.saturating_add(UPKEEP_RETRY_MS.min(self.every_ms));
                Err(format!("grading upkeep: {error}"))
            }
        }
    }
}

/// Calibrate the catalog (recording each decision with `apply`) and list
/// the presets due a re-probe at `now_ms` after it
/// (`spawn_core::grading::reprobe_plan`): `{calibration, reprobe_due,
/// uncovered}`, `uncovered` true when the catalog holds presets but none
/// routable is graded for the default difficulty. An empty catalog is one
/// read.
pub(crate) fn upkeep(
    store: &PostgresStore,
    apply: bool,
    now_ms: i64,
    interval_ms: i64,
) -> Result<Value, String> {
    let catalog = store.grading_catalog().map_err(|error| error.to_string())?;
    if catalog.is_empty() {
        return Ok(json!({"calibration": [], "reprobe_due": [], "uncovered": false}));
    }
    let calibration = calibrate(store, apply)?;
    let catalog = if apply {
        store.grading_catalog().map_err(|error| error.to_string())?
    } else {
        catalog
    };
    let activity = store
        .grading_activity()
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "calibration": calibration,
        "reprobe_due": reprobe_plan(&catalog, &activity, now_ms, interval_ms),
        "uncovered": !catalog_covers(&catalog, TaskDifficulty::default()),
    }))
}

/// One line of an [`upkeep`] report: what calibration applied, the presets
/// due a re-probe and an uncovered default; none when it says nothing.
fn upkeep_line(report: &Value) -> Option<String> {
    let applied: Vec<String> = report["calibration"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|line| line["applied"] == json!(true))
        .map(calibration_line)
        .collect();
    let due: Vec<&str> = report["reprobe_due"]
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

/// The catalog as `/api/grading` answers it: `{presets, profiles,
/// calibration_window}`, each preset as [`GradedPreset`] serializes (so every
/// phase-1 field is there as it was) with `routing_grade`, `profile` (its
/// [`GradedPreset::profile_name`]), `driver` and `label_only` (its
/// [`GradedPreset::driver_id`]: the engine its worker runs, and whether its
/// labels are for people only), `tier_role` and `reprobe_due` at `now_ms`;
/// every profile name the catalog runs as, sorted, once; and strictly additive
/// read-only PV5 28-day calibration window readiness metrics.
#[cfg(test)]
pub(crate) fn api_catalog(
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    now_ms: i64,
    interval_ms: i64,
) -> Value {
    api_catalog_with_samples(
        catalog,
        activity,
        &[],
        &FrictionSummary::default(),
        now_ms,
        interval_ms,
    )
}

/// [`api_catalog`] populated with persisted PV5 window outcome summaries from
/// `mission_tasks` and the fleet's system friction book (objective 680).
pub(crate) fn api_catalog_with_samples(
    catalog: &[GradedPreset],
    activity: &[PresetActivity],
    samples: &[Pv5SampleSummary],
    friction: &FrictionSummary,
    now_ms: i64,
    interval_ms: i64,
) -> Value {
    let presets: Vec<Value> = catalog
        .iter()
        .map(|preset| {
            let mut value = json!(preset);
            value["routing_grade"] = json!(preset.routing_grade());
            value["profile"] = json!(preset.profile_name());
            let driver = preset.driver_id();
            value["driver"] = json!(driver.driver);
            value["label_only"] = json!(driver.label_only);
            value["tier_role"] = json!(tier_role(preset.routing_grade()));
            value["reprobe_due"] = json!(spawn_core::grading::reprobe_due(
                preset,
                activity,
                now_ms,
                interval_ms
            ));
            value
        })
        .collect();
    let profiles: std::collections::BTreeSet<&str> =
        catalog.iter().map(GradedPreset::profile_name).collect();
    let calibration_window = evaluate_pv5_window(catalog, samples, now_ms);
    json!({
        "presets": presets,
        "profiles": profiles,
        "calibration_window": calibration_window,
        // Objective 680: the system's own book, strictly additive and never
        // folded into a preset's grade or calibration window.
        "system_friction": friction_json(friction),
    })
}

/// A [`FrictionSummary`] as `/api/grading` and `spawn grade status --json`
/// publish it: the tax (affected judged tasks over judged tasks, in
/// thousandths as a ratio), what it cost, and its Top-N buckets.
fn friction_json(friction: &FrictionSummary) -> Value {
    let top: Vec<Value> = friction
        .top
        .iter()
        .map(|total| {
            json!({
                "bucket": total.bucket.as_str(),
                "incidents": total.incidents,
                "affected_tasks": total.affected_tasks,
                "wasted_secs": total.wasted_secs,
            })
        })
        .collect();
    json!({
        "incidents": friction.incidents,
        "affected_tasks": friction.affected_tasks,
        "judged_affected_tasks": friction.judged_affected_tasks,
        "wasted_secs": friction.wasted_secs,
        "judged_tasks": friction.judged_tasks,
        "tax": friction
            .tax_milli()
            .map_or(Value::Null, |milli| json!(f64::from(i32::try_from(milli).unwrap_or(0)) / 1000.0)),
        "top": top,
    })
}

/// The system friction book in words, the same numbers `--json` carries:
/// "system friction: tax 33.3% of 3 judged tasks; 2 incident(s) hit 1
/// task(s), 40 s wasted; top: controller host fault 2".
fn friction_text(friction: &Value) -> String {
    let count = |key: &str| friction[key].as_u64().unwrap_or(0);
    let tax = friction["tax"].as_f64().map_or_else(
        || "no judged task".to_string(),
        |tax| {
            format!(
                "{:.1}% of {} judged tasks",
                tax * 100.0,
                count("judged_tasks")
            )
        },
    );
    let top: Vec<String> = friction["top"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|total| {
            format!(
                "{} {}",
                total["bucket"].as_str().unwrap_or("?").replace('_', " "),
                total["incidents"].as_u64().unwrap_or(0)
            )
        })
        .collect();
    format!(
        "system friction: tax {tax}; {} incident(s) hit {} task(s), {} s wasted{}",
        count("incidents"),
        count("affected_tasks"),
        count("wasted_secs"),
        if top.is_empty() {
            String::new()
        } else {
            format!("; top: {}", top.join(", "))
        }
    )
}

/// Human-readable formatting of `spawn grade status`.
fn status_text(report: &Value) -> String {
    let window = &report["calibration_window"];
    let ready = if window["ready_to_calibrate"] == json!(true) {
        "ready"
    } else {
        "not ready"
    };
    let days = window["window_days_elapsed"].as_u64().unwrap_or(0);
    let min_days = window["min_window_days"].as_u64().unwrap_or(28);
    let samples = window["samples_collected"].as_u64().unwrap_or(0);
    let min_samples = window["min_samples"].as_u64().unwrap_or(5);
    let tiers = &window["tier_samples"];
    let l1 = tiers["l1"].as_u64().unwrap_or(0);
    let l2 = tiers["l2"].as_u64().unwrap_or(0);
    let l3 = tiers["l3"].as_u64().unwrap_or(0);
    let presets = report["presets"].as_array().map_or(0, Vec::len);
    let profiles: Vec<&str> = report["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut lines = vec![
        format!(
            "grading catalog: {presets} preset(s), profiles: {}",
            if profiles.is_empty() {
                "-".to_string()
            } else {
                profiles.join(", ")
            }
        ),
        format!(
            "pv5 calibration window: {ready} ({days}/{min_days} days elapsed, \
             {samples}/{min_samples} samples collected; tiers: l1={l1} l2={l2} l3={l3})"
        ),
        friction_text(&report["system_friction"]),
    ];
    for entry in window["per_preset"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  {:<24} {:<2} ({:<18}) {}/{} first_pass",
            entry["preset_id"].as_str().unwrap_or("-"),
            entry["difficulty"].as_str().unwrap_or("-"),
            entry["tier_role"].as_str().unwrap_or("-"),
            entry["first_pass"].as_u64().unwrap_or(0),
            entry["total"].as_u64().unwrap_or(0),
        ));
    }
    lines.join("\n")
}

/// The catalog as a table.
fn table(catalog: &[GradedPreset]) -> String {
    let grade = |grade: Option<SkillGrade>| grade.map_or("-", SkillGrade::as_str);
    let mut lines = vec![format!(
        "{:<24} {:<10} {:<7} {:<16} {:>4} {:<5} {:<5} {:<5} {:<5} {}",
        "PRESET",
        "STATE",
        "MODEL",
        "PROFILE",
        "COST",
        "ONB",
        "CAL",
        "LOCK",
        "ROUTE",
        "ENGINE/MODEL LABEL"
    )];
    for p in catalog {
        lines.push(format!(
            "{:<24} {:<10} {:<7} {:<16} {:>4} {:<5} {:<5} {:<5} {:<5} {}/{}",
            p.preset_id,
            p.state.as_str(),
            p.model_profile.as_str(),
            p.profile_name(),
            p.cost_rank,
            grade(p.onboarded_grade),
            grade(p.calibrated_grade),
            grade(p.locked_grade),
            grade(p.routing_grade()),
            p.engine_label,
            p.model_label
        ));
    }
    if catalog.is_empty() {
        lines.push("(no presets: spawn task assign keeps its --model behaviour)".to_string());
    }
    lines.join("\n")
}

/// The onboarding suite's cases: each directory of `suite` named
/// `l<n>-<name>` holding a `check.sh`, by name, with the grade it
/// examines.
fn exam_cases(suite: &Path) -> Result<Vec<(String, SkillGrade, PathBuf)>, String> {
    let entries =
        std::fs::read_dir(suite).map_err(|error| format!("read {}: {error}", suite.display()))?;
    let mut cases = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        let check = entry.path().join("check.sh");
        let Some(grade) = name.split('-').next().and_then(SkillGrade::parse) else {
            continue;
        };
        if check.is_file() {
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

/// Run one check, `sh <check> <workspace>`, in a bare environment, in a
/// process group of its own, for at most `timeout`: its exit code, or why
/// it has none (a signal, the time limit). The whole group is killed when
/// it ends however it ends, so nothing a candidate's script started
/// outlives the case.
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
        .map_err(|error| format!("run {}: {error}", check.display()))?;
    let group = rustix::process::Pid::from_child(&child);
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                break Err(format!("ran past {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => break Err(format!("wait: {error}")),
        }
    };
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
    ended?.code().ok_or_else(|| "ended by a signal".to_string())
}

/// Run every case of `suite` against `workspaces/<case_id>`, each check at
/// most `timeout` ([`run_check`]): exit 0 passes, 1 fails. Anything else (2,
/// the checks' harness fault; a signal; the time limit) is a harness fault,
/// not the preset's: the exam stops with an error and grades nothing.
/// Prints `{suite, cases: [{case_id, grade, passed, exit_code}]}`.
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
        results.push(json!({"case_id": case_id, "grade": grade, "passed": passed,
                            "exit_code": code}));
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
        let api = api_catalog_with_samples(
            &[l2.clone(), oc],
            &[],
            &samples,
            &friction,
            29 * spawn_core::grading::PV5_DAY_MS,
            1_000,
        );
        assert_eq!(
            (
                &api["presets"][0]["tier_role"],
                &api["presets"][0]["profile"],
                &api["presets"][1]["label_only"],
                &api["system_friction"]["tax"],
                &api["calibration_window"]["ready_to_calibrate"]
            ),
            (
                &json!("mainline"),
                &json!("opus-max"),
                &json!(true),
                &json!(0.5),
                &json!(true)
            )
        );
        assert!(status_text(&api).contains("system friction: tax 50.0%"));
        let classified = spawn_core::grading::classify_difficulty("Fix the authentication bypass");
        let dec = spawn_core::grading::route_preset(TaskDifficulty::L2, 0, None, &[l2]).unwrap();
        assert_eq!(
            classification_record(&classified, &dec)["difficulty"],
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
}
