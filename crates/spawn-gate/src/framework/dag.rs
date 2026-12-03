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

use std::collections::{BTreeMap, BTreeSet};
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
    PolicyReason, StageVerdict, attempt_plan, attempt_succeeded, combine_verdicts,
    evaluate_stage_policies,
};
use super::trust::{EffectiveTrustFloor, qualifying_static_audit_stages, verification_stage_ids};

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
    /// Floor execution-enforcement findings (e.g. `empty_tests_forbidden`);
    /// non-empty forces the overall outcome to `rejected` unless a
    /// cannot-judge host fault already dominates.
    pub floor_enforcement: Vec<String>,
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

// ---------------------------------------------------------------------------
// Direct protected-path matching (monotonic, negation-free)
// ---------------------------------------------------------------------------

/// Normalize a repo-relative path/rule into path components, dropping empty
/// and `.` components. Returns `None` for NUL/control bytes or a `..`
/// traversal component (callers fail closed).
fn normalize_rel_components(value: &str) -> Option<Vec<&str>> {
    if value.is_empty()
        || value.contains('\0')
        || value.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}')
    {
        return None;
    }
    let mut components = Vec::new();
    for component in value.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return None;
        }
        components.push(component);
    }
    Some(components)
}

/// Match one effective protected rule against a candidate changed path.
///
/// Glob rules (containing `*`/`?`) use the deterministic segment matcher;
/// plain rules use component-boundary prefix semantics so `crates/spawn-gate`
/// covers `crates/spawn-gate/src/lib.rs` but NOT `crates/spawn-gate-evil/x`.
/// The merged floor contains no `!` negations (rejected at both trust layers),
/// so every rule can only restrict.
#[must_use]
pub fn protected_rule_matches(rule: &str, path: &str) -> bool {
    if rule.contains('*') || rule.contains('?') {
        return glob_match(rule, path);
    }
    let (Some(rule_components), Some(path_components)) = (
        normalize_rel_components(rule),
        normalize_rel_components(path),
    ) else {
        return false;
    };
    path_components.len() >= rule_components.len()
        && rule_components
            .iter()
            .zip(path_components.iter())
            .all(|(rule_part, path_part)| rule_part == path_part)
}

/// A static-audit violation with the same wire shape as the legacy checker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuditViolation {
    reason: String,
    paths: Vec<String>,
}

/// Legacy build-time-code guard: `build.rs` at any depth or `.cargo/` config.
fn is_build_script_or_cargo_config(path: &str) -> bool {
    path == "build.rs"
        || path.ends_with("/build.rs")
        || path.starts_with(".cargo/")
        || path.contains("/.cargo/")
}

/// Legacy planted-cache-dir guard: `node_modules/` or `target/` trees.
fn is_planted_cache_dir(path: &str) -> bool {
    path.starts_with("node_modules/")
        || path.contains("/node_modules/")
        || path.starts_with("target/")
        || path.contains("/target/")
}

/// Run the kernel `static_audit` builtin directly against the effective
/// monotonic protected rules (never reparsed through the negation-aware
/// `ProtectedRules` parser) plus the build-time/cache-dir guards.
///
/// # Errors
///
/// Returns an error when a candidate changed path is unsafe (traversal or
/// control bytes); the builtin turns that into a fail-closed exit-1 result.
fn audit_changed_paths(
    rules: &[String],
    changed: &[String],
) -> Result<Option<AuditViolation>, String> {
    for path in changed {
        if normalize_rel_components(path).is_none() {
            return Err(format!(
                "static_audit: unsafe changed path `{path}` (traversal or control bytes)"
            ));
        }
    }
    let touched: Vec<String> = changed
        .iter()
        .filter(|path| rules.iter().any(|rule| protected_rule_matches(rule, path)))
        .cloned()
        .collect();
    if !touched.is_empty() {
        return Ok(Some(AuditViolation {
            reason: "candidate touches protected paths".to_string(),
            paths: touched,
        }));
    }
    let build_time: Vec<String> = changed
        .iter()
        .filter(|path| is_build_script_or_cargo_config(path))
        .cloned()
        .collect();
    if !build_time.is_empty() {
        return Ok(Some(AuditViolation {
            reason: "candidate adds build-time code (build.rs or .cargo/)".to_string(),
            paths: build_time,
        }));
    }
    let planted: Vec<String> = changed
        .iter()
        .filter(|path| is_planted_cache_dir(path))
        .cloned()
        .collect();
    if !planted.is_empty() {
        return Ok(Some(AuditViolation {
            reason: "candidate changes a path under node_modules/ or target/".to_string(),
            paths: planted,
        }));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Cache-input glob expansion against the canonical workspace
// ---------------------------------------------------------------------------

/// One matched cache input file with its content SHA-256.
#[derive(Serialize)]
struct CacheMatchedFile {
    /// Workspace-relative `/`-separated path.
    path: String,
    /// Lowercase hex SHA-256 of the file bytes (or an `unreadable:` marker).
    sha256: String,
}

/// One cache-input pattern and every workspace file it expanded to.
#[derive(Serialize)]
struct CacheInputHash {
    /// The declared glob/pattern string.
    pattern: String,
    /// Deterministically sorted matched files with content hashes.
    matches: Vec<CacheMatchedFile>,
}

/// Hard bound on directory entries walked during cache glob expansion (a
/// deterministic DoS bound; pipeline workspaces are source trees).
const CACHE_WALK_MAX_ENTRIES: usize = 200_000;

/// Collect regular files under `root` as sorted workspace-relative paths.
/// Symlinks (files and directories) are not followed, keeping expansion
/// strictly confined to the canonical workspace tree.
fn collect_workspace_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];
    let mut entries_seen = 0usize;
    while let Some((dir, rel)) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            entries_seen += 1;
            if entries_seen > CACHE_WALK_MAX_ENTRIES {
                return files;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let mut child_rel = rel.clone();
            child_rel.push(name);
            let rel_string = child_rel.join("/");
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push((entry.path(), child_rel));
            } else if file_type.is_file() {
                files.push(rel_string);
            }
            // Symlinks are skipped so a link cannot escape the workspace.
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Expand every `cache_inputs` pattern against `workspace`, sorting matched
/// relative paths deterministically and hashing each file's bytes.
fn expand_cache_inputs(workspace: &Path, patterns: &[String]) -> Vec<CacheInputHash> {
    let all_files = collect_workspace_files(workspace);
    patterns
        .iter()
        .map(|pattern| {
            let mut matches = Vec::new();
            for rel in &all_files {
                if glob_match(pattern, rel) {
                    let full = workspace.join(rel);
                    let sha256 =
                        sha256_file(&full).unwrap_or_else(|err| format!("unreadable:{err}"));
                    matches.push(CacheMatchedFile {
                        path: rel.clone(),
                        sha256,
                    });
                }
            }
            matches.sort_by(|a, b| a.path.cmp(&b.path));
            CacheInputHash {
                pattern: pattern.clone(),
                matches,
            }
        })
        .collect()
}

/// Load a strict NUL-delimited changed-path list (`git diff --name-only -z`).
///
/// The file is split strictly on `b'\0'`; there is NO newline fallback, NO
/// `\r` stripping, and NO lossy UTF-8. Every non-empty record must be valid
/// UTF-8 and contain no ASCII control characters (including `\r`/`\n`/TAB
/// and DEL); malformed records fail closed with a descriptive error. Empty
/// records (the NUL terminator after the final path, or separators) are
/// skipped.
///
/// # Errors
///
/// Returns a human-readable error when the file cannot be read or a record
/// violates the byte-fidelity contract.
pub fn load_changed_nul(path: Option<&Path>) -> Result<Vec<String>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let bytes = std::fs::read(path)
        .map_err(|err| format!("read changed-nul file {}: {err}", path.display()))?;
    parse_changed_nul_bytes(&bytes)
}

/// Parse strict NUL-delimited changed-path bytes (split out for unit tests).
pub fn parse_changed_nul_bytes(bytes: &[u8]) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for (index, chunk) in bytes.split(|b| *b == 0).enumerate() {
        if chunk.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(chunk).map_err(|err| {
            format!("changed-nul record {index} is not valid UTF-8 (byte fidelity required): {err}")
        })?;
        if let Some(bad) = chunk.iter().find(|b| u32::from(**b) < 0x20 || **b == 0x7f) {
            return Err(format!(
                "changed-nul record {index} `{text}` contains forbidden ASCII control byte \
                 0x{bad:02x}; NUL mode preserves exact path bytes and rejects CR/LF/control chars"
            ));
        }
        paths.push(text.to_string());
    }
    Ok(paths)
}

/// Load a line-based changed-path list (`--changed <file>`).
///
/// Lines are split on `\n`; a single trailing `\r` is stripped from each
/// record so CRLF checkouts work (this `\r\n` tolerance is confined to
/// line mode). Records must be valid UTF-8; blank lines are skipped.
///
/// # Errors
///
/// Returns a human-readable error when the file cannot be read or contains
/// invalid UTF-8.
pub fn load_changed_lines(path: Option<&Path>) -> Result<Vec<String>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let bytes = std::fs::read(path)
        .map_err(|err| format!("read changed file {}: {err}", path.display()))?;
    parse_changed_lines_bytes(&bytes)
}

/// Parse line-delimited changed-path bytes with CRLF tolerance.
pub fn parse_changed_lines_bytes(bytes: &[u8]) -> Result<Vec<String>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|err| format!("changed file is not valid UTF-8: {err}"))?;
    Ok(text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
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
/// trust floor, sorted changed paths, and the expanded+hashed `cache_inputs`
/// glob matches (file bytes content hashes). Modifying any file matched by a
/// `cache_inputs` glob changes the key.
#[must_use]
pub fn compute_stage_cache_key(
    stage: &StageDefIr,
    action_fingerprint: &str,
    floor: &EffectiveTrustFloor,
    changed: &[String],
    workspace: &Path,
) -> String {
    let stage_spec = serde_json::to_string(stage).unwrap_or_default();
    let trust_floor = serde_json::to_string(floor).unwrap_or_default();
    let mut changed_sorted = changed.to_vec();
    changed_sorted.sort();
    let cache_inputs = expand_cache_inputs(workspace, &stage.cache_inputs);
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
/// content-aware fingerprint. Repo-relative `scenario` paths resolve against
/// the canonical `--workspace` root (never the IR file's directory) and are
/// confined inside it; plugin actions execute the registry's immutable
/// sealed snapshot and bind only the snapshot directory.
#[allow(clippy::too_many_lines)] // one arm per action kind keeps the resolution table explicit
fn resolve_action(
    stage: &StageDefIr,
    workspace: &Path,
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
            let ws_canon = std::fs::canonicalize(workspace)
                .map_err(|err| format!("canonicalize workspace {}: {err}", workspace.display()))?;
            let full = ws_canon.join(path);
            let canonical = std::fs::canonicalize(&full).map_err(|_| {
                format!(
                    "scenario path `{path}` does not exist under workspace {}",
                    ws_canon.display()
                )
            })?;
            if !canonical.starts_with(&ws_canon) {
                return Err(format!(
                    "scenario path `{path}` escapes canonical workspace {}",
                    ws_canon.display()
                ));
            }
            // The scenario is interpreted by `sh`; require readability.
            std::fs::File::open(&canonical)
                .map_err(|err| format!("scenario `{path}` is not readable: {err}"))?;
            let sha = sha256_file(&canonical).ok();
            Ok(ResolvedAction {
                argv: vec!["sh".to_string(), canonical.display().to_string()],
                // The scenario lives inside the workspace, which the sandbox
                // profile binds read-write at the same path and uses as cwd.
                ro_binds: Vec::new(),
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
                    // Execute ONLY the immutable sealed snapshot path.
                    let path = loaded
                        .path
                        .clone()
                        .expect("file plugin has sealed snapshot path");
                    let mut argv = vec![path.display().to_string()];
                    argv.extend(args.iter().cloned());
                    Ok(ResolvedAction {
                        argv,
                        // Bind only the private snapshot directory (the mutable
                        // --plugin-dir source is never mounted or reopened).
                        ro_binds: vec![registry.snapshot_dir().to_path_buf()],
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
                    let path = loaded
                        .path
                        .clone()
                        .expect("file plugin has sealed snapshot path");
                    let mut argv = vec!["sh".to_string(), path.display().to_string()];
                    argv.extend(args.iter().cloned());
                    Ok(ResolvedAction {
                        argv,
                        ro_binds: vec![registry.snapshot_dir().to_path_buf()],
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
    changed_provided: bool,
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
        "static_audit" => run_static_audit(floor, changed, changed_provided),
        other => return Err(format!("unknown builtin `{other}`")),
    };
    Ok(StageExecResult {
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        ..result
    })
}

/// The `static_audit` builtin body: fail closed when no changed-input flag
/// was supplied (an explicitly empty file is supplied with zero paths),
/// otherwise evaluate the merged monotonic protected rules directly.
fn run_static_audit(
    floor: &EffectiveTrustFloor,
    changed: &[String],
    changed_provided: bool,
) -> StageExecResult {
    if changed_provided {
        // Direct normalized matching over the merged monotonic rules; the
        // union is never reparsed through the negation-aware ProtectedRules
        // parser, and `!` rules are rejected at both trust layers.
        match audit_changed_paths(&floor.protected_paths, changed) {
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
            Err(message) => StageExecResult {
                exit_code: 1,
                stdout: format!("static_audit: {message}\n"),
                stderr: String::new(),
                duration_ms: 0,
                timed_out: false,
                truncated: false,
            },
        }
    } else {
        // No --changed/--changed-nul flag at all: the audit cannot judge an
        // implicit change set. An explicitly supplied empty changed file sets
        // `changed_provided=true` with zero paths and is allowed.
        StageExecResult {
            exit_code: 6,
            stdout: String::new(),
            stderr: "static_audit: no --changed or --changed-nul change list was supplied; \
                     failing closed (cannot judge the change set)"
                .to_string(),
            duration_ms: 0,
            timed_out: false,
            truncated: false,
        }
    }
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
    /// Canonical workspace root: cwd for direct executions and the sandbox
    /// tree/bind root; repo-relative scenario/cache paths resolve here.
    workspace: &'a Path,
    floor: &'a EffectiveTrustFloor,
    registry: &'a PluginRegistry,
    executor: &'a dyn StageExecutor,
    changed: &'a [String],
    /// Whether either `--changed` or `--changed-nul` was explicitly supplied
    /// (an explicitly supplied empty file still counts as supplied).
    changed_provided: bool,
    baseline: &'a BTreeMap<String, f64>,
}

/// Evaluate a stage-owned `quorum` combinator inline against the settled
/// records of its members (all members live in earlier topological waves).
fn evaluate_quorum_inline(
    required: u64,
    members: &[String],
    records: &BTreeMap<String, StageRecord>,
) -> PolicyReason {
    let passing = members
        .iter()
        .filter(|sid| {
            records
                .get(*sid)
                .is_some_and(|record| record.status.actually_passed())
        })
        .count() as u64;
    let ok = passing >= required;
    let member_detail = members
        .iter()
        .map(|sid| {
            let status = records
                .get(sid)
                .map_or("missing", |record| record.status.code());
            format!("{sid}={status}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    PolicyReason {
        combinator: "quorum".to_string(),
        verdict: if ok {
            StageVerdict::Accepted
        } else {
            StageVerdict::Rejected
        },
        message: format!(
            "quorum {passing}/{} referenced stages passed (required {required}; members [{member_detail}])",
            members.len()
        ),
    }
}

/// Execute one stage end-to-end (skip/policy/attempts/inline-quorum).
#[allow(clippy::too_many_lines)] // stage execution is one ordered pipeline: skip, trust, resolve, run, decide
#[allow(clippy::cast_possible_truncation)] // attempt indices/budgets are tiny bounded vote/retry counts
fn run_stage(
    stage: &StageDefIr,
    ctx: &RunContext<'_>,
    records: &BTreeMap<String, StageRecord>,
) -> StageRecord {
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
            compute_stage_cache_key(stage, "skip", ctx.floor, ctx.changed, ctx.workspace);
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
            compute_stage_cache_key(stage, "trust", ctx.floor, ctx.changed, ctx.workspace);
        record.reasons.push(PolicyReason {
            combinator: "trust_floor".to_string(),
            verdict: StageVerdict::Rejected,
            message,
        });
        return record;
    }

    // Resolve the action.
    let resolved = match resolve_action(stage, ctx.workspace, ctx.registry) {
        Ok(resolved) => resolved,
        Err(message) => {
            let mut record = base_record(StageStatus::CannotJudge, Some(message.clone()));
            record.cache_key = compute_stage_cache_key(
                stage,
                "resolve-error",
                ctx.floor,
                ctx.changed,
                ctx.workspace,
            );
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
        ctx.workspace,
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

    let plan = attempt_plan(&stage.policy);
    let budget = plan.max_attempts() as usize;
    let mut results: Vec<StageExecResult> = Vec::new();
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let mut exec_fault: Option<String> = None;

    for attempt_no in 1..=budget {
        let env = attempt_env(stage, attempt_no as u64, budget as u64);
        let outcome = if let Some(builtin) = &resolved.builtin {
            run_builtin(builtin, stage, ctx.floor, ctx.changed, ctx.changed_provided)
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
                // Direct children run with cwd = canonical workspace; the
                // sandbox profile binds this same root read-write and chdirs
                // into it.
                work_dir: ctx.workspace.to_path_buf(),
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

    let mut decision = evaluate_stage_policies(&stage.policy, &results, ctx.baseline);

    // Inline quorum settlement at the exact moment this aggregator stage
    // executes: member records are already final (earlier waves), so the
    // quorum verdict is the true one observed by downstream stages and
    // nested quorums. This never rewrites a skipped stage.
    let mut quorum_present = false;
    for combinator in &stage.policy {
        if let PolicyCombinatorIr::Quorum { required, stages } = combinator {
            quorum_present = true;
            let reason = evaluate_quorum_inline(*required, stages, records);
            decision.reasons.push(reason);
        }
    }
    if quorum_present {
        let verdicts: Vec<StageVerdict> = decision
            .reasons
            .iter()
            .map(|reason| reason.verdict)
            .collect();
        decision.verdict = combine_verdicts(&verdicts);
    }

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
/// before the aggregator runs its inline quorum settlement.
fn quorum_covers_stage(stage: &StageDefIr, dep: &str) -> bool {
    stage.policy.iter().any(|combinator| {
        matches!(
            combinator,
            PolicyCombinatorIr::Quorum { stages, .. }
                if stages.iter().any(|member| member == dep)
        )
    })
}

/// Compute the set of member stage ids settled by an EXECUTED, accepted
/// quorum aggregator. A settled dissenting member's hard outcome is preserved
/// in its stage record/counts but does not fail the pipeline overall;
/// `MainRed` and the structural trust-floor contract are never excused.
fn settled_quorum_members(
    ir: &GatePipelineIr,
    records: &BTreeMap<String, StageRecord>,
) -> BTreeSet<String> {
    let mut settled = BTreeSet::new();
    for stage in &ir.stages {
        let Some(record) = records.get(&stage.id) else {
            continue;
        };
        // A skipped aggregator never adjudicates anything.
        if matches!(
            record.status,
            StageStatus::SkippedUnchanged | StageStatus::SkippedDependency
        ) {
            continue;
        }
        for combinator in &stage.policy {
            if let PolicyCombinatorIr::Quorum { required, stages } = combinator {
                let reason = evaluate_quorum_inline(*required, stages, records);
                if reason.verdict == StageVerdict::Accepted {
                    for member in stages {
                        settled.insert(member.clone());
                    }
                }
            }
        }
    }
    settled
}

/// Post-execution teeth for the effective floor's structural requirements.
/// Returns human-readable enforcement findings (empty when satisfied).
fn floor_execution_findings(
    ir: &GatePipelineIr,
    floor: &EffectiveTrustFloor,
    records: &BTreeMap<String, StageRecord>,
) -> Vec<String> {
    let mut findings = Vec::new();
    if floor.require_static_audit {
        let anchors = qualifying_static_audit_stages(ir);
        let accepted = anchors.iter().any(|id| {
            records
                .get(id)
                .is_some_and(|record| record.status == StageStatus::Accepted)
        });
        if !accepted {
            findings.push(format!(
                "static_audit_not_accepted: required unconditional kernel static_audit \
                 stage(s) [{}] did not execute and end Accepted",
                anchors.join(", ")
            ));
        }
    }
    if floor.forbid_empty_tests {
        let verification = verification_stage_ids(ir);
        let executed = verification.iter().any(|id| {
            records.get(id).is_some_and(|record| {
                !matches!(
                    record.status,
                    StageStatus::SkippedUnchanged | StageStatus::SkippedDependency
                )
            })
        });
        if !executed {
            findings.push(
                "empty_tests_forbidden: no scenario/benchmark/judge verification stage \
                 actually executed (all were skipped)"
                    .to_string(),
            );
        }
    }
    findings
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
    changed_provided: bool,
    baseline: &BTreeMap<String, f64>,
    workspace: &Path,
) -> PipelineRunOutcome {
    let started = Instant::now();
    let waves = compute_waves(ir);
    let ctx = RunContext {
        workspace,
        floor,
        registry,
        executor,
        changed,
        changed_provided,
        baseline,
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
                // Quorum members are adjudicated by the aggregator's inline
                // quorum settlement, not by the generic dependency-halt rule.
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
                        workspace,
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
            if stage.concurrency == super::ir::Concurrency::Serial {
                let record = run_stage(stage, &ctx, &records);
                records.insert(id.clone(), record);
            } else {
                parallel_ids.push(id.clone());
            }
        }

        // Parallel stages on scoped threads. The shared records reference is
        // confined to this scope; `thread::scope` joins every worker before
        // the borrow ends, and quorum members always live in earlier waves.
        if !parallel_ids.is_empty() {
            let ctx_ref: &RunContext<'_> = &ctx;
            let records_ref: &BTreeMap<String, StageRecord> = &records;
            let mut joined: Vec<(String, StageRecord)> = Vec::new();
            thread::scope(|scope| {
                let mut handles = Vec::new();
                for id in &parallel_ids {
                    let stage = ir
                        .stages
                        .iter()
                        .find(|s| &s.id == id)
                        .expect("stage exists");
                    let handle = scope.spawn(move || run_stage(stage, ctx_ref, records_ref));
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
                    joined.push((id, record));
                }
            });
            for (id, record) in joined {
                records.insert(id, record);
            }
        }
    }

    // Floor execution teeth and quorum settlement against final records.
    let floor_enforcement = floor_execution_findings(ir, floor, &records);
    let settled_members = settled_quorum_members(ir, &records);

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

    // Aggregate with quorum settlement: an accepted quorum aggregator settles
    // its dissenting members (their true outcomes remain in `stages`/counts),
    // but MainRed is never excused and host-fault classes of non-settled
    // stages keep the cannot-judge exit-6 class.
    let mut cannot_judge = 0usize;
    let mut hard_rejection = 0usize;
    for record in &stages_out {
        let settled = settled_members.contains(&record.id);
        match record.status {
            StageStatus::CannotJudge if !settled => cannot_judge += 1,
            // MainRed can never be quorum-settled away.
            StageStatus::MainRed => hard_rejection += 1,
            StageStatus::Rejected
            | StageStatus::MetricRegression
            | StageStatus::SkippedDependency
                if !settled =>
            {
                hard_rejection += 1;
            }
            _ => {}
        }
    }

    let mut overall = if cannot_judge > 0 {
        PipelineOverall::CannotJudge
    } else if hard_rejection > 0 {
        PipelineOverall::Rejected
    } else {
        PipelineOverall::Passed
    };
    if !floor_enforcement.is_empty() && overall == PipelineOverall::Passed {
        overall = PipelineOverall::Rejected;
    }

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
        floor_enforcement,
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
    // Same structural floor contract enforced by pipeline-run (change
    // triggers can never bypass the mandatory audit/verification anchors).
    super::trust::validate_floor_contract(ir, floor)?;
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
    fn strict_nul_parser_preserves_bytes_and_rejects_controls() {
        assert_eq!(
            parse_changed_nul_bytes(b"src/a.rs\0src/b.rs\0").unwrap(),
            vec!["src/a.rs", "src/b.rs"]
        );
        // Trailing NUL terminator yields no empty record.
        assert_eq!(parse_changed_nul_bytes(b"a\0").unwrap(), vec!["a"]);
        // CR embedded in a NUL record is rejected (no CR stripping).
        assert!(parse_changed_nul_bytes(b"src/a\r.rs\0").is_err());
        // LF embedded is rejected.
        assert!(parse_changed_nul_bytes(b"src/a\n.rs\0").is_err());
        // TAB / DEL rejected.
        assert!(parse_changed_nul_bytes(b"src/a\t.rs\0").is_err());
        assert!(parse_changed_nul_bytes(b"src/a\x7f.rs\0").is_err());
        // Invalid UTF-8 rejected (no lossy replacement).
        assert!(parse_changed_nul_bytes(b"src/a\xff.rs\0").is_err());
        // `..` traversal is accepted by the loader itself but flagged by the
        // static-audit matcher (see protected matcher tests).
        assert_eq!(
            parse_changed_nul_bytes(b"../etc/passwd\0").unwrap(),
            vec!["../etc/passwd"]
        );
    }

    #[test]
    fn line_parser_strips_crlf_only_in_line_mode() {
        assert_eq!(
            parse_changed_lines_bytes(b"src/a.rs\r\nsrc/b.rs\r\n").unwrap(),
            vec!["src/a.rs", "src/b.rs"]
        );
        assert_eq!(
            parse_changed_lines_bytes(b"docs/readme.md\n").unwrap(),
            vec!["docs/readme.md"]
        );
        // A bare CR in the middle of a record is preserved (only trailing CRLF
        // is stripped); strict control rejection belongs to NUL mode/audit.
        let parsed = parse_changed_lines_bytes(b"src/a\rb.rs\n").unwrap();
        assert_eq!(parsed, vec!["src/a\rb.rs"]);
    }

    #[test]
    fn direct_protected_matcher_uses_component_boundaries_and_globs() {
        // Directory-prefix rules with component boundaries.
        assert!(protected_rule_matches(
            "crates/spawn-gate",
            "crates/spawn-gate/src/lib.rs"
        ));
        assert!(protected_rule_matches(
            "crates/spawn-gate/",
            "crates/spawn-gate/src/lib.rs"
        ));
        assert!(!protected_rule_matches(
            "crates/spawn-gate",
            "crates/spawn-gate-evil/src/lib.rs"
        ));
        // Exact file rule.
        assert!(protected_rule_matches("Cargo.toml", "Cargo.toml"));
        assert!(!protected_rule_matches("Cargo.toml", "Cargo.toml.bak"));
        // Segment globs.
        assert!(protected_rule_matches(
            "crates/**/Cargo.toml",
            "crates/spawn-gate/Cargo.toml"
        ));
        assert!(protected_rule_matches(
            "crates/**/Cargo.toml",
            "crates/Cargo.toml"
        ));
        assert!(!protected_rule_matches(
            "crates/**/Cargo.toml",
            "crates/spawn-gate/src/lib.rs"
        ));
        // Traversal candidates never match a positive rule (normalization
        // returns None -> false); the audit layer reports them as unsafe.
        assert!(!protected_rule_matches("crates/", "../crates/x.rs"));
    }

    #[test]
    fn audit_changed_paths_direct_enforcement_and_unsafe_candidates() {
        let rules = vec!["scripts/rsi/".to_string(), "Cargo.toml".to_string()];
        let violation = audit_changed_paths(&rules, &["scripts/rsi/gate.sh".to_string()]).unwrap();
        let violation = violation.expect("protected touch detected");
        assert_eq!(violation.reason, "candidate touches protected paths");
        assert_eq!(violation.paths, vec!["scripts/rsi/gate.sh"]);

        assert!(
            audit_changed_paths(&rules, &["src/main.rs".to_string()])
                .unwrap()
                .is_none()
        );

        // Traversal candidate -> hard error (fail closed).
        assert!(audit_changed_paths(&rules, &["../etc/passwd".to_string()]).is_err());

        // Build-time and cache-dir guards retained.
        let build = audit_changed_paths(&rules, &["crates/x/build.rs".to_string()])
            .unwrap()
            .expect("build.rs flagged");
        assert!(build.reason.contains("build-time"));
        let planted = audit_changed_paths(&rules, &["node_modules/pkg/index.js".to_string()])
            .unwrap()
            .expect("node_modules flagged");
        assert!(planted.reason.contains("node_modules"));
    }

    #[test]
    fn cache_key_tracks_glob_expanded_file_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "w4-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("crates/spawn-gate")).unwrap();
        let manifest = dir.join("crates/spawn-gate/Cargo.toml");
        std::fs::write(&manifest, b"[package]\nname = \"v1\"\n").unwrap();

        let ir_json = r#"{
          "schema_version": 1, "name": "cache", "version": 1,
          "trust_floor": {"protected_paths": [], "min_sandbox": "none",
            "require_static_audit": false, "forbid_empty_tests": false, "max_timeout_s": 100},
          "plugins": [], "policies": {},
          "stages": [
            {"id": "s", "kind": "build", "depends_on": [], "when_changed": [],
             "sandbox": "none", "timeout_s": 5, "concurrency": "serial",
             "cache_inputs": ["crates/**/Cargo.toml"], "env": {},
             "action": {"kind": "builtin", "name": "pass"}, "policy": []}
          ],
          "topo_order": ["s"]
        }"#;
        let ir = crate::framework::ir::parse_pipeline_ir(ir_json).unwrap();
        let stage = &ir.stages[0];
        let floor = EffectiveTrustFloor {
            protected_paths: vec![],
            min_sandbox: SandboxLevel::None,
            require_static_audit: false,
            forbid_empty_tests: false,
            max_timeout_s: 100,
            protected_path_sources: BTreeSet::new(),
        };
        let key_v1 = compute_stage_cache_key(stage, "builtin:pass", &floor, &[], &dir);
        // Changing a matched glob file's bytes changes the key.
        std::fs::write(&manifest, b"[package]\nname = \"v2-changed\"\n").unwrap();
        let key_v2 = compute_stage_cache_key(stage, "builtin:pass", &floor, &[], &dir);
        assert_ne!(key_v1, key_v2);

        // Adding an unrelated file does not change the key.
        std::fs::write(dir.join("crates/spawn-gate/other.txt"), b"unrelated").unwrap();
        let key_v2_again = compute_stage_cache_key(stage, "builtin:pass", &floor, &[], &dir);
        assert_eq!(key_v2, key_v2_again);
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
