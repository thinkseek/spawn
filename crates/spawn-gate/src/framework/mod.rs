//! Dynamic Gate Runtime Kernel (Wave 4 Track 4B).
//!
//! This module is the self-contained home of the dynamic pipeline framework:
//!
//! * [`ir`] — the versioned canonical Pipeline IR v1 and strict parser;
//! * [`trust`] — the monotonic platform/project two-layer trust overlay;
//! * [`policy`] — the five composable policy combinators and verdicts;
//! * [`plugin`] — the hot-reload plugin registry and stage executor seam;
//! * [`dag`] — glob matching, topological waves, cache keys, aggregation.
//!
//! The CLI entry points [`cmd_pipeline_plan`] and [`cmd_pipeline_run`] are
//! wired into `src/main.rs` as `spawn-gate pipeline-plan` and
//! `spawn-gate pipeline-run`. All framework logic is library code; only this
//! facade touches the process environment and the filesystem boundary.

pub mod dag;
pub mod ir;
pub mod plugin;
pub mod policy;
pub mod trust;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

pub use dag::{
    AttemptRecord, PipelineOverall, PipelinePlan, PipelineRunOutcome, PlanPlugin, PlanStage,
    StageCounts, StageMetric, StageRecord, StageStatus, build_plan, compute_waves, glob_match,
    load_changed_nul, run_pipeline,
};
pub use ir::{
    Concurrency, GatePipelineIr, IrError, MetricOp, PluginDefIr, PluginKind, PolicyCombinatorIr,
    SandboxLevel, StageActionIr, StageDefIr, StageKind, TrustFloorIr, parse_pipeline_ir,
    parse_pipeline_ir_file,
};
pub use plugin::{
    LoadedPlugin, PluginError, PluginRegistry, PluginSnapshot, StageExecError, StageExecRequest,
    StageExecResult, StageExecutor, SubprocessStageExecutor, resolve_program, sha256_file,
    sha256_hex, validate_http_judge_endpoint,
};
pub use policy::{
    AttemptPlan, MetricExtract, MetricObservation, PolicyDecision, PolicyReason, StageVerdict,
    attempt_plan, evaluate_stage_policies, extract_metric, load_baseline_metrics,
};
pub use trust::{
    EffectivePipeline, EffectiveTrustFloor, PlatformTrustFloor, TrustViolation,
    merge_trust_overlay, path_covers,
};

use crate::emit::write_verdict_atomic;

/// Parsed CLI options shared by `pipeline-plan` and `pipeline-run`.
#[derive(Debug, Default)]
struct PipelineCliOpts {
    ir: Option<PathBuf>,
    trust_floor: Option<PathBuf>,
    plugin_dir: Option<PathBuf>,
    changed_nul: Option<PathBuf>,
    baseline_metrics: Option<PathBuf>,
    verdict_out: Option<PathBuf>,
}

/// Hand-rolled flag parser matching the rest of the `spawn-gate` CLI.
/// Supports both `--flag value` and `--flag=value`.
fn parse_pipeline_args(args: &[String]) -> Result<PipelineCliOpts, String> {
    const VALUE_FLAGS: &[&str] = &[
        "--ir",
        "--trust-floor",
        "--plugin-dir",
        "--changed-nul",
        "--baseline-metrics",
        "--verdict-out",
    ];

    let mut opts = PipelineCliOpts::default();
    let mut idx = 0usize;
    while idx < args.len() {
        let raw = args[idx].clone();
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (raw.clone(), None),
        };
        // Help is a valueless flag and must be intercepted before value
        // consumption.
        if flag == "--help" || flag == "-h" {
            return Err("__help__".to_string());
        }
        // Validate the flag name first: an unknown trailing flag must report
        // "unknown pipeline flag" rather than "requires a value".
        if !VALUE_FLAGS.contains(&flag.as_str()) {
            return Err(format!("unknown pipeline flag `{flag}`"));
        }
        let value = if let Some(value) = inline {
            value
        } else {
            idx += 1;
            args.get(idx)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))?
        };
        match flag.as_str() {
            "--ir" => opts.ir = Some(PathBuf::from(value)),
            "--trust-floor" => opts.trust_floor = Some(PathBuf::from(value)),
            "--plugin-dir" => opts.plugin_dir = Some(PathBuf::from(value)),
            "--changed-nul" => opts.changed_nul = Some(PathBuf::from(value)),
            "--baseline-metrics" => opts.baseline_metrics = Some(PathBuf::from(value)),
            "--verdict-out" => opts.verdict_out = Some(PathBuf::from(value)),
            _ => unreachable!("VALUE_FLAGS gate above"),
        }
        idx += 1;
    }
    Ok(opts)
}

const PIPELINE_HELP: &str = "Usage:
  spawn-gate pipeline-plan --ir <pipeline.json> [--trust-floor <platform-floor.json>] [--changed-nul <changed.nul>]
  spawn-gate pipeline-run --ir <pipeline.json> [--trust-floor <platform-floor.json>] [--plugin-dir <dir>] [--changed-nul <changed.nul>] [--baseline-metrics <baseline.json>] [--verdict-out <file>]

Exit codes: 0 passed; 1 trust/policy rejection; 2 usage/parse/setup error;
3 verdict write failure; 6 cannot-judge/host fault.";

/// Load the platform trust floor: operator file or secure built-in defaults.
fn load_platform_floor(path: Option<&Path>) -> Result<PlatformTrustFloor, String> {
    match path {
        None => Ok(PlatformTrustFloor::secure_default()),
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|err| format!("read trust-floor {}: {err}", path.display()))?;
            let floor: PlatformTrustFloor = serde_json::from_str(&text)
                .map_err(|err| format!("invalid trust-floor JSON {}: {err}", path.display()))?;
            floor
                .validate()
                .map_err(|v| format!("invalid platform trust floor: {v}"))?;
            Ok(floor)
        }
    }
}

/// Resolve the IR file to an absolute path and parse it.
fn load_ir(opts: &PipelineCliOpts) -> Result<(GatePipelineIr, PathBuf), String> {
    let ir_path = opts
        .ir
        .as_ref()
        .ok_or_else(|| "missing required --ir <pipeline.json>".to_string())?;
    let ir = parse_pipeline_ir_file(ir_path)?;
    let absolute = std::fs::canonicalize(ir_path)
        .map_err(|err| format!("canonicalize IR {}: {err}", ir_path.display()))?;
    Ok((ir, absolute))
}

/// Resolve the bwrap program for sandboxed stages: `SPAWN_GATE_BWRAP`
/// override, then the known probe locations, then bare `bwrap`.
#[allow(clippy::disallowed_methods)]
fn resolve_bwrap_program() -> PathBuf {
    if let Ok(custom) = std::env::var("SPAWN_GATE_BWRAP")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    for candidate in [
        "/home/tiger/.local/bin/bwrap",
        "/usr/local/bin/bwrap",
        "/usr/bin/bwrap",
        "/bin/bwrap",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return path;
        }
    }
    PathBuf::from("bwrap")
}

/// Resolve the operator home for sandbox path validation.
#[allow(clippy::disallowed_methods)]
fn resolve_host_home() -> PathBuf {
    std::env::var("HOME").map_or_else(|_| PathBuf::from("/tmp"), PathBuf::from)
}

/// Create a unique per-run scratch root under the system temp directory.
fn create_run_root() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root =
        std::env::temp_dir().join(format!("spawn-w4-pipeline-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&root)
        .map_err(|err| format!("create run root {}: {err}", root.display()))?;
    Ok(root)
}

/// `spawn-gate pipeline-plan`: validate the IR, merge the trust overlay, and
/// emit the deterministic execution plan as pretty JSON.
pub fn cmd_pipeline_plan(args: &[String]) -> ExitCode {
    let opts = match parse_pipeline_args(args) {
        Ok(opts) => opts,
        Err(message) if message == "__help__" => {
            println!("{PIPELINE_HELP}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("pipeline-plan: {message}");
            eprintln!("{PIPELINE_HELP}");
            return ExitCode::from(2);
        }
    };

    let (ir, _ir_absolute) = match load_ir(&opts) {
        Ok(loaded) => loaded,
        Err(message) => {
            eprintln!("pipeline-plan: {message}");
            return ExitCode::from(2);
        }
    };

    let platform = match load_platform_floor(opts.trust_floor.as_deref()) {
        Ok(floor) => floor,
        Err(message) => {
            eprintln!("pipeline-plan: {message}");
            return ExitCode::from(2);
        }
    };
    let effective = match merge_trust_overlay(&platform, &ir.trust_floor) {
        Ok(effective) => effective,
        Err(violation) => {
            eprintln!(
                "pipeline-plan: trust overlay rejected [{}]: {violation}",
                violation.code()
            );
            return ExitCode::from(1);
        }
    };

    let changed = match load_changed_nul(opts.changed_nul.as_deref()) {
        Ok(changed) => changed,
        Err(message) => {
            eprintln!("pipeline-plan: {message}");
            return ExitCode::from(2);
        }
    };

    let plan = match build_plan(&ir, &effective.floor, &changed) {
        Ok(plan) => plan,
        Err(violation) => {
            eprintln!(
                "pipeline-plan: trust floor rejected stage [{}]: {violation}",
                violation.code()
            );
            return ExitCode::from(1);
        }
    };

    match serde_json::to_string_pretty(&plan) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("pipeline-plan: failed to serialize plan: {err}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

/// Map a plugin registry load error to the CLI exit code class.
fn registry_exit_code(error: &PluginError) -> u8 {
    match error {
        // Missing/unreadable plugin directory is a setup/usage error.
        PluginError::DirectoryUnreadable { .. } => 2,
        // Confinement, execute-bit, SHA pin, and endpoint failures are
        // fail-closed trust/security rejections.
        PluginError::Escape { .. }
        | PluginError::NotFile { .. }
        | PluginError::NotExecutable { .. }
        | PluginError::ShaMismatch { .. }
        | PluginError::HttpEndpoint { .. }
        | PluginError::NotFound { .. }
        | PluginError::Reload { .. } => 1,
    }
}

/// `spawn-gate pipeline-run`: load everything, execute the DAG, print the v1
/// outcome summary, optionally atomically write the verdict JSON.
#[allow(clippy::too_many_lines)] // load → trust → registry → execute → verdict → exit mapping
pub fn cmd_pipeline_run(args: &[String]) -> ExitCode {
    let opts = match parse_pipeline_args(args) {
        Ok(opts) => opts,
        Err(message) if message == "__help__" => {
            println!("{PIPELINE_HELP}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            eprintln!("{PIPELINE_HELP}");
            return ExitCode::from(2);
        }
    };

    let (ir, ir_absolute) = match load_ir(&opts) {
        Ok(loaded) => loaded,
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            return ExitCode::from(2);
        }
    };
    let ir_dir = ir_absolute
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

    let platform = match load_platform_floor(opts.trust_floor.as_deref()) {
        Ok(floor) => floor,
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            return ExitCode::from(2);
        }
    };
    let effective = match merge_trust_overlay(&platform, &ir.trust_floor) {
        Ok(effective) => effective,
        Err(violation) => {
            eprintln!(
                "pipeline-run: trust overlay rejected [{}]: {violation}",
                violation.code()
            );
            return ExitCode::from(1);
        }
    };

    let changed = match load_changed_nul(opts.changed_nul.as_deref()) {
        Ok(changed) => changed,
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            return ExitCode::from(2);
        }
    };

    let baseline = match load_baseline_metrics(opts.baseline_metrics.as_deref()) {
        Ok(baseline) => baseline,
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            return ExitCode::from(2);
        }
    };

    let registry = match &opts.plugin_dir {
        Some(dir) => match PluginRegistry::load_from_dir(dir, &ir.plugins) {
            Ok(registry) => registry,
            Err(error) => {
                eprintln!("pipeline-run: plugin registry rejected: {error}");
                return ExitCode::from(registry_exit_code(&error));
            }
        },
        None if ir.plugins.is_empty() => PluginRegistry::empty(),
        None => {
            eprintln!("pipeline-run: --plugin-dir <dir> is required when the IR declares plugins");
            return ExitCode::from(2);
        }
    };

    let run_root = match create_run_root() {
        Ok(root) => root,
        Err(message) => {
            eprintln!("pipeline-run: {message}");
            return ExitCode::from(2);
        }
    };

    let executor = SubprocessStageExecutor::new(resolve_bwrap_program(), resolve_host_home());
    let outcome = run_pipeline(
        &ir,
        &effective.floor,
        &registry,
        &executor,
        &changed,
        &baseline,
        &ir_dir,
        &run_root,
    );

    let json = match serde_json::to_string_pretty(&outcome) {
        Ok(json) => json,
        Err(err) => {
            eprintln!("pipeline-run: failed to serialize outcome: {err}");
            let _ = std::fs::remove_dir_all(&run_root);
            return ExitCode::from(2);
        }
    };
    println!("{json}");

    if let Some(verdict_path) = &opts.verdict_out
        && let Err(err) = write_verdict_atomic(verdict_path, &json)
    {
        eprintln!(
            "pipeline-run: failed to write verdict-out {}: {err}",
            verdict_path.display()
        );
        let _ = std::fs::remove_dir_all(&run_root);
        return ExitCode::from(3);
    }

    let _ = std::fs::remove_dir_all(&run_root);

    let code = match outcome.overall {
        PipelineOverall::Passed => 0,
        PipelineOverall::Rejected => 1,
        PipelineOverall::CannotJudge => 6,
    };
    ExitCode::from(code)
}
