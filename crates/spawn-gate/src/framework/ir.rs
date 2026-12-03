//! Canonical Gate Pipeline IR v1 (`GatePipelineIr`).
//!
//! This module is the Rust side of the shared JSON contract emitted by
//! `spawn-dsl pipeline compile` (Wave 4 Track 4A). The schema is versioned
//! (`schema_version == 1`) and every parse is fail-closed: unknown fields,
//! missing fields, malformed identifiers/paths, out-of-range bounds, and DAG
//! ordering/cycle violations all produce a structured [`IrError`] instead of
//! a partially-valid pipeline.
//!
//! The typed enums [`StageActionIr`] and [`PolicyCombinatorIr`] use the
//! flat externally-tagged JSON shapes from the contract
//! (`{"kind":"command","argv":[...]}` and
//! `{"kind":"pass_k_of_n","k":3,"n":3}`); deserialization goes through
//! private raw DTOs so validation errors carry the stage/plugin context.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The only accepted pipeline schema version.
pub const PIPELINE_SCHEMA_VERSION: u64 = 1;

/// Errors produced while parsing or validating a [`GatePipelineIr`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IrError {
    /// The JSON document could not be parsed or did not match the DTO shape.
    #[error("invalid pipeline IR JSON: {0}")]
    Json(String),
    /// `schema_version` was not [`PIPELINE_SCHEMA_VERSION`].
    #[error("schema_version must be {PIPELINE_SCHEMA_VERSION} (got {0})")]
    SchemaVersion(u64),
    /// A named field failed semantic validation.
    #[error("invalid field `{field}`: {detail}")]
    Field {
        /// Dotted/contextual field name.
        field: String,
        /// Human-readable reason.
        detail: String,
    },
    /// An identifier (stage/plugin/policy/metric name) was empty or used
    /// characters outside the conservative identifier grammar.
    #[error("invalid identifier `{value}`: {reason}")]
    Identifier {
        /// The offending identifier.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
    /// A path/glob string contained traversal, absolute-root, NUL, or
    /// control bytes.
    #[error("unsafe path/glob `{value}`: {reason}")]
    UnsafePath {
        /// The offending path string.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
    /// The stage graph or `topo_order` was inconsistent or cyclic.
    #[error("invalid pipeline DAG: {0}")]
    Dag(String),
    /// A numeric bound (k/n/timeout/retries/metric value) was out of range.
    #[error("invalid bound in `{context}`: {detail}")]
    Bound {
        /// Combinator/stage context.
        context: String,
        /// Why the bound was rejected.
        detail: String,
    },
}

/// Sandbox strength level shared by the trust floor and individual stages.
///
/// Ordering is monotonic: [`SandboxLevel::None`] is weakest,
/// [`SandboxLevel::Build`] is the build-profile confinement, and
/// [`SandboxLevel::Strict`] is the strongest platform default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxLevel {
    /// No sandbox (direct confined subprocess in a temp work directory).
    None,
    /// Build-profile bwrap confinement.
    Build,
    /// Strict scenario-profile bwrap confinement.
    Strict,
}

impl SandboxLevel {
    /// Parse the wire spelling (`strict` | `build` | `none`).
    pub fn parse_wire(value: &str) -> Result<Self, IrError> {
        match value {
            "strict" => Ok(Self::Strict),
            "build" => Ok(Self::Build),
            "none" => Ok(Self::None),
            other => Err(IrError::Field {
                field: "sandbox".to_string(),
                detail: format!("expected `strict`, `build`, or `none`, got `{other}`"),
            }),
        }
    }

    /// Canonical wire spelling.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Build => "build",
            Self::None => "none",
        }
    }

    /// Monotonic strength rank (larger = stronger confinement).
    #[must_use]
    pub fn strength(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Build => 1,
            Self::Strict => 2,
        }
    }
}

impl fmt::Display for SandboxLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// Stage workload category from the IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    /// Static analysis / AST / protected-path audit.
    StaticAudit,
    /// Compilation/build stage.
    Build,
    /// Black-box scenario stage.
    Scenario,
    /// Benchmark/measurement stage.
    Benchmark,
    /// Judge/verdict stage.
    Judge,
}

impl StageKind {
    /// Canonical wire spelling.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::StaticAudit => "static_audit",
            Self::Build => "build",
            Self::Scenario => "scenario",
            Self::Benchmark => "benchmark",
            Self::Judge => "judge",
        }
    }
}

/// Stage scheduling preference within a topological wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// Run concurrently with sibling stages in the same wave.
    Parallel,
    /// Run one at a time in topological order.
    Serial,
}

impl Concurrency {
    /// Canonical wire spelling.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::Serial => "serial",
        }
    }
}

/// Plugin execution kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// Directly executable entrypoint (shebang/binary, execute bit required).
    Executable,
    /// Shell `GateSpec` script interpreted by `sh`.
    GateSpec,
    /// Typed external HTTP judge endpoint (validated, not subprocess-run).
    HttpJudge,
}

impl PluginKind {
    /// Canonical wire spelling.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Executable => "executable",
            Self::GateSpec => "gate_spec",
            Self::HttpJudge => "http_judge",
        }
    }
}

/// Comparison operator for the `metric_guard` combinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricOp {
    /// Measured value must be `<= value * baseline[metric]`.
    LeBaselineRatio,
    /// Measured value must be `>= value * baseline[metric]`.
    GeBaselineRatio,
    /// Measured value must be `<= value` (absolute threshold).
    Le,
    /// Measured value must be `>= value` (absolute threshold).
    Ge,
}

impl MetricOp {
    /// Canonical wire spelling.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::LeBaselineRatio => "le_baseline_ratio",
            Self::GeBaselineRatio => "ge_baseline_ratio",
            Self::Le => "le",
            Self::Ge => "ge",
        }
    }

    /// Whether this operator needs a baseline metric entry.
    #[must_use]
    pub fn needs_baseline(self) -> bool {
        matches!(self, Self::LeBaselineRatio | Self::GeBaselineRatio)
    }
}

/// Project-declared trust floor inside the pipeline IR.
///
/// The platform overlay ([`crate::framework::trust::PlatformTrustFloor`])
/// can only be strengthened by these values; the merge enforces monotonicity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustFloorIr {
    /// Repo-relative protected paths/globs the project declares.
    pub protected_paths: Vec<String>,
    /// Minimum sandbox strength every stage must meet.
    pub min_sandbox: SandboxLevel,
    /// Whether static audit is required (must stay `true` under a strict floor).
    pub require_static_audit: bool,
    /// Whether empty test suites are forbidden.
    pub forbid_empty_tests: bool,
    /// Maximum allowed stage/pipeline timeout in seconds.
    pub max_timeout_s: u64,
}

/// One project plugin declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginDefIr {
    /// Unique plugin name referenced by `plugin` actions.
    pub name: String,
    /// Plugin kind.
    pub kind: PluginKind,
    /// Relative entrypoint inside `--plugin-dir`, or an HTTP(S) URL for
    /// [`PluginKind::HttpJudge`].
    pub entrypoint: String,
    /// Declared capability labels (informational/auditing).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Optional pinned SHA-256 (lower/upper hex) of the entrypoint contents.
    pub sha256: Option<String>,
}

/// A stage action: builtin kernel action, raw argv command, scenario script,
/// or a registered plugin invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageActionIr {
    /// A kernel-provided builtin (`name`, e.g. `pass`, `fail`,
    /// `static_audit`).
    Builtin {
        /// Builtin name.
        name: String,
    },
    /// Direct subprocess argv (program + arguments).
    Command {
        /// Full argv vector; `argv[0]` is the program.
        argv: Vec<String>,
    },
    /// A scenario script path relative to the IR file's directory.
    Scenario {
        /// Relative scenario path.
        path: String,
    },
    /// Invoke a registered plugin by name with extra arguments.
    Plugin {
        /// Plugin name from [`GatePipelineIr::plugins`].
        plugin: String,
        /// Arguments forwarded to the plugin.
        args: Vec<String>,
    },
}

/// One composable policy combinator attached to a stage or named policy set.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyCombinatorIr {
    /// Run the action `n` times; at least `k` runs must succeed.
    PassKOfN {
        /// Required successful runs.
        k: u64,
        /// Total runs.
        n: u64,
    },
    /// Expect a red (failing) first run followed by a green (passing) run.
    RedBeforeGreen,
    /// Retry a flaky action up to `max_retries` after the first attempt.
    RetryOnFlake {
        /// Maximum retry attempts (total attempts = 1 + `max_retries`).
        max_retries: u64,
    },
    /// Guard a parsed metric against an absolute or baseline-ratio bound.
    MetricGuard {
        /// Metric name to extract.
        metric: String,
        /// Comparison operator.
        op: MetricOp,
        /// Threshold or ratio multiplier (must be finite).
        value: f64,
    },
    /// Cross-stage quorum: at least `required` of `stages` must pass.
    Quorum {
        /// Required passing referenced stages.
        required: u64,
        /// Referenced stage ids.
        stages: Vec<String>,
    },
}

impl PolicyCombinatorIr {
    /// Wire kind name.
    #[must_use]
    pub fn kind_wire(&self) -> &'static str {
        match self {
            Self::PassKOfN { .. } => "pass_k_of_n",
            Self::RedBeforeGreen => "red_before_green",
            Self::RetryOnFlake { .. } => "retry_on_flake",
            Self::MetricGuard { .. } => "metric_guard",
            Self::Quorum { .. } => "quorum",
        }
    }

    /// Whether this combinator drives the stage attempt loop.
    #[must_use]
    pub fn drives_attempts(&self) -> bool {
        matches!(
            self,
            Self::PassKOfN { .. } | Self::RedBeforeGreen | Self::RetryOnFlake { .. }
        )
    }

    /// Validate the combinator's internal bounds and references.
    pub fn validate(&self, stage_ids: &BTreeSet<String>) -> Result<(), IrError> {
        match self {
            Self::PassKOfN { k, n } => {
                if *n == 0 {
                    return Err(IrError::Bound {
                        context: "pass_k_of_n".to_string(),
                        detail: "n must be >= 1".to_string(),
                    });
                }
                if *k == 0 || *k > *n {
                    return Err(IrError::Bound {
                        context: "pass_k_of_n".to_string(),
                        detail: format!("require 1 <= k <= n, got k={k} n={n}"),
                    });
                }
            }
            Self::RetryOnFlake { max_retries } => {
                if *max_retries > MAX_RETRY_ATTEMPTS {
                    return Err(IrError::Bound {
                        context: "retry_on_flake".to_string(),
                        detail: format!(
                            "max_retries must be <= {MAX_RETRY_ATTEMPTS} (got {max_retries})"
                        ),
                    });
                }
            }
            Self::MetricGuard { metric, value, op } => {
                validate_identifier(metric, "metric name")?;
                if !value.is_finite() {
                    return Err(IrError::Bound {
                        context: "metric_guard".to_string(),
                        detail: "value must be finite".to_string(),
                    });
                }
                if op.needs_baseline() && *value <= 0.0 {
                    return Err(IrError::Bound {
                        context: "metric_guard".to_string(),
                        detail: "baseline-ratio value must be a positive multiplier".to_string(),
                    });
                }
            }
            Self::Quorum { required, stages } => {
                if *required == 0 {
                    return Err(IrError::Bound {
                        context: "quorum".to_string(),
                        detail: "required must be >= 1".to_string(),
                    });
                }
                if stages.is_empty() {
                    return Err(IrError::Field {
                        field: "quorum.stages".to_string(),
                        detail: "quorum must name at least one stage".to_string(),
                    });
                }
                if *required > stages.len() as u64 {
                    return Err(IrError::Bound {
                        context: "quorum".to_string(),
                        detail: format!(
                            "required ({required}) cannot exceed the number of stages ({})",
                            stages.len()
                        ),
                    });
                }
                for id in stages {
                    if !stage_ids.contains(id) {
                        return Err(IrError::Field {
                            field: "quorum.stages".to_string(),
                            detail: format!("quorum references unknown stage `{id}`"),
                        });
                    }
                }
            }
            Self::RedBeforeGreen => {}
        }
        Ok(())
    }
}

/// Maximum retry budget accepted by the kernel (deterministic DoS bound).
pub const MAX_RETRY_ATTEMPTS: u64 = 16;

/// One pipeline stage definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageDefIr {
    /// Unique stage id.
    pub id: String,
    /// Stage workload kind.
    pub kind: StageKind,
    /// Stage ids that must settle before this stage runs.
    pub depends_on: Vec<String>,
    /// Glob patterns over changed paths; empty means always run.
    pub when_changed: Vec<String>,
    /// Required sandbox level for this stage.
    pub sandbox: SandboxLevel,
    /// Per-stage timeout in seconds (must be > 0 and within the floor).
    pub timeout_s: u64,
    /// Scheduling concurrency preference.
    pub concurrency: Concurrency,
    /// Cache input paths/globs bound into the stage cache key.
    pub cache_inputs: Vec<String>,
    /// Explicit environment variables forwarded to the stage process.
    pub env: BTreeMap<String, String>,
    /// The action to execute.
    pub action: StageActionIr,
    /// Inline policy combinators evaluated for this stage.
    pub policy: Vec<PolicyCombinatorIr>,
}

/// The complete validated Gate Pipeline IR v1 document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatePipelineIr {
    /// Schema version (always [`PIPELINE_SCHEMA_VERSION`]).
    pub schema_version: u64,
    /// Pipeline name.
    pub name: String,
    /// Pipeline document version.
    pub version: u64,
    /// Project trust floor declaration.
    pub trust_floor: TrustFloorIr,
    /// Declared plugins.
    pub plugins: Vec<PluginDefIr>,
    /// Named policy combinator bundles (compiled output may inline them).
    pub policies: BTreeMap<String, Vec<PolicyCombinatorIr>>,
    /// Stage definitions (declaration order; scheduling uses `topo_order`).
    pub stages: Vec<StageDefIr>,
    /// Canonical topological stage order.
    pub topo_order: Vec<String>,
}

// ---------------------------------------------------------------------------
// Strict deserialization of the flat tagged enums via raw DTOs
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAction {
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    plugin: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for StageActionIr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawAction::deserialize(deserializer)?;
        Self::from_raw(raw).map_err(serde::de::Error::custom)
    }
}

impl StageActionIr {
    fn from_raw(raw: RawAction) -> Result<Self, IrError> {
        match raw.kind.as_str() {
            "builtin" => {
                let name = raw
                    .name
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| IrError::Field {
                        field: "action.name".to_string(),
                        detail: "builtin action requires a non-empty `name`".to_string(),
                    })?;
                Ok(Self::Builtin { name })
            }
            "command" => {
                let argv = raw.argv.ok_or_else(|| IrError::Field {
                    field: "action.argv".to_string(),
                    detail: "command action requires `argv`".to_string(),
                })?;
                if argv.is_empty() {
                    return Err(IrError::Field {
                        field: "action.argv".to_string(),
                        detail: "command argv must be non-empty".to_string(),
                    });
                }
                for arg in &argv {
                    if arg.contains('\0') {
                        return Err(IrError::Field {
                            field: "action.argv".to_string(),
                            detail: "argv elements must not contain NUL bytes".to_string(),
                        });
                    }
                }
                Ok(Self::Command { argv })
            }
            "scenario" => {
                let path = raw
                    .path
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| IrError::Field {
                        field: "action.path".to_string(),
                        detail: "scenario action requires a non-empty `path`".to_string(),
                    })?;
                validate_relative_safe_path(&path)?;
                Ok(Self::Scenario { path })
            }
            "plugin" => {
                let plugin =
                    raw.plugin
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| IrError::Field {
                            field: "action.plugin".to_string(),
                            detail: "plugin action requires a non-empty `plugin` name".to_string(),
                        })?;
                let args = raw.args.unwrap_or_default();
                for arg in &args {
                    if arg.contains('\0') {
                        return Err(IrError::Field {
                            field: "action.args".to_string(),
                            detail: "plugin args must not contain NUL bytes".to_string(),
                        });
                    }
                }
                Ok(Self::Plugin { plugin, args })
            }
            other => Err(IrError::Field {
                field: "action.kind".to_string(),
                detail: format!(
                    "expected `builtin`, `command`, `scenario`, or `plugin`, got `{other}`"
                ),
            }),
        }
    }
}

impl Serialize for StageActionIr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serde_json::Map::new();
        match self {
            Self::Builtin { name } => {
                map.insert("kind".to_string(), serde_json::json!("builtin"));
                map.insert("name".to_string(), serde_json::json!(name));
            }
            Self::Command { argv } => {
                map.insert("kind".to_string(), serde_json::json!("command"));
                map.insert("argv".to_string(), serde_json::json!(argv));
            }
            Self::Scenario { path } => {
                map.insert("kind".to_string(), serde_json::json!("scenario"));
                map.insert("path".to_string(), serde_json::json!(path));
            }
            Self::Plugin { plugin, args } => {
                map.insert("kind".to_string(), serde_json::json!("plugin"));
                map.insert("plugin".to_string(), serde_json::json!(plugin));
                map.insert("args".to_string(), serde_json::json!(args));
            }
        }
        map.serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    kind: String,
    #[serde(default)]
    k: Option<u64>,
    #[serde(default)]
    n: Option<u64>,
    #[serde(default)]
    max_retries: Option<u64>,
    #[serde(default)]
    metric: Option<String>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    required: Option<u64>,
    #[serde(default)]
    stages: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for PolicyCombinatorIr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawPolicy::deserialize(deserializer)?;
        Self::from_raw(raw).map_err(serde::de::Error::custom)
    }
}

impl PolicyCombinatorIr {
    fn from_raw(raw: RawPolicy) -> Result<Self, IrError> {
        match raw.kind.as_str() {
            "pass_k_of_n" => {
                let k = raw.k.ok_or_else(|| IrError::Field {
                    field: "policy.k".to_string(),
                    detail: "pass_k_of_n requires `k`".to_string(),
                })?;
                let n = raw.n.ok_or_else(|| IrError::Field {
                    field: "policy.n".to_string(),
                    detail: "pass_k_of_n requires `n`".to_string(),
                })?;
                Ok(Self::PassKOfN { k, n })
            }
            "red_before_green" => Ok(Self::RedBeforeGreen),
            "retry_on_flake" => {
                let max_retries = raw.max_retries.ok_or_else(|| IrError::Field {
                    field: "policy.max_retries".to_string(),
                    detail: "retry_on_flake requires `max_retries`".to_string(),
                })?;
                Ok(Self::RetryOnFlake { max_retries })
            }
            "metric_guard" => {
                let metric =
                    raw.metric
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| IrError::Field {
                            field: "policy.metric".to_string(),
                            detail: "metric_guard requires a non-empty `metric`".to_string(),
                        })?;
                let op_wire = raw.op.ok_or_else(|| IrError::Field {
                    field: "policy.op".to_string(),
                    detail: "metric_guard requires `op`".to_string(),
                })?;
                let op = match op_wire.as_str() {
                    "le_baseline_ratio" => MetricOp::LeBaselineRatio,
                    "ge_baseline_ratio" => MetricOp::GeBaselineRatio,
                    "le" => MetricOp::Le,
                    "ge" => MetricOp::Ge,
                    other => {
                        return Err(IrError::Field {
                            field: "policy.op".to_string(),
                            detail: format!(
                                "expected `le_baseline_ratio`, `ge_baseline_ratio`, `le`, or `ge`, got `{other}`"
                            ),
                        });
                    }
                };
                // `value` is required by the contract; serde_json rejects
                // non-finite tokens such as NaN/Infinity at parse time.
                let value = raw.value.ok_or_else(|| IrError::Field {
                    field: "policy.value".to_string(),
                    detail: "metric_guard requires finite numeric `value`".to_string(),
                })?;
                Ok(Self::MetricGuard { metric, op, value })
            }
            "quorum" => {
                let required = raw.required.ok_or_else(|| IrError::Field {
                    field: "policy.required".to_string(),
                    detail: "quorum requires `required`".to_string(),
                })?;
                let stages = raw.stages.unwrap_or_default();
                Ok(Self::Quorum { required, stages })
            }
            other => Err(IrError::Field {
                field: "policy.kind".to_string(),
                detail: format!(
                    "expected one of pass_k_of_n, red_before_green, retry_on_flake, \
                     metric_guard, quorum; got `{other}`"
                ),
            }),
        }
    }
}

impl Serialize for PolicyCombinatorIr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serde_json::Map::new();
        map.insert("kind".to_string(), serde_json::json!(self.kind_wire()));
        match self {
            Self::PassKOfN { k, n } => {
                map.insert("k".to_string(), serde_json::json!(k));
                map.insert("n".to_string(), serde_json::json!(n));
            }
            Self::RedBeforeGreen => {}
            Self::RetryOnFlake { max_retries } => {
                map.insert("max_retries".to_string(), serde_json::json!(max_retries));
            }
            Self::MetricGuard { metric, op, value } => {
                map.insert("metric".to_string(), serde_json::json!(metric));
                map.insert("op".to_string(), serde_json::json!(op.as_wire()));
                map.insert("value".to_string(), serde_json::json!(value));
            }
            Self::Quorum { required, stages } => {
                map.insert("required".to_string(), serde_json::json!(required));
                map.insert("stages".to_string(), serde_json::json!(stages));
            }
        }
        map.serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// Shared validators
// ---------------------------------------------------------------------------

/// Conservative identifier grammar: starts alphanumeric, then up to 127 of
/// alphanumerics/`_`/`.`/`:`/`-`.
pub fn validate_identifier(value: &str, what: &str) -> Result<(), IrError> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(IrError::Identifier {
            value: value.to_string(),
            reason: format!("{what} is empty"),
        });
    };
    if !first.is_ascii_alphanumeric() {
        return Err(IrError::Identifier {
            value: value.to_string(),
            reason: format!("{what} must start with an ASCII alphanumeric character"),
        });
    }
    if value.chars().count() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
    {
        return Err(IrError::Identifier {
            value: value.to_string(),
            reason: format!(
                "{what} may contain only ASCII letters, digits, `_`, `.`, `:`, `-` \
                 and must be at most 128 characters"
            ),
        });
    }
    Ok(())
}

/// Validate a repo-relative path or glob string: no NUL/control/DEL bytes,
/// no leading `/` (absolute), and no literal `..` path component. Glob
/// metacharacters (`*`, `?`) are permitted.
pub fn validate_relative_safe_path(value: &str) -> Result<(), IrError> {
    if value.is_empty() {
        return Err(IrError::UnsafePath {
            value: value.to_string(),
            reason: "path is empty".to_string(),
        });
    }
    if value.contains('\0') || value.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}') {
        return Err(IrError::UnsafePath {
            value: value.to_string(),
            reason: "path contains NUL or control bytes".to_string(),
        });
    }
    if value.starts_with('/') {
        return Err(IrError::UnsafePath {
            value: value.to_string(),
            reason: "absolute paths are not allowed in the IR".to_string(),
        });
    }
    for component in value.split('/') {
        if component == ".." {
            return Err(IrError::UnsafePath {
                value: value.to_string(),
                reason: "path contains a `..` traversal component".to_string(),
            });
        }
    }
    Ok(())
}

/// Parse and fully validate a Gate Pipeline IR v1 JSON document.
///
/// # Errors
///
/// Returns [`IrError`] on any JSON shape mismatch or semantic validation
/// failure (fail-closed).
pub fn parse_pipeline_ir(json_text: &str) -> Result<GatePipelineIr, IrError> {
    let ir: GatePipelineIr =
        serde_json::from_str(json_text).map_err(|err| IrError::Json(err.to_string()))?;
    validate_pipeline(&ir)?;
    Ok(ir)
}

#[allow(clippy::too_many_lines)] // ordered validation passes mirror the IR contract sections
fn validate_pipeline(ir: &GatePipelineIr) -> Result<(), IrError> {
    if ir.schema_version != PIPELINE_SCHEMA_VERSION {
        return Err(IrError::SchemaVersion(ir.schema_version));
    }
    if ir.name.trim().is_empty() || ir.name.chars().any(|c| (c as u32) < 0x20) {
        return Err(IrError::Field {
            field: "name".to_string(),
            detail: "pipeline name must be non-empty and free of control bytes".to_string(),
        });
    }
    if ir.version == 0 {
        return Err(IrError::Field {
            field: "version".to_string(),
            detail: "pipeline version must be >= 1".to_string(),
        });
    }
    if ir.trust_floor.max_timeout_s == 0 {
        return Err(IrError::Bound {
            context: "trust_floor.max_timeout_s".to_string(),
            detail: "max_timeout_s must be > 0".to_string(),
        });
    }
    for path in &ir.trust_floor.protected_paths {
        validate_relative_safe_path(path)?;
    }

    // Plugins: unique ids, valid sha pins, safe file entrypoints.
    let mut plugin_names: BTreeSet<&str> = BTreeSet::new();
    for plugin in &ir.plugins {
        validate_identifier(&plugin.name, "plugin name")?;
        if !plugin_names.insert(plugin.name.as_str()) {
            return Err(IrError::Field {
                field: "plugins".to_string(),
                detail: format!("duplicate plugin name `{}`", plugin.name),
            });
        }
        for cap in &plugin.capabilities {
            if cap.is_empty() || cap.contains('\0') {
                return Err(IrError::Field {
                    field: format!("plugins.{}.capabilities", plugin.name),
                    detail: "capability labels must be non-empty and NUL-free".to_string(),
                });
            }
        }
        if let Some(sha) = &plugin.sha256
            && (sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(IrError::Field {
                field: format!("plugins.{}.sha256", plugin.name),
                detail: "pinned sha256 must be exactly 64 hex characters".to_string(),
            });
        }
        if plugin.kind != PluginKind::HttpJudge {
            validate_relative_safe_path(&plugin.entrypoint)?;
        }
    }

    // Named policy bundles are validated after stage ids are collected so
    // `quorum` can reference any stage in the document.
    let mut stage_ids: BTreeSet<String> = BTreeSet::new();
    for stage in &ir.stages {
        validate_identifier(&stage.id, "stage id")?;
        if !stage_ids.insert(stage.id.clone()) {
            return Err(IrError::Field {
                field: "stages".to_string(),
                detail: format!("duplicate stage id `{}`", stage.id),
            });
        }
        if stage.timeout_s == 0 {
            return Err(IrError::Bound {
                context: format!("stage `{}` timeout_s", stage.id),
                detail: "timeout_s must be > 0".to_string(),
            });
        }
        for key in stage.env.keys() {
            if key.is_empty() || key.contains('\0') || key.contains('=') {
                return Err(IrError::Field {
                    field: format!("stages.{}.env", stage.id),
                    detail: "environment keys must be non-empty, NUL-free, and contain no `=`"
                        .to_string(),
                });
            }
        }
        for value in stage.env.values() {
            if value.contains('\0') {
                return Err(IrError::Field {
                    field: format!("stages.{}.env", stage.id),
                    detail: "environment values must not contain NUL bytes".to_string(),
                });
            }
        }
        for pattern in &stage.when_changed {
            validate_relative_safe_path(pattern)?;
        }
        for input in &stage.cache_inputs {
            validate_relative_safe_path(input)?;
        }
        for dep in &stage.depends_on {
            if dep == &stage.id {
                return Err(IrError::Dag(format!(
                    "stage `{}` depends on itself",
                    stage.id
                )));
            }
        }
        match &stage.action {
            StageActionIr::Plugin { plugin, .. } => {
                if !plugin_names.contains(plugin.as_str()) {
                    return Err(IrError::Field {
                        field: format!("stages.{}.action.plugin", stage.id),
                        detail: format!("action references undeclared plugin `{plugin}`"),
                    });
                }
            }
            StageActionIr::Scenario { .. }
            | StageActionIr::Command { .. }
            | StageActionIr::Builtin { .. } => {}
        }
    }
    // Dependency references must resolve (stage_ids is now complete).
    for stage in &ir.stages {
        for dep in &stage.depends_on {
            if !stage_ids.contains(dep) {
                return Err(IrError::Dag(format!(
                    "stage `{}` depends on unknown stage `{dep}`",
                    stage.id
                )));
            }
        }
    }
    // Second pass: policy combinators with the complete stage id set.
    for (policy_name, combinators) in &ir.policies {
        validate_identifier(policy_name, "policy name")?;
        validate_policy_list(combinators, &stage_ids)?;
    }
    for stage in &ir.stages {
        validate_policy_list(&stage.policy, &stage_ids)?;
    }

    validate_topo_order(ir, &stage_ids)?;
    Ok(())
}

/// Validate a combinator list: bounds/references plus the at-most-one
/// attempt-driving rule that keeps multi-combinator semantics deterministic.
fn validate_policy_list(
    combinators: &[PolicyCombinatorIr],
    stage_ids: &BTreeSet<String>,
) -> Result<(), IrError> {
    let mut drivers = 0usize;
    for combinator in combinators {
        combinator.validate(stage_ids)?;
        if combinator.drives_attempts() {
            drivers += 1;
        }
    }
    if drivers > 1 {
        return Err(IrError::Field {
            field: "policy".to_string(),
            detail: "a stage/policy list may contain at most one attempt-driving \
                     combinator (pass_k_of_n, red_before_green, retry_on_flake)"
                .to_string(),
        });
    }
    Ok(())
}

/// Verify `topo_order` is a permutation of the stage ids and respects every
/// `depends_on` edge. A valid ordering of all edges proves the graph is a
/// DAG with zero cycles.
fn validate_topo_order(ir: &GatePipelineIr, stage_ids: &BTreeSet<String>) -> Result<(), IrError> {
    if ir.topo_order.len() != ir.stages.len() {
        return Err(IrError::Dag(format!(
            "topo_order has {} entries but stages has {}",
            ir.topo_order.len(),
            ir.stages.len()
        )));
    }
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, id) in ir.topo_order.iter().enumerate() {
        if !stage_ids.contains(id.as_str()) {
            return Err(IrError::Dag(format!(
                "topo_order references unknown stage `{id}`"
            )));
        }
        if seen.insert(id.as_str(), index).is_some() {
            return Err(IrError::Dag(format!(
                "topo_order contains duplicate stage `{id}`"
            )));
        }
    }
    for stage in &ir.stages {
        let stage_pos = seen[stage.id.as_str()];
        for dep in &stage.depends_on {
            let dep_pos = seen[dep.as_str()];
            if dep_pos >= stage_pos {
                return Err(IrError::Dag(format!(
                    "topo_order violates edge `{dep}` -> `{}`: dependency appears at \
                     position {dep_pos} but stage at {stage_pos}",
                    stage.id
                )));
            }
        }
    }
    Ok(())
}

/// Convenience: parse an IR from a file path.
///
/// # Errors
///
/// Returns a human-readable error string for CLI boundaries.
pub fn parse_pipeline_ir_file(path: &Path) -> Result<GatePipelineIr, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("read IR file {}: {err}", path.display()))?;
    parse_pipeline_ir(&text).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANONICAL: &str = r#"{
      "schema_version": 1,
      "name": "canonical",
      "version": 1,
      "trust_floor": {
        "protected_paths": ["scripts/rsi/gate.sh"],
        "min_sandbox": "strict",
        "require_static_audit": true,
        "forbid_empty_tests": true,
        "max_timeout_s": 3600
      },
      "plugins": [
        {"name": "sh-plugin", "kind": "executable", "entrypoint": "run.sh",
         "capabilities": ["echo"], "sha256": null}
      ],
      "policies": {
        "p3": [{"kind": "pass_k_of_n", "k": 3, "n": 3}]
      },
      "stages": [
        {"id": "a", "kind": "build", "depends_on": [], "when_changed": ["src/**"],
         "sandbox": "strict", "timeout_s": 600, "concurrency": "serial",
         "cache_inputs": ["Cargo.toml"], "env": {"K": "V"},
         "action": {"kind": "command", "argv": ["sh", "-c", "true"]},
         "policy": [{"kind": "pass_k_of_n", "k": 3, "n": 3}]},
        {"id": "b", "kind": "judge", "depends_on": ["a"], "when_changed": [],
         "sandbox": "none", "timeout_s": 30, "concurrency": "parallel",
         "cache_inputs": [], "env": {},
         "action": {"kind": "plugin", "plugin": "sh-plugin", "args": ["x"]},
         "policy": [{"kind": "metric_guard", "metric": "p99_ms", "op": "le", "value": 1.05}]}
      ],
      "topo_order": ["a", "b"]
    }"#;

    #[test]
    fn canonical_contract_parses() {
        let ir = parse_pipeline_ir(CANONICAL).expect("canonical IR valid");
        assert_eq!(ir.schema_version, 1);
        assert_eq!(ir.name, "canonical");
        assert_eq!(ir.stages.len(), 2);
        assert_eq!(ir.topo_order, vec!["a", "b"]);
        assert_eq!(ir.plugins[0].kind, PluginKind::Executable);
        match &ir.stages[1].action {
            StageActionIr::Plugin { plugin, args } => {
                assert_eq!(plugin, "sh-plugin");
                assert_eq!(args, &["x"]);
            }
            other => panic!("expected plugin action, got {other:?}"),
        }
        match &ir.stages[0].policy[0] {
            PolicyCombinatorIr::PassKOfN { k, n } => {
                assert_eq!((*k, *n), (3, 3));
            }
            other => panic!("expected pass_k_of_n, got {other:?}"),
        }
        // Canonical re-serialization keeps the flat wire shape.
        let again = serde_json::to_string(&ir).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&again).expect("reparse");
        assert_eq!(value["stages"][0]["policy"][0]["kind"], "pass_k_of_n");
        assert_eq!(value["stages"][1]["action"]["kind"], "plugin");
    }

    #[test]
    fn rejects_bad_schema_and_bounds() {
        let mut bad = CANONICAL.to_string();
        bad = bad.replace("\"schema_version\": 1", "\"schema_version\": 2");
        assert!(matches!(
            parse_pipeline_ir(&bad),
            Err(IrError::SchemaVersion(2))
        ));

        let bad_k = CANONICAL.replace("\"k\": 3, \"n\": 3", "\"k\": 4, \"n\": 3");
        assert!(parse_pipeline_ir(&bad_k).is_err());

        let bad_timeout = CANONICAL.replace("\"timeout_s\": 600", "\"timeout_s\": 0");
        assert!(parse_pipeline_ir(&bad_timeout).is_err());
    }

    #[test]
    fn rejects_traversal_and_bad_topo() {
        let traversal = CANONICAL.replace(
            "\"entrypoint\": \"run.sh\"",
            "\"entrypoint\": \"../run.sh\"",
        );
        assert!(parse_pipeline_ir(&traversal).is_err());

        let cycle_order = CANONICAL.replace(
            "\"topo_order\": [\"a\", \"b\"]",
            "\"topo_order\": [\"b\", \"a\"]",
        );
        assert!(parse_pipeline_ir(&cycle_order).is_err());

        let unknown_field = CANONICAL.replace(
            "\"name\": \"canonical\"",
            "\"name\": \"canonical\", \"bogus\": 1",
        );
        assert!(parse_pipeline_ir(&unknown_field).is_err());
    }
}
