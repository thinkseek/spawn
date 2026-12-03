//! AST for the Dynamic Gate Pipeline DSL (`.pipeline` files).
//!
//! The AST is the source-spanned syntax tree produced by
//! [`crate::pipeline::parser::parse_pipeline`]. [`crate::pipeline::check`]
//! performs the static safety and semantic checks, and
//! [`crate::pipeline::compile`] lowers a checked AST to the shared
//! `GatePipelineIr` JSON v1 contract consumed by `spawn-gate`
//! (`pipeline-plan` / `pipeline-run`).

use crate::span::Span;

/// A parsed value paired with the source span of its literal.
///
/// Spanned references (stage ids, plugin names, paths, ...) let the checker
/// point diagnostics at the exact token the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spanned<T> {
    /// The parsed value.
    pub value: T,
    /// Source span of the literal.
    pub span: Span,
}

impl<T> Spanned<T> {
    /// Wrap `value` with its source `span`.
    pub fn new(value: T, span: Span) -> Self {
        Self { value, span }
    }
}

/// Sandbox isolation level. The rank order is `none < build < strict`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxLevel {
    /// No isolation (least trusted).
    None,
    /// Build-level isolation (workspace/build mounts, e.g. a bwrap build profile).
    Build,
    /// Strict isolation (fresh tmpfs newroot with allowlist binds).
    Strict,
}

impl SandboxLevel {
    /// Parse the DSL string form (`"none"`, `"build"`, `"strict"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "none" => Some(Self::None),
            "build" => Some(Self::Build),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    /// Numeric rank used for trust-floor comparison.
    ///
    /// Higher means stronger isolation; a stage must carry a rank at least as
    /// high as `trust_floor.min_sandbox`.
    pub fn rank(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Build => 1,
            Self::Strict => 2,
        }
    }

    /// Canonical wire string used in `GatePipelineIr`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Build => "build",
            Self::Strict => "strict",
        }
    }
}

/// Stage scheduling concurrency hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    /// Stage actions run one at a time (safe default).
    Serial,
    /// Stage actions may fan out concurrently.
    Parallel,
}

impl Concurrency {
    /// Parse the DSL string form (`"serial"`, `"parallel"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "serial" => Some(Self::Serial),
            "parallel" => Some(Self::Parallel),
            _ => None,
        }
    }

    /// Canonical wire string used in `GatePipelineIr`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Parallel => "parallel",
        }
    }
}

/// Plugin execution kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    /// A local executable invoked with argv.
    Executable,
    /// A `GateSpec` scenario file compiled/run by the gate engine.
    GateSpec,
    /// An HTTP judge endpoint returning a verdict.
    HttpJudge,
}

impl PluginKind {
    /// Parse the DSL string form.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "executable" => Some(Self::Executable),
            "gate_spec" => Some(Self::GateSpec),
            "http_judge" => Some(Self::HttpJudge),
            _ => None,
        }
    }

    /// Canonical wire string used in `GatePipelineIr`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Executable => "executable",
            Self::GateSpec => "gate_spec",
            Self::HttpJudge => "http_judge",
        }
    }
}

/// Pipeline stage kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    /// Static analysis / audit (lint, typecheck, AST checks).
    StaticAudit,
    /// Compilation / build.
    Build,
    /// Executed scenario / test suite.
    Scenario,
    /// Benchmark / performance measurement.
    Benchmark,
    /// Final judging / voting stage.
    Judge,
}

impl StageKind {
    /// Parse the DSL string form.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "static_audit" => Some(Self::StaticAudit),
            "build" => Some(Self::Build),
            "scenario" => Some(Self::Scenario),
            "benchmark" => Some(Self::Benchmark),
            "judge" => Some(Self::Judge),
            _ => None,
        }
    }

    /// Canonical wire string used in `GatePipelineIr`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaticAudit => "static_audit",
            Self::Build => "build",
            Self::Scenario => "scenario",
            Self::Benchmark => "benchmark",
            Self::Judge => "judge",
        }
    }
}

/// Metric guard comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricOp {
    /// `metric <= baseline * ratio` (upper bound relative to baseline).
    LeBaselineRatio,
    /// `metric >= baseline * ratio` (lower bound relative to baseline).
    GeBaselineRatio,
    /// `metric <= value` (absolute upper bound).
    Le,
    /// `metric >= value` (absolute lower bound).
    Ge,
}

impl MetricOp {
    /// Canonical wire string used in `GatePipelineIr`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeBaselineRatio => "le_baseline_ratio",
            Self::GeBaselineRatio => "ge_baseline_ratio",
            Self::Le => "le",
            Self::Ge => "ge",
        }
    }
}

/// A composable policy combinator.
///
/// Combinators are the reusable building blocks of stage policy arrays: a
/// named `policy` definition is a chain of these, and a stage's `policy`
/// either references one by identifier or declares an inline chain.
#[derive(Debug, Clone, PartialEq)]
pub enum CombinatorAst {
    /// `pass(<k> of <n>)`: at least `k` of `n` votes/checks must pass.
    PassKOfN {
        /// Required passing count.
        k: u32,
        /// Total vote/check count.
        n: u32,
        /// Source span of the `pass` keyword.
        span: Span,
    },
    /// `red_before_green`: a failing (red) regression scenario must be
    /// demonstrated before the fix turns it green.
    RedBeforeGreen {
        /// Source span of the keyword.
        span: Span,
    },
    /// `retry_on_flake(<max_retries>)`: retry flaky failures up to the cap.
    RetryOnFlake {
        /// Maximum number of retries.
        max_retries: u32,
        /// Source span of the keyword.
        span: Span,
    },
    /// `metric_guard "<metric>" <op> <rhs>`: guard a numeric metric.
    MetricGuard {
        /// Metric name (e.g. `p99_ms`).
        metric: String,
        /// Comparison operator (baseline-ratio or absolute).
        op: MetricOp,
        /// Ratio (for baseline forms) or absolute threshold.
        value: f64,
        /// Source span of the `metric_guard` keyword.
        span: Span,
    },
    /// `quorum(<required> of ["stage_a", ...])`: require `required` of the
    /// referenced stages to agree/pass.
    Quorum {
        /// Required agreeing stage count.
        required: u32,
        /// Referenced stage ids.
        stages: Vec<Spanned<String>>,
        /// Source span of the `quorum` keyword.
        span: Span,
    },
}

impl CombinatorAst {
    /// Source span of the combinator's leading keyword.
    pub fn span(&self) -> Span {
        match self {
            Self::PassKOfN { span, .. }
            | Self::RedBeforeGreen { span }
            | Self::RetryOnFlake { span, .. }
            | Self::MetricGuard { span, .. }
            | Self::Quorum { span, .. } => *span,
        }
    }
}

/// The `trust_floor { ... }` block: global safety bounds every stage must
/// satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustFloorAst {
    /// Source span of the `trust_floor` keyword.
    pub span: Span,
    /// Protected path/glob patterns.
    pub protected_paths: Vec<Spanned<String>>,
    /// Minimum allowed stage sandbox level.
    pub min_sandbox: SandboxLevel,
    /// Whether the pipeline must include a `static_audit` stage.
    pub require_static_audit: bool,
    /// Whether test stages must not be empty.
    pub forbid_empty_tests: bool,
    /// Maximum allowed stage timeout in seconds.
    pub max_timeout_s: u32,
    /// Source span of `max_timeout_s`.
    pub max_timeout_span: Span,
}

/// A `plugin "<name>" { ... }` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAst {
    /// Plugin name (unique within the pipeline).
    pub name: Spanned<String>,
    /// Plugin kind.
    pub kind: PluginKind,
    /// Source span of the `kind` value string.
    pub kind_span: Span,
    /// Entrypoint (path for executable/gate_spec, URL for http_judge).
    pub entrypoint: Spanned<String>,
    /// Declared capability labels.
    pub capabilities: Vec<Spanned<String>>,
    /// Optional expected SHA-256 of the entrypoint artifact.
    pub sha256: Option<Spanned<String>>,
    /// Source span of the `plugin` keyword.
    pub span: Span,
}

/// A named policy definition: `policy <ident> = <combinator> (+ ...)*;`.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyDefAst {
    /// Policy identifier.
    pub name: Spanned<String>,
    /// Combinator chain in source order.
    pub combinators: Vec<CombinatorAst>,
    /// Source span of the `policy` keyword.
    pub span: Span,
}

/// A stage environment assignment `env KEY = "VALUE";`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvAssign {
    /// Environment variable name.
    pub key: String,
    /// Source span of the key.
    pub key_span: Span,
    /// Environment variable value.
    pub value: String,
    /// Source span of the value string.
    pub value_span: Span,
}

/// A stage action expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAst {
    /// `builtin("<name>")`.
    Builtin {
        /// Built-in action name.
        name: Spanned<String>,
        /// Source span of the `builtin` keyword.
        span: Span,
    },
    /// `command("argv0", "arg1", ...)`: the full argv vector.
    Command {
        /// Command and arguments (first element is the program).
        argv: Vec<Spanned<String>>,
        /// Source span of the `command` keyword.
        span: Span,
    },
    /// `scenario("<path>")`.
    Scenario {
        /// Scenario spec/script path.
        path: Spanned<String>,
        /// Source span of the `scenario` keyword.
        span: Span,
    },
    /// `plugin("<name>", "arg", ...)`: reference a declared plugin.
    Plugin {
        /// Referenced plugin name.
        plugin: Spanned<String>,
        /// Arguments passed to the plugin.
        args: Vec<Spanned<String>>,
        /// Source span of the `plugin` keyword.
        span: Span,
    },
}

/// A stage's `policy` clause: either a named policy reference or an inline
/// combinator chain.
#[derive(Debug, Clone, PartialEq)]
pub enum StagePolicyAst {
    /// `policy = <ident>;` referencing a top-level policy definition.
    Named(Spanned<String>),
    /// `policy = <combinator> (+ <combinator>)*;` inline chain.
    Inline(Vec<CombinatorAst>),
}

/// A `stage "<id>" { ... }` declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct StageAst {
    /// Stage identifier (unique within the pipeline).
    pub id: Spanned<String>,
    /// Source span of the `stage` keyword.
    pub span: Span,
    /// Stage kind.
    pub kind: StageKind,
    /// Source span of the `kind` value string.
    pub kind_span: Span,
    /// Stage ids this stage depends on.
    pub depends_on: Vec<Spanned<String>>,
    /// Changed-path globs that trigger this stage.
    pub when_changed: Vec<Spanned<String>>,
    /// Optional sandbox override (defaults to the trust floor minimum).
    pub sandbox: Option<SandboxLevel>,
    /// Source span of the `sandbox` value.
    pub sandbox_span: Option<Span>,
    /// Timeout in seconds (required, must be positive).
    pub timeout_s: u32,
    /// Source span of `timeout_s`.
    pub timeout_span: Span,
    /// Optional concurrency hint (defaults to serial).
    pub concurrency: Option<Concurrency>,
    /// Source span of the `concurrency` value.
    pub concurrency_span: Option<Span>,
    /// Cache input path/glob patterns.
    pub cache_inputs: Vec<Spanned<String>>,
    /// Environment assignments.
    pub env: Vec<EnvAssign>,
    /// Stage action (required).
    pub action: ActionAst,
    /// Optional policy clause.
    pub policy: Option<StagePolicyAst>,
}

/// Parsed `.pipeline` file.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineAst {
    /// Pipeline display name.
    pub name: String,
    /// Source span of the name string.
    pub name_span: Span,
    /// Declared pipeline format version (must be `1`).
    pub version: u32,
    /// Source span of the version integer.
    pub version_span: Span,
    /// Source span of the `pipeline` keyword.
    pub span: Span,
    /// Trust floor block (required).
    pub trust_floor: TrustFloorAst,
    /// Plugin declarations in source order.
    pub plugins: Vec<PluginAst>,
    /// Named policy definitions in source order.
    pub policies: Vec<PolicyDefAst>,
    /// Stage declarations in source order.
    pub stages: Vec<StageAst>,
}
