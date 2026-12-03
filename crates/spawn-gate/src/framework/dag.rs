//! Deterministic DAG scheduling, glob change matching, cache keys, and
//! pipeline aggregation.
//!
//! Execution model:
//!
//! * `topo_order` (validated in [`crate::framework::ir`]) is layered into
//!   topological waves; every dependency lives in an earlier wave.
//! * Within a wave, `concurrency: serial` stages run first in order;
//!   `concurrency: parallel` stages run on scoped threads against a shared
//!   [`crate::framework::plugin::StageExecutor`].
//! * A stage whose `when_changed` globs match none of the NUL-delimited
//!   changed paths is recorded [`StageStatus::SkippedUnchanged`] and does
//!   **not** block dependents.
//! * A stage whose dependency ended in a blocking status is recorded
//!   [`StageStatus::SkippedDependency`] and propagates the halt.
//! * Policy attempts and verdicts come from [`crate::framework::policy`];
//!   cross-stage `quorum` combinators are applied in a post-pass.
//!
//! All ordering, matching, hashing, and aggregation is deterministic.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;

use serde::Serialize;

use super::ir::{GatePipelineIr, PolicyCombinatorIr, SandboxLevel, StageDefIr};
use super::plugin::{
    PluginRegistry, StageExecRequest, StageExecResult, StageExecutor, resolve_program, sha256_file,
    sha256_hex,
};
use super::policy::{
    PolicyReason, StageVerdict, attempt_plan, attempt_succeeded, evaluate_stage_policies,
};
use super::trust::EffectiveTrustFloor;
use crate::protected::{ProtectedRules, check_protected_and_build};

/// Outcome class for the whole pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineOverall {
    /// Every stage passed or was neutrally skipped.
    Passed,
    /// At least one stage was rejected / red / metric-regressed or a
    /// dependency halt propagated.
    Rejected,
    /// The kernel could not judge at least one stage (host/evidence fault).
    CannotJudge,
}

impl PipelineOverall {
    /// Stable wire code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Rejected => "rejected",
            Self::CannotJudge => "cannot_judge",
        }
    }
}

/// Per-stage status in the run summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    /// Policy accepted the stage.
    Accepted,
    /// A flaky attempt recovered.
    Flaked,
    /// Hard policy/trust rejection.
    Rejected,
    /// Red-before-green violation.
    MainRed,
    /// Metric guard regression.
    MetricRegression,
    /// Executor/host/evidence failure.
    CannotJudge,
    /// No `when_changed` glob matched; stage intentionally not run.
    SkippedUnchanged,
    /// An upstream stage blocked; this stage was not run.
    SkippedDependency,
}

impl StageStatus {
    /// Map a policy verdict to the persisted stage status.
    #[must_use]
    pub fn from_verdict(verdict: StageVerdict) -> Self {
        match verdict {
            StageVerdict::Accepted => Self::Accepted,
            StageVerdict::Flaked => Self::Flaked,
            StageVerdict::Rejected => Self::Rejected,
            StageVerdict::MainRed => Self::MainRed,
            StageVerdict::MetricRegression => Self::MetricRegression,
            StageVerdict::CannotJudge => Self::CannotJudge,
        }
    }

    /// Stable wire code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Flaked => "flaked",
            Self::Rejected => "rejected",
            Self::MainRed => "main_red",
            Self::MetricRegression => "metric_regression",
            Self::CannotJudge => "cannot_judge",
            Self::SkippedUnchanged => "skipped_unchanged",
            Self::SkippedDependency => "skipped_dependency",
        }
    }

    /// Whether this status halts downstream propagation.
    #[must_use]
    pub fn blocks_downstream(self) -> bool {
        matches!(
            self,
            Self::Rejected
                | Self::MainRed
                | Self::MetricRegression
                | Self::CannotJudge
                | Self::SkippedDependency
        )
    }

    /// Whether the stage actually executed and passed (used by quorum).
    #[must_use]
    pub fn actually_passed(self) -> bool {
        matches!(self, Self::Accepted | Self::Flaked)
    }
}

/// One recorded process attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptRecord {
    /// 1-based attempt number.
    pub attempt: u32,
    /// Process exit code.
    pub exit_code: i32,
    /// Whether the timeout killed the attempt.
    pub timed_out: bool,
    /// Attempt wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// A metric observation attached to a stage in the summary.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageMetric {
    /// Stage id.
    pub stage: String,
    /// Metric name.
    pub metric: String,
    /// Observed value.
    pub value: f64,
    /// Evidence source (`metric_line` or `json`).
    pub source: String,
}

/// Full record for one stage.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageRecord {
    /// Stage id.
    pub id: String,
    /// Stage kind wire name.
    pub kind: String,
    /// Final status.
    pub status: StageStatus,
    /// Verdict code (mirrors status for consumers).
    pub verdict: Option<String>,
    /// Primary human-readable reason.
    pub reason: Option<String>,
    /// All per-combinator reasons.
    pub reasons: Vec<PolicyReason>,
    /// Attempt records in order.
    pub attempts: Vec<AttemptRecord>,
    /// Exit code of the final attempt.
    pub exit_code: Option<i32>,
    /// Summed attempt duration in milliseconds.
    pub duration_ms: u64,
    /// Deterministic SHA-256 cache key.
    pub cache_key: String,
    /// Changed paths that matched this stage's globs.
    pub matched_changed: Vec<String>,
    /// Bounded stdout preview of the representative attempt.
    pub stdout_preview: String,
    /// Bounded stderr preview of the representative attempt.
    pub stderr_preview: String,
    /// Whether any attempt timed out.
    pub timed_out: bool,
    /// Metrics extracted from this stage's output.
    pub metrics: Vec<StageMetric>,
}

/// Aggregate stage counts by status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StageCounts {
    /// Total stages.
    pub total: usize,
    /// Accepted count.
    pub accepted: usize,
    /// Flaked count.
    pub flaked: usize,
    /// Rejected count.
    pub rejected: usize,
    /// Main-red count.
    pub main_red: usize,
    /// Metric-regression count.
    pub metric_regression: usize,
    /// Cannot-judge count.
    pub cannot_judge: usize,
    /// Skipped-unchanged count.
    pub skipped_unchanged: usize,
    /// Skipped-dependency count.
    pub skipped_dependency: usize,
}

impl StageCounts {
    fn add(&mut self, status: StageStatus) {
        self.total += 1;
        match status {
            StageStatus::Accepted => self.accepted += 1,
            StageStatus::Flaked => self.flaked += 1,
            StageStatus::Rejected => self.rejected += 1,
            StageStatus::MainRed => self.main_red += 1,
            StageStatus::MetricRegression => self.metric_regression += 1,
            StageStatus::CannotJudge => self.cannot_judge += 1,
            StageStatus::SkippedUnchanged => self.skipped_unchanged += 1,
            StageStatus::SkippedDependency => self.skipped_dependency += 1,
        }
    }
}

/// The complete deterministic pipeline run outcome (v1 summary JSON).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PipelineRunOutcome {
    /// Schema version.
    pub schema_version: u64,
    /// Summary kind discriminator.
    pub kind: &'static str,
    /// Pipeline name.
    pub name: String,
    /// Pipeline version.
    pub version: u64,
    /// Overall outcome class.
    pub overall: PipelineOverall,
    /// Status counts.
    pub counts: StageCounts,
    /// Stage records in `topo_order`.
    pub stages: Vec<StageRecord>,
    /// All extracted metrics with their stage.
    pub metrics: Vec<StageMetric>,
    /// Canonical topological order.
    pub topo_order: Vec<String>,
    /// Total scheduler wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// One stage entry in the plan output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanStage {
    /// Stage id.
    pub id: String,
    /// Stage kind.
    pub kind: String,
    /// Required sandbox.
    pub sandbox: String,
    /// Timeout seconds.
    pub timeout_s: u64,
    /// Concurrency preference.
    pub concurrency: String,
    /// Dependency ids.
    pub depends_on: Vec<String>,
    /// Changed-path globs.
    pub when_changed: Vec<String>,
    /// Whether the stage would run given the supplied changed paths.
    pub would_run: bool,
    /// Matched changed paths.
    pub matched_changed: Vec<String>,
    /// Human-readable action fingerprint.
    pub action: String,
    /// Policy combinator wire kinds.
    pub policy_kinds: Vec<String>,
}

/// One plugin entry in the plan output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanPlugin {
    /// Plugin name.
    pub name: String,
    /// Plugin kind.
    pub kind: String,
    /// Entrypoint or endpoint.
    pub entrypoint: String,
    /// Capabilities.
    pub capabilities: Vec<String>,
    /// Pinned sha256.
    pub sha256: Option<String>,
}

/// The deterministic `pipeline-plan` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PipelinePlan {
    /// Schema version.
    pub schema_version: u64,
    /// Plan kind discriminator.
    pub kind: &'static str,
    /// Pipeline name.
    pub name: String,
    /// Pipeline version.
    pub version: u64,
    /// Merged effective trust floor.
    pub trust_floor: EffectiveTrustFloor,
    /// Topological order.
    pub topo_order: Vec<String>,
    /// Topological waves (each wave is independent).
    pub waves: Vec<Vec<String>>,
    /// Planned stages in topo order.
    pub stages: Vec<PlanStage>,
    /// Declared plugins.
    pub plugins: Vec<PlanPlugin>,
}

// ---------------------------------------------------------------------------
// Glob matching
// ---------------------------------------------------------------------------

/// Deterministic glob matcher over `/`-separated paths.
///
/// Supported metacharacters: `*` matches any run of characters except `/`;
/// `?` matches exactly one character except `/`; `**` as a full path segment
/// matches zero or more path segments. A pattern without metacharacters is
/// matched exactly or as a directory prefix.
#[must_use]
pub fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.chars().any(|c| matches!(c, '*' | '?')) {
        return pattern == path
            || path.starts_with(&format!("{pattern}/"))
            || (pattern.ends_with('/') && path.starts_with(pattern));
    }
    let pattern_parts: Vec<&str> = pattern.split('/').collect();
    let path_parts: Vec<&str> = path.split('/').collect();
    match_segments(&pattern_parts, &path_parts)
}

/// DP over pattern segments and path segments.
fn match_segments(pat: &[&str], text: &[&str]) -> bool {
    let p = pat.len();
    let t = text.len();
    let mut dp = vec![vec![false; t + 1]; p + 1];
    dp[0][0] = true;
    for i in 1..=p {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=t {
                // `**` matches zero segments (dp[i-1][j]) or consumes one
                // more path segment (dp[i][j-1]).
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=t {
                dp[i][j] = dp[i - 1][j - 1] && segment_glob(pat[i - 1], text[j - 1]);
            }
        }
    }
    dp[p][t]
}

/// Glob match within a single path segment (`*`/`?`, no `/`).
fn segment_glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => c == t[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// Load a NUL-delimited changed-path list (`git diff --name-only -z`).
///
/// When the file contains no NUL bytes, newline delimiters are accepted as a
/// lenient fallback for manual invocation.
///
/// # Errors
///
/// Returns an IO error description when the file cannot be read.
pub fn load_changed_nul(path: Option<&Path>) -> Result<Vec<String>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let bytes = std::fs::read(path)
        .map_err(|err| format!("read changed-nul file {}: {err}", path.display()))?;
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let split: Vec<&[u8]> = if bytes.contains(&0) {
        bytes.split(|b| *b == 0).collect()
    } else {
        bytes.split(|b| *b == b'\n').collect()
    };
    Ok(split
        .into_iter()
        .filter(|chunk| !chunk.is_empty() && *chunk != b"\r")
        .map(|chunk| {
            String::from_utf8_lossy(chunk)
                .trim_end_matches('\r')
                .to_string()
        })
        .collect())
}

/// Return the sorted changed paths matching any of the stage globs.
#[must_use]
pub fn matched_changed_paths(stage: &StageDefIr, changed: &[String]) -> Vec<String> {
    let mut matched: Vec<String> = changed
        .iter()
        .filter(|path| stage.when_changed.iter().any(|glob| glob_match(glob, path)))
        .cloned()
        .collect();
    matched.sort();
    matched.dedup();
    matched
}

/// Layer `topo_order` into waves where each wave's stages are independent.
#[must_use]
pub fn compute_waves(ir: &GatePipelineIr) -> Vec<Vec<String>> {
    let mut wave_of: BTreeMap<String, usize> = BTreeMap::new();
    let mut waves: Vec<Vec<String>> = Vec::new();
    for id in &ir.topo_order {
        let stage = ir
            .stages
            .iter()
            .find(|s| &s.id == id)
            .expect("topo order ids are validated against stages");
        let wave = stage
            .depends_on
            .iter()
            .map(|dep| wave_of[dep] + 1)
            .max()
            .unwrap_or(0);
        wave_of.insert(id.clone(), wave);
        while waves.len() <= wave {
            waves.push(Vec::new());
        }
        waves[wave].push(id.clone());
    }
    waves
}

// ---------------------------------------------------------------------------
// Cache key
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CacheInputHash {
    path: String,
    present: bool,
    sha256: Option<String>,
}

#[derive(Serialize)]
struct CacheKeyInputs<'a> {
    cache_contract: &'static str,
    stage_id: &'a str,
    stage_spec: String,
    action_fingerprint: &'a str,
    trust_floor: String,
    changed_paths: Vec<String>,
    cache_inputs: Vec<CacheInputHash>,
}

/// Compute the deterministic SHA-256 stage cache key from the full stage spec,
/// resolved action fingerprint (including plugin content SHA), the effective
/// trust floor, sorted changed paths, and hashed `cache_inputs` files.
#[must_use]
pub fn compute_stage_cache_key(
    stage: &StageDefIr,
    action_fingerprint: &str,
    floor: &EffectiveTrustFloor,
    changed: &[String],
    ir_dir: &Path,
) -> String {
    let stage_spec = serde_json::to_string(stage).unwrap_or_default();
    let trust_floor = serde_json::to_string(floor).unwrap_or_default();
    let mut changed_sorted = changed.to_vec();
    changed_sorted.sort();
    let cache_inputs = stage
        .cache_inputs
        .iter()
        .map(|input| {
            let full = ir_dir.join(input);
            if full.is_file() {
                CacheInputHash {
                    path: input.clone(),
                    present: true,
                    sha256: sha256_file(&full).ok(),
                }
            } else {
                CacheInputHash {
                    path: input.clone(),
                    present: false,
                    sha256: None,
                }
            }
        })
        .collect();
    let inputs = CacheKeyInputs {
        cache_contract: "spawn-gate-stage-cache-v1",
        stage_id: &stage.id,
        stage_spec,
        action_fingerprint,
        trust_floor,
        changed_paths: changed_sorted,
        cache_inputs,
    };
    let canonical = serde_json::to_vec(&inputs).expect("cache key inputs serialize");
    sha256_hex(&canonical)
}

// ---------------------------------------------------------------------------
// Action resolution
// ---------------------------------------------------------------------------

struct ResolvedAction {
    argv: Vec<String>,
    ro_binds: Vec<PathBuf>,
    fingerprint: String,
    http_judge: bool,
    builtin: Option<String>,
}

/// Resolve a stage action into an executable argv plus sandbox binds and a
/// content-aware fingerprint.
fn resolve_action(
    stage: &StageDefIr,
    ir_dir: &Path,
    registry: &PluginRegistry,
) -> Result<ResolvedAction, String> {
    match &stage.action {
        super::ir::StageActionIr::Builtin { name } => Ok(ResolvedAction {
            argv: Vec::new(),
            ro_binds: Vec::new(),
            fingerprint: format!("builtin:{name}"),
            http_judge: false,
            builtin: Some(name.clone()),
        }),
        super::ir::StageActionIr::Command { argv } => Ok(ResolvedAction {
            argv: argv.clone(),
            ro_binds: Vec::new(),
            fingerprint: format!(
                "command:{}",
                serde_json::to_string(argv).unwrap_or_default()
            ),
            http_judge: false,
            builtin: None,
        }),
        super::ir::StageActionIr::Scenario { path } => {
            let full = ir_dir.join(path);
            let sha = sha256_file(&full).ok();
            Ok(ResolvedAction {
                argv: vec!["sh".to_string(), full.display().to_string()],
                ro_binds: vec![ir_dir.to_path_buf()],
                fingerprint: format!(
                    "scenario:{path}:{}",
                    sha.unwrap_or_else(|| "missing".into())
                ),
                http_judge: false,
                builtin: None,
            })
        }
        super::ir::StageActionIr::Plugin { plugin, args } => {
            let loaded = registry.get(plugin).ok_or_else(|| {
                format!("action references plugin `{plugin}` not present in registry")
            })?;
            match loaded.kind {
                super::ir::PluginKind::HttpJudge => Ok(ResolvedAction {
                    argv: Vec::new(),
                    ro_binds: Vec::new(),
                    fingerprint: format!("http_judge:{plugin}:{}", loaded.snapshot.location),
                    http_judge: true,
                    builtin: None,
                }),
                super::ir::PluginKind::Executable => {
                    let path = loaded.path.clone().expect("file plugin has resolved path");
                    let mut argv = vec![path.display().to_string()];
                    argv.extend(args.iter().cloned());
                    Ok(ResolvedAction {
                        argv,
                        ro_binds: vec![registry.plugin_dir().to_path_buf()],
                        fingerprint: format!(
                            "plugin-exec:{plugin}:{}:{}",
                            loaded.sha256.clone().unwrap_or_default(),
                            serde_json::to_string(args).unwrap_or_default()
                        ),
                        http_judge: false,
                        builtin: None,
                    })
                }
                super::ir::PluginKind::GateSpec => {
                    let path = loaded.path.clone().expect("file plugin has resolved path");
                    let mut argv = vec!["sh".to_string(), path.display().to_string()];
                    argv.extend(args.iter().cloned());
                    Ok(ResolvedAction {
                        argv,
                        ro_binds: vec![registry.plugin_dir().to_path_buf()],
                        fingerprint: format!(
                            "plugin-gatespec:{plugin}:{}:{}",
                            loaded.sha256.clone().unwrap_or_default(),
                            serde_json::to_string(args).unwrap_or_default()
                        ),
                        http_judge: false,
                        builtin: None,
                    })
                }
            }
        }
    }
}

/// Run a kernel builtin action as a synthetic captured result.
fn run_builtin(
    name: &str,
    stage: &StageDefIr,
    floor: &EffectiveTrustFloor,
    changed: &[String],
) -> Result<StageExecResult, String> {
    let started = Instant::now();
    let result = match name {
        "pass" | "noop" | "ok" => StageExecResult {
            exit_code: 0,
            stdout: format!("builtin `{name}`: stage `{}` accepted\n", stage.id),
            stderr: String::new(),
            duration_ms: 0,
            timed_out: false,
            truncated: false,
        },
        "fail" => StageExecResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("builtin `fail`: stage `{}` forced failure\n", stage.id),
            duration_ms: 0,
            timed_out: false,
            truncated: false,
        },
        "static_audit" => {
            let rules_text = floor.protected_paths.join("\n");
            let rules = ProtectedRules::parse(&rules_text);
            let refs: Vec<&str> = changed.iter().map(String::as_str).collect();
            match check_protected_and_build(&rules, &refs) {
                Ok(Some(violation)) => StageExecResult {
                    exit_code: 1,
                    stdout: format!(
                        "static_audit: {}: {}\n",
                        violation.reason,
                        violation.paths.join(" ")
                    ),
                    stderr: String::new(),
                    duration_ms: 0,
                    timed_out: false,
                    truncated: false,
                },
                Ok(None) => StageExecResult {
                    exit_code: 0,
                    stdout: format!(
                        "static_audit: {} changed path(s) clear of the effective trust floor\n",
                        changed.len()
                    ),
                    stderr: String::new(),
                    duration_ms: 0,
                    timed_out: false,
                    truncated: false,
                },
                Err(err) => {
                    return Err(format!("static_audit input error: {err}"));
                }
            }
        }
        other => return Err(format!("unknown builtin `{other}`")),
    };
    Ok(StageExecResult {
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        ..result
    })
}

/// Char-safe bounded preview.
fn preview(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!("{truncated}\n…[truncated {count} chars total]")
}

/// Sanitize a stage id for use as a directory name.
fn sanitize_dir_component(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Build the per-attempt environment map (stage env plus deterministic
/// attempt markers).
fn attempt_env(stage: &StageDefIr, attempt_no: u64, budget: u64) -> BTreeMap<String, String> {
    let mut env = stage.env.clone();
    env.insert("SPAWN_GATE_STAGE_ID".to_string(), stage.id.clone());
    env.insert("SPAWN_GATE_ATTEMPT".to_string(), attempt_no.to_string());
    env.insert("SPAWN_GATE_ATTEMPTS".to_string(), budget.to_string());
    env
}

/// Immutable execution context shared by all stage workers.
struct RunContext<'a> {
    ir_dir: &'a Path,
    floor: &'a EffectiveTrustFloor,
    registry: &'a PluginRegistry,
    executor: &'a dyn StageExecutor,
    changed: &'a [String],
    baseline: &'a BTreeMap<String, f64>,
    run_root: &'a Path,
}

/// Execute one stage end-to-end (skip/policy/attempts/aggregation).
#[allow(clippy::too_many_lines)] // stage execution is one ordered pipeline: skip, trust, resolve, run, decide
#[allow(clippy::cast_possible_truncation)] // attempt indices/budgets are tiny bounded vote/retry counts
fn run_stage(stage: &StageDefIr, position: usize, ctx: &RunContext<'_>) -> StageRecord {
    let matched = matched_changed_paths(stage, ctx.changed);
    let base_record = |status: StageStatus, reason: Option<String>| StageRecord {
        id: stage.id.clone(),
        kind: stage.kind.as_wire().to_string(),
        status,
        verdict: Some(status.code().to_string()),
        reason,
        reasons: Vec::new(),
        attempts: Vec::new(),
        exit_code: None,
        duration_ms: 0,
        cache_key: String::new(),
        matched_changed: matched.clone(),
        stdout_preview: String::new(),
        stderr_preview: String::new(),
        timed_out: false,
        metrics: Vec::new(),
    };

    // Change-trigger skip (neutral for dependents).
    if !stage.when_changed.is_empty() && matched.is_empty() {
        let mut record = base_record(
            StageStatus::SkippedUnchanged,
            Some("no changed path matched when_changed globs".to_string()),
        );
        record.cache_key =
            compute_stage_cache_key(stage, "skip", ctx.floor, ctx.changed, ctx.ir_dir);
        return record;
    }

    // Trust floor enforcement for this stage.
    if let Err(violation) = ctx
        .floor
        .check_stage(&stage.id, stage.sandbox, stage.timeout_s)
    {
        let message = violation.to_string();
        let mut record = base_record(StageStatus::Rejected, Some(message.clone()));
        record.cache_key =
            compute_stage_cache_key(stage, "trust", ctx.floor, ctx.changed, ctx.ir_dir);
        record.reasons.push(PolicyReason {
            combinator: "trust_floor".to_string(),
            verdict: StageVerdict::Rejected,
            message,
        });
        return record;
    }

    // Resolve the action.
    let resolved = match resolve_action(stage, ctx.ir_dir, ctx.registry) {
        Ok(resolved) => resolved,
        Err(message) => {
            let mut record = base_record(StageStatus::CannotJudge, Some(message.clone()));
            record.cache_key =
                compute_stage_cache_key(stage, "resolve-error", ctx.floor, ctx.changed, ctx.ir_dir);
            record.reasons.push(PolicyReason {
                combinator: "action_resolution".to_string(),
                verdict: StageVerdict::CannotJudge,
                message,
            });
            return record;
        }
    };

    let cache_key = compute_stage_cache_key(
        stage,
        &resolved.fingerprint,
        ctx.floor,
        ctx.changed,
        ctx.ir_dir,
    );

    // HTTP judges are validated declarations but not executed locally.
    if resolved.http_judge {
        let message = format!(
            "http_judge plugin `{}` is registered and endpoint-valid but the local \
             runtime does not perform HTTP judging",
            stage.id
        );
        let mut record = base_record(StageStatus::CannotJudge, Some(message.clone()));
        record.cache_key = cache_key;
        record.reasons.push(PolicyReason {
            combinator: "http_judge".to_string(),
            verdict: StageVerdict::CannotJudge,
            message,
        });
        return record;
    }

    let stage_dir = ctx.run_root.join(format!(
        "{position:03}-{}",
        sanitize_dir_component(&stage.id)
    ));
    if let Err(err) = std::fs::create_dir_all(&stage_dir) {
        let mut record = base_record(
            StageStatus::CannotJudge,
            Some(format!("create stage dir {}: {err}", stage_dir.display())),
        );
        record.cache_key = cache_key;
        return record;
    }

    let plan = attempt_plan(&stage.policy);
    let budget = plan.max_attempts() as usize;
    let mut results: Vec<StageExecResult> = Vec::new();
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let mut exec_fault: Option<String> = None;

    for attempt_no in 1..=budget {
        let env = attempt_env(stage, attempt_no as u64, budget as u64);
        let outcome = if let Some(builtin) = &resolved.builtin {
            run_builtin(builtin, stage, ctx.floor, ctx.changed)
                .map_err(super::plugin::StageExecError::Unsupported)
        } else {
            let mut argv = resolved.argv.clone();
            // Sandboxed launches need an absolute program because the profile
            // clears the environment and pins a deterministic PATH.
            if stage.sandbox != SandboxLevel::None && !argv.is_empty() {
                argv[0] = resolve_program(&argv[0], None);
            }
            let request = StageExecRequest {
                argv,
                work_dir: stage_dir.clone(),
                env,
                timeout_s: stage.timeout_s,
                sandbox: stage.sandbox,
                ro_binds: resolved.ro_binds.clone(),
            };
            ctx.executor.execute(&request)
        };

        match outcome {
            Ok(result) => {
                attempts.push(AttemptRecord {
                    attempt: attempt_no as u32,
                    exit_code: result.exit_code,
                    timed_out: result.timed_out,
                    duration_ms: result.duration_ms,
                });
                let succeeded = attempt_succeeded(&result);
                results.push(result);
                if plan.stop_on_success() && succeeded {
                    break;
                }
            }
            Err(err) => {
                exec_fault = Some(err.to_string());
                break;
            }
        }
    }

    let last = results.last();
    let duration_ms: u64 = results.iter().map(|r| r.duration_ms).sum();
    let timed_out = results.iter().any(|r| r.timed_out);
    let exit_code = last.map(|r| r.exit_code);
    let stdout_preview = last.map_or_else(String::new, |r| preview(&r.stdout, 4000));
    let stderr_preview = last.map_or_else(String::new, |r| preview(&r.stderr, 4000));

    if let Some(fault) = exec_fault {
        let mut record = base_record(StageStatus::CannotJudge, Some(fault.clone()));
        record.cache_key = cache_key;
        record.attempts = attempts;
        record.exit_code = exit_code;
        record.duration_ms = duration_ms;
        record.timed_out = timed_out;
        record.stdout_preview = stdout_preview;
        record.stderr_preview = stderr_preview;
        record.reasons.push(PolicyReason {
            combinator: "executor".to_string(),
            verdict: StageVerdict::CannotJudge,
            message: fault,
        });
        return record;
    }

    let decision = evaluate_stage_policies(&stage.policy, &results, ctx.baseline);
    let status = StageStatus::from_verdict(decision.verdict);
    let reason = decision
        .reasons
        .iter()
        .find(|r| r.verdict == decision.verdict)
        .map(|r| r.message.clone())
        .or_else(|| decision.reasons.first().map(|r| r.message.clone()));

    let metrics = decision
        .metrics
        .into_iter()
        .map(|m| StageMetric {
            stage: stage.id.clone(),
            metric: m.metric,
            value: m.value,
            source: m.source,
        })
        .collect();

    StageRecord {
        id: stage.id.clone(),
        kind: stage.kind.as_wire().to_string(),
        status,
        verdict: Some(status.code().to_string()),
        reason,
        reasons: decision.reasons,
        attempts,
        exit_code,
        duration_ms,
        cache_key,
        matched_changed: matched,
        stdout_preview,
        stderr_preview,
        timed_out,
        metrics,
    }
}

/// Whether `dep` is one of the member stages explicitly adjudicated by a
/// `quorum` combinator on `stage`. A quorum-bearing stage is the aggregator
/// for exactly those members: a blocking member must not halt the aggregator
/// before the quorum post-pass records the accepted/downgraded verdict.
fn quorum_covers_stage(stage: &StageDefIr, dep: &str) -> bool {
    stage.policy.iter().any(|combinator| {
        matches!(
            combinator,
            PolicyCombinatorIr::Quorum { stages, .. }
                if stages.iter().any(|member| member == dep)
        )
    })
}

/// Apply cross-stage `quorum` combinators after all stages settled.
fn apply_quorums(ir: &GatePipelineIr, records: &mut BTreeMap<String, StageRecord>) {
    // First compute every quorum verdict against immutable records, then apply
    // mutations (avoids holding a mutable record borrow while reading others).
    let mut adjustments: BTreeMap<String, Vec<(bool, String)>> = BTreeMap::new();
    for stage in &ir.stages {
        for combinator in &stage.policy {
            if let PolicyCombinatorIr::Quorum { required, stages } = combinator {
                let passing = stages
                    .iter()
                    .filter(|sid| {
                        records
                            .get(*sid)
                            .is_some_and(|r| r.status.actually_passed())
                    })
                    .count() as u64;
                let ok = passing >= *required;
                let message = format!(
                    "quorum {passing}/{} referenced stages passed (required {required}; \
                     stages [{}])",
                    stages.len(),
                    stages.join(", ")
                );
                adjustments
                    .entry(stage.id.clone())
                    .or_default()
                    .push((ok, message));
            }
        }
    }

    for (stage_id, verdicts) in adjustments {
        let Some(record) = records.get_mut(&stage_id) else {
            continue;
        };
        for (ok, message) in verdicts {
            record.reasons.push(PolicyReason {
                combinator: "quorum".to_string(),
                verdict: if ok {
                    StageVerdict::Accepted
                } else {
                    StageVerdict::Rejected
                },
                message: message.clone(),
            });
            if !ok
                && !matches!(
                    record.status,
                    StageStatus::Rejected
                        | StageStatus::MainRed
                        | StageStatus::MetricRegression
                        | StageStatus::CannotJudge
                )
            {
                record.status = StageStatus::Rejected;
                record.verdict = Some(StageStatus::Rejected.code().to_string());
                record.reason = Some(message);
            }
        }
    }
}

/// Run the full pipeline and produce the deterministic outcome summary.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)] // wave scheduling plus serial/parallel execution and aggregation
pub fn run_pipeline(
    ir: &GatePipelineIr,
    floor: &EffectiveTrustFloor,
    registry: &PluginRegistry,
    executor: &dyn StageExecutor,
    changed: &[String],
    baseline: &BTreeMap<String, f64>,
    ir_dir: &Path,
    run_root: &Path,
) -> PipelineRunOutcome {
    let started = Instant::now();
    let waves = compute_waves(ir);
    let ctx = RunContext {
        ir_dir,
        floor,
        registry,
        executor,
        changed,
        baseline,
        run_root,
    };

    let mut records: BTreeMap<String, StageRecord> = BTreeMap::new();

    for wave in &waves {
        // Dependency-halt decisions are made from already-settled earlier
        // waves (wave layering guarantees every dep is in a prior wave).
        let mut runnable: Vec<&String> = Vec::new();
        for id in wave {
            let stage = ir
                .stages
                .iter()
                .find(|s| &s.id == id)
                .expect("stage exists");
            let blocked_by = stage.depends_on.iter().find_map(|dep| {
                // Quorum members are adjudicated by the quorum post-pass, not
                // by the generic dependency-halt rule.
                if quorum_covers_stage(stage, dep) {
                    return None;
                }
                records
                    .get(dep)
                    .filter(|r| r.status.blocks_downstream())
                    .map(|r| (dep.clone(), r.status))
            });
            if let Some((dep, dep_status)) = blocked_by {
                let mut record = StageRecord {
                    id: id.clone(),
                    kind: stage.kind.as_wire().to_string(),
                    status: StageStatus::SkippedDependency,
                    verdict: Some(StageStatus::SkippedDependency.code().to_string()),
                    reason: Some(format!(
                        "upstream stage `{dep}` ended as `{}`; dependency halt propagated",
                        dep_status.code()
                    )),
                    reasons: Vec::new(),
                    attempts: Vec::new(),
                    exit_code: None,
                    duration_ms: 0,
                    cache_key: compute_stage_cache_key(
                        stage,
                        "dependency-skip",
                        floor,
                        changed,
                        ir_dir,
                    ),
                    matched_changed: matched_changed_paths(stage, changed),
                    stdout_preview: String::new(),
                    stderr_preview: String::new(),
                    timed_out: false,
                    metrics: Vec::new(),
                };
                record.reasons.push(PolicyReason {
                    combinator: "dag".to_string(),
                    verdict: StageVerdict::Rejected,
                    message: record.reason.clone().unwrap_or_default(),
                });
                records.insert(id.clone(), record);
            } else {
                runnable.push(id);
            }
        }

        // Serial stages first, in topo order within the wave.
        let mut parallel_ids: Vec<String> = Vec::new();
        for id in runnable {
            let stage = ir
                .stages
                .iter()
                .find(|s| &s.id == id)
                .expect("stage exists");
            let position = ir.topo_order.iter().position(|x| x == id).unwrap_or(0);
            if stage.concurrency == super::ir::Concurrency::Serial {
                let record = run_stage(stage, position, &ctx);
                records.insert(id.clone(), record);
            } else {
                parallel_ids.push(id.clone());
            }
        }

        // Parallel stages on scoped threads.
        if !parallel_ids.is_empty() {
            let ctx_ref: &RunContext<'_> = &ctx;
            thread::scope(|scope| {
                let mut handles = Vec::new();
                for id in &parallel_ids {
                    let stage = ir
                        .stages
                        .iter()
                        .find(|s| &s.id == id)
                        .expect("stage exists");
                    let position = ir.topo_order.iter().position(|x| x == id).unwrap_or(0);
                    let handle = scope.spawn(move || run_stage(stage, position, ctx_ref));
                    handles.push((id.clone(), handle));
                }
                for (id, handle) in handles {
                    let record = handle.join().unwrap_or_else(|_| StageRecord {
                        id: id.clone(),
                        kind: "unknown".to_string(),
                        status: StageStatus::CannotJudge,
                        verdict: Some("cannot_judge".to_string()),
                        reason: Some("stage worker thread panicked".to_string()),
                        reasons: Vec::new(),
                        attempts: Vec::new(),
                        exit_code: None,
                        duration_ms: 0,
                        cache_key: String::new(),
                        matched_changed: Vec::new(),
                        stdout_preview: String::new(),
                        stderr_preview: String::new(),
                        timed_out: false,
                        metrics: Vec::new(),
                    });
                    records.insert(id, record);
                }
            });
        }
    }

    apply_quorums(ir, &mut records);

    let mut counts = StageCounts::default();
    let mut stages_out: Vec<StageRecord> = Vec::with_capacity(ir.topo_order.len());
    let mut metrics_out: Vec<StageMetric> = Vec::new();
    for id in &ir.topo_order {
        let record = records
            .remove(id)
            .expect("every topo stage produced a record");
        counts.add(record.status);
        metrics_out.extend(record.metrics.clone());
        stages_out.push(record);
    }

    let overall = if counts.cannot_judge > 0 {
        PipelineOverall::CannotJudge
    } else if counts.rejected
        + counts.main_red
        + counts.metric_regression
        + counts.skipped_dependency
        > 0
    {
        PipelineOverall::Rejected
    } else {
        PipelineOverall::Passed
    };

    PipelineRunOutcome {
        schema_version: ir.schema_version,
        kind: "spawn_gate_pipeline_run",
        name: ir.name.clone(),
        version: ir.version,
        overall,
        counts,
        stages: stages_out,
        metrics: metrics_out,
        topo_order: ir.topo_order.clone(),
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
    }
}

/// Build the deterministic plan (without executing).
///
/// # Errors
///
/// Returns the first [`TrustViolation`] when a stage violates the effective
/// floor.
pub fn build_plan(
    ir: &GatePipelineIr,
    floor: &EffectiveTrustFloor,
    changed: &[String],
) -> Result<PipelinePlan, super::trust::TrustViolation> {
    for stage in &ir.stages {
        floor.check_stage(&stage.id, stage.sandbox, stage.timeout_s)?;
    }
    let waves = compute_waves(ir);
    let mut stages = Vec::with_capacity(ir.topo_order.len());
    for id in &ir.topo_order {
        let stage = ir
            .stages
            .iter()
            .find(|s| &s.id == id)
            .expect("stage exists");
        let matched = matched_changed_paths(stage, changed);
        let would_run = stage.when_changed.is_empty() || !matched.is_empty();
        let action = match &stage.action {
            super::ir::StageActionIr::Builtin { name } => format!("builtin:{name}"),
            super::ir::StageActionIr::Command { argv } => {
                format!("command:{}", argv.join(" "))
            }
            super::ir::StageActionIr::Scenario { path } => format!("scenario:{path}"),
            super::ir::StageActionIr::Plugin { plugin, args } => {
                format!("plugin:{plugin} [{}]", args.join(" "))
            }
        };
        stages.push(PlanStage {
            id: stage.id.clone(),
            kind: stage.kind.as_wire().to_string(),
            sandbox: stage.sandbox.as_wire().to_string(),
            timeout_s: stage.timeout_s,
            concurrency: stage.concurrency.as_wire().to_string(),
            depends_on: stage.depends_on.clone(),
            when_changed: stage.when_changed.clone(),
            would_run,
            matched_changed: matched,
            action,
            policy_kinds: stage
                .policy
                .iter()
                .map(|p| p.kind_wire().to_string())
                .collect(),
        });
    }
    let plugins = ir
        .plugins
        .iter()
        .map(|p| PlanPlugin {
            name: p.name.clone(),
            kind: p.kind.as_wire().to_string(),
            entrypoint: p.entrypoint.clone(),
            capabilities: p.capabilities.clone(),
            sha256: p.sha256.clone(),
        })
        .collect();
    Ok(PipelinePlan {
        schema_version: ir.schema_version,
        kind: "spawn_gate_pipeline_plan",
        name: ir.name.clone(),
        version: ir.version,
        trust_floor: floor.clone(),
        topo_order: ir.topo_order.clone(),
        waves,
        stages,
        plugins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_semantics() {
        assert!(glob_match("src/**/*.rs", "src/a/b/c.rs"));
        assert!(glob_match("src/**", "src/a/b"));
        assert!(glob_match("src/*", "src/foo.rs"));
        assert!(!glob_match("src/*", "src/a/foo.rs"));
        assert!(glob_match("*.toml", "Cargo.toml"));
        assert!(!glob_match("*.toml", "crates/x/Cargo.toml"));
        assert!(glob_match("scripts/rsi/", "scripts/rsi/gate.sh"));
        assert!(glob_match(
            "crates/spawn-gate",
            "crates/spawn-gate/src/lib.rs"
        ));
        assert!(!glob_match(
            "crates/spawn-gate",
            "crates/spawn-cli/src/lib.rs"
        ));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
    }

    #[test]
    fn changed_nul_loading() {
        let dir = std::env::temp_dir().join(format!(
            "w4-dag-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("changed.nul");
        std::fs::write(&path, b"src/a.rs\0src/b.rs\0").unwrap();
        let loaded = load_changed_nul(Some(&path)).unwrap();
        assert_eq!(loaded, vec!["src/a.rs", "src/b.rs"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waves_respect_dependencies() {
        let json = r#"{
          "schema_version": 1, "name": "w", "version": 1,
          "trust_floor": {"protected_paths": [], "min_sandbox": "none",
            "require_static_audit": false, "forbid_empty_tests": false, "max_timeout_s": 100},
          "plugins": [], "policies": {},
          "stages": [
            {"id": "a", "kind": "build", "depends_on": [], "when_changed": [],
             "sandbox": "none", "timeout_s": 5, "concurrency": "parallel",
             "cache_inputs": [], "env": {},
             "action": {"kind": "builtin", "name": "pass"}, "policy": []},
            {"id": "b", "kind": "build", "depends_on": ["a"], "when_changed": [],
             "sandbox": "none", "timeout_s": 5, "concurrency": "serial",
             "cache_inputs": [], "env": {},
             "action": {"kind": "builtin", "name": "pass"}, "policy": []},
            {"id": "c", "kind": "judge", "depends_on": ["a"], "when_changed": [],
             "sandbox": "none", "timeout_s": 5, "concurrency": "parallel",
             "cache_inputs": [], "env": {},
             "action": {"kind": "builtin", "name": "pass"}, "policy": []}
          ],
          "topo_order": ["a", "b", "c"]
        }"#;
        let ir = crate::framework::ir::parse_pipeline_ir(json).unwrap();
        let waves = compute_waves(&ir);
        assert_eq!(waves[0], vec!["a"]);
        assert!(waves[1].contains(&"b".to_string()));
        assert!(waves[1].contains(&"c".to_string()));
    }
}
