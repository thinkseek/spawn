//! Lowering a checked [`PipelineAst`] to the shared `GatePipelineIr` JSON v1
//! contract.
//!
//! The wire schema here is the exact contract shared with Track 4B
//! (`spawn-gate pipeline-plan` / `pipeline-run`): `schema_version: 1`,
//! snake_case enum strings, internally-tagged `kind` objects for actions and
//! combinators, and `BTreeMap`-backed `policies`/`env` so serialized output
//! is deterministic regardless of source declaration order. The pretty JSON
//! renderer appends a single trailing newline, matching the other
//! `spawn-dsl` generated artifacts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pipeline::ast::{
    ActionAst, CombinatorAst, Concurrency, MetricOp, PipelineAst, PluginAst, PluginKind,
    SandboxLevel, StageAst, StageKind, StagePolicyAst,
};
use crate::pipeline::check::check_pipeline;
use crate::pipeline::parser::parse_pipeline;
use crate::span::{DslError, Span};

/// The GatePipelineIr schema version implemented by this compiler.
pub const SCHEMA_VERSION: u32 = 1;

/// Sandbox level wire enum (`none` < `build` < `strict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxIr {
    /// No isolation.
    None,
    /// Build-level isolation.
    Build,
    /// Strict allowlist isolation.
    Strict,
}

impl From<SandboxLevel> for SandboxIr {
    fn from(level: SandboxLevel) -> Self {
        match level {
            SandboxLevel::None => Self::None,
            SandboxLevel::Build => Self::Build,
            SandboxLevel::Strict => Self::Strict,
        }
    }
}

/// Stage scheduling concurrency wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyIr {
    /// Serial execution.
    Serial,
    /// Parallel fan-out.
    Parallel,
}

impl From<Concurrency> for ConcurrencyIr {
    fn from(concurrency: Concurrency) -> Self {
        match concurrency {
            Concurrency::Serial => Self::Serial,
            Concurrency::Parallel => Self::Parallel,
        }
    }
}

/// Plugin kind wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKindIr {
    /// Local executable.
    Executable,
    /// GateSpec scenario.
    GateSpec,
    /// HTTP judge.
    HttpJudge,
}

impl From<PluginKind> for PluginKindIr {
    fn from(kind: PluginKind) -> Self {
        match kind {
            PluginKind::Executable => Self::Executable,
            PluginKind::GateSpec => Self::GateSpec,
            PluginKind::HttpJudge => Self::HttpJudge,
        }
    }
}

/// Stage kind wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKindIr {
    /// Static audit.
    StaticAudit,
    /// Build.
    Build,
    /// Scenario/test.
    Scenario,
    /// Benchmark.
    Benchmark,
    /// Judge.
    Judge,
}

impl From<StageKind> for StageKindIr {
    fn from(kind: StageKind) -> Self {
        match kind {
            StageKind::StaticAudit => Self::StaticAudit,
            StageKind::Build => Self::Build,
            StageKind::Scenario => Self::Scenario,
            StageKind::Benchmark => Self::Benchmark,
            StageKind::Judge => Self::Judge,
        }
    }
}

/// Metric comparison operator wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricOpIr {
    /// `<= baseline * ratio`.
    LeBaselineRatio,
    /// `>= baseline * ratio`.
    GeBaselineRatio,
    /// `<= value`.
    Le,
    /// `>= value`.
    Ge,
}

impl From<MetricOp> for MetricOpIr {
    fn from(op: MetricOp) -> Self {
        match op {
            MetricOp::LeBaselineRatio => Self::LeBaselineRatio,
            MetricOp::GeBaselineRatio => Self::GeBaselineRatio,
            MetricOp::Le => Self::Le,
            MetricOp::Ge => Self::Ge,
        }
    }
}

/// One composable policy combinator in the wire IR.
///
/// Internally tagged with `"kind"`; the tag serializes first and the variant
/// fields follow in declaration order, matching the shared v1 contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyCombinatorIr {
    /// `{ "kind": "pass_k_of_n", "k": .., "n": .. }`.
    PassKOfN {
        /// Required passing count.
        k: u32,
        /// Total count.
        n: u32,
    },
    /// `{ "kind": "red_before_green" }`.
    RedBeforeGreen,
    /// `{ "kind": "retry_on_flake", "max_retries": .. }`.
    RetryOnFlake {
        /// Maximum retries.
        max_retries: u32,
    },
    /// `{ "kind": "metric_guard", "metric": .., "op": .., "value": .. }`.
    MetricGuard {
        /// Metric name.
        metric: String,
        /// Comparison operator.
        op: MetricOpIr,
        /// Ratio or absolute threshold.
        value: f64,
    },
    /// `{ "kind": "quorum", "required": .., "stages": [..] }`.
    Quorum {
        /// Required agreeing stages.
        required: u32,
        /// Referenced stage ids.
        stages: Vec<String>,
    },
}

impl From<&CombinatorAst> for PolicyCombinatorIr {
    fn from(combinator: &CombinatorAst) -> Self {
        match combinator {
            CombinatorAst::PassKOfN { k, n, .. } => Self::PassKOfN { k: *k, n: *n },
            CombinatorAst::RedBeforeGreen { .. } => Self::RedBeforeGreen,
            CombinatorAst::RetryOnFlake { max_retries, .. } => Self::RetryOnFlake {
                max_retries: *max_retries,
            },
            CombinatorAst::MetricGuard {
                metric, op, value, ..
            } => Self::MetricGuard {
                metric: metric.clone(),
                op: (*op).into(),
                value: *value,
            },
            CombinatorAst::Quorum {
                required, stages, ..
            } => Self::Quorum {
                required: *required,
                stages: stages.iter().map(|s| s.value.clone()).collect(),
            },
        }
    }
}

/// A stage action in the wire IR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionIr {
    /// `{ "kind": "builtin", "name": .. }`.
    Builtin {
        /// Built-in action name.
        name: String,
    },
    /// `{ "kind": "command", "argv": [..] }`.
    Command {
        /// Full argv vector (program first).
        argv: Vec<String>,
    },
    /// `{ "kind": "scenario", "path": .. }`.
    Scenario {
        /// Scenario path.
        path: String,
    },
    /// `{ "kind": "plugin", "plugin": .., "args": [..] }`.
    Plugin {
        /// Referenced plugin name.
        plugin: String,
        /// Plugin arguments.
        args: Vec<String>,
    },
}

impl From<&ActionAst> for ActionIr {
    fn from(action: &ActionAst) -> Self {
        match action {
            ActionAst::Builtin { name, .. } => Self::Builtin {
                name: name.value.clone(),
            },
            ActionAst::Command { argv, .. } => Self::Command {
                argv: argv.iter().map(|a| a.value.clone()).collect(),
            },
            ActionAst::Scenario { path, .. } => Self::Scenario {
                path: path.value.clone(),
            },
            ActionAst::Plugin { plugin, args, .. } => Self::Plugin {
                plugin: plugin.value.clone(),
                args: args.iter().map(|a| a.value.clone()).collect(),
            },
        }
    }
}

/// Trust floor block in the wire IR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustFloorIr {
    /// Protected path/glob patterns.
    pub protected_paths: Vec<String>,
    /// Minimum sandbox level.
    pub min_sandbox: SandboxIr,
    /// Whether a static audit stage is required.
    pub require_static_audit: bool,
    /// Whether empty test stages are forbidden.
    pub forbid_empty_tests: bool,
    /// Maximum stage timeout in seconds.
    pub max_timeout_s: u32,
}

/// Plugin declaration in the wire IR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginIr {
    /// Plugin name.
    pub name: String,
    /// Plugin kind.
    pub kind: PluginKindIr,
    /// Entrypoint path or URL.
    pub entrypoint: String,
    /// Capability labels.
    pub capabilities: Vec<String>,
    /// Expected artifact SHA-256, or `null` when unspecified.
    pub sha256: Option<String>,
}

impl From<&PluginAst> for PluginIr {
    fn from(plugin: &PluginAst) -> Self {
        Self {
            name: plugin.name.value.clone(),
            kind: plugin.kind.into(),
            entrypoint: plugin.entrypoint.value.clone(),
            capabilities: plugin
                .capabilities
                .iter()
                .map(|c| c.value.clone())
                .collect(),
            sha256: plugin.sha256.as_ref().map(|s| s.value.clone()),
        }
    }
}

/// Stage in the wire IR. Field order matches the shared v1 contract exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageIr {
    /// Stage id.
    pub id: String,
    /// Stage kind.
    pub kind: StageKindIr,
    /// Dependency stage ids.
    pub depends_on: Vec<String>,
    /// Changed-path triggers.
    pub when_changed: Vec<String>,
    /// Effective sandbox level (stage override or trust floor minimum).
    pub sandbox: SandboxIr,
    /// Timeout in seconds.
    pub timeout_s: u32,
    /// Concurrency hint.
    pub concurrency: ConcurrencyIr,
    /// Cache input patterns.
    pub cache_inputs: Vec<String>,
    /// Environment variables (sorted keys for deterministic output).
    pub env: BTreeMap<String, String>,
    /// Stage action.
    pub action: ActionIr,
    /// Flattened policy combinator array.
    pub policy: Vec<PolicyCombinatorIr>,
}

impl StageIr {
    fn from_ast(stage: &StageAst, floor_min_sandbox: SandboxLevel) -> Self {
        let sandbox = stage.sandbox.unwrap_or(floor_min_sandbox);
        let concurrency = stage.concurrency.unwrap_or(Concurrency::Serial);
        let env = stage
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect::<BTreeMap<_, _>>();
        let policy = match &stage.policy {
            // No policy, or a named reference: named chains are flattened by
            // [`compile_ir`] once the policy map is built, so start empty here.
            None | Some(StagePolicyAst::Named(_)) => Vec::new(),
            Some(StagePolicyAst::Inline(combinators)) => {
                combinators.iter().map(PolicyCombinatorIr::from).collect()
            }
        };
        Self {
            id: stage.id.value.clone(),
            kind: stage.kind.into(),
            depends_on: stage.depends_on.iter().map(|d| d.value.clone()).collect(),
            when_changed: stage.when_changed.iter().map(|g| g.value.clone()).collect(),
            sandbox: sandbox.into(),
            timeout_s: stage.timeout_s,
            concurrency: concurrency.into(),
            cache_inputs: stage.cache_inputs.iter().map(|c| c.value.clone()).collect(),
            env,
            action: ActionIr::from(&stage.action),
            policy,
        }
    }
}

/// The shared `GatePipelineIr` JSON v1 document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatePipelineIr {
    /// Schema contract version (always `1`).
    pub schema_version: u32,
    /// Pipeline name.
    pub name: String,
    /// Pipeline format version (always `1`).
    pub version: u32,
    /// Trust floor.
    pub trust_floor: TrustFloorIr,
    /// Plugin declarations.
    pub plugins: Vec<PluginIr>,
    /// Named policy definitions (sorted keys, deterministic).
    pub policies: BTreeMap<String, Vec<PolicyCombinatorIr>>,
    /// Stages in source declaration order.
    pub stages: Vec<StageIr>,
    /// Deterministic topological execution order.
    pub topo_order: Vec<String>,
}

/// Lower a checked AST and its computed topo order into the wire IR.
pub fn compile_ir(ast: &PipelineAst, topo_order: &[String]) -> GatePipelineIr {
    let policies: BTreeMap<String, Vec<PolicyCombinatorIr>> = ast
        .policies
        .iter()
        .map(|policy| {
            (
                policy.name.value.clone(),
                policy
                    .combinators
                    .iter()
                    .map(PolicyCombinatorIr::from)
                    .collect(),
            )
        })
        .collect();

    let stages = ast
        .stages
        .iter()
        .map(|stage| {
            let mut ir = StageIr::from_ast(stage, ast.trust_floor.min_sandbox);
            if let Some(StagePolicyAst::Named(name)) = &stage.policy {
                ir.policy = policies.get(&name.value).cloned().unwrap_or_default();
            }
            ir
        })
        .collect();

    GatePipelineIr {
        schema_version: SCHEMA_VERSION,
        name: ast.name.clone(),
        version: ast.version,
        trust_floor: TrustFloorIr {
            protected_paths: ast
                .trust_floor
                .protected_paths
                .iter()
                .map(|p| p.value.clone())
                .collect(),
            min_sandbox: ast.trust_floor.min_sandbox.into(),
            require_static_audit: ast.trust_floor.require_static_audit,
            forbid_empty_tests: ast.trust_floor.forbid_empty_tests,
            max_timeout_s: ast.trust_floor.max_timeout_s,
        },
        plugins: ast.plugins.iter().map(PluginIr::from).collect(),
        policies,
        stages,
        topo_order: topo_order.to_vec(),
    }
}

/// Render the IR as pretty JSON with a trailing newline (the committed
/// artifact format).
pub fn render_pipeline_json(ir: &GatePipelineIr) -> Result<String, serde_json::Error> {
    let mut rendered = serde_json::to_string_pretty(ir)?;
    rendered.push('\n');
    Ok(rendered)
}

/// Output of compiling a `.pipeline` file.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineBundle {
    /// The shared GatePipelineIr document.
    pub ir: GatePipelineIr,
    /// Pretty JSON rendering with trailing newline.
    pub ir_json: String,
}

/// Lex, parse, statically check, and compile a `.pipeline` source string.
///
/// This is the single entry point used by the CLI and the integration tests;
/// the checker's deterministic topo order is embedded as `topo_order`.
pub fn compile_pipeline(src: &str) -> Result<PipelineBundle, DslError> {
    let ast = parse_pipeline(src)?;
    let topo_order = check_pipeline(&ast)?;
    let ir = compile_ir(&ast, &topo_order);
    let ir_json = render_pipeline_json(&ir).map_err(|err| {
        DslError::new(
            Span::default(),
            format!("failed to serialize pipeline IR: {err}"),
        )
    })?;
    Ok(PipelineBundle { ir, ir_json })
}
