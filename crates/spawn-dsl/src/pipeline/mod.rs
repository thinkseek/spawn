//! Dynamic Gate Pipeline DSL & composable policy combinators (Wave 4 Track 4A).
//!
//! The `.pipeline` language describes a multi-stage gate pipeline: a
//! [`TrustFloorAst`](ast::TrustFloorAst) with global sandbox/timeout bounds,
//! reusable [`PluginAst`](ast::PluginAst) declarations, named
//! [`PolicyDefAst`](ast::PolicyDefAst) combinator chains
//! (`pass(k of n)`, `red_before_green`, `retry_on_flake`, `metric_guard`,
//! `quorum`), and [`StageAst`](ast::StageAst) nodes wired by `depends_on`
//! into a deterministic DAG.
//!
//! The compiler pipeline is:
//!
//! 1. [`lexer::lex`] — tokenize (strings, ints/floats, operators, arrays);
//! 2. [`parser::parse_pipeline`] — recursive-descent AST with source spans;
//! 3. [`check::check_pipeline`] — hygiene, reference/bounds/floor checks and
//!    deterministic Kahn topo order with exact cycle reporting;
//! 4. [`compile::compile_pipeline`] — lower to the shared
//!    [`GatePipelineIr`](compile::GatePipelineIr) JSON v1 document.
//!
//! The JSON schema is the byte-shared contract with Track 4B
//! (`spawn-gate pipeline-plan` / `pipeline-run`); `policies` and `env` use
//! sorted `BTreeMap`s and the pretty renderer appends one newline, so
//! compiled artifacts are 100% deterministic.

pub mod ast;
pub mod check;
pub mod compile;
pub mod lexer;
pub mod parser;

pub use ast::{
    ActionAst, CombinatorAst, Concurrency, EnvAssign, MetricOp, PipelineAst, PluginAst, PluginKind,
    PolicyDefAst, SandboxLevel, Spanned, StageAst, StageKind, StagePolicyAst, TrustFloorAst,
};
pub use check::check_pipeline;
pub use compile::{
    ActionIr, ConcurrencyIr, GatePipelineIr, MetricOpIr, PipelineBundle, PluginIr, PluginKindIr,
    PolicyCombinatorIr, SandboxIr, StageIr, StageKindIr, TrustFloorIr, compile_ir,
    compile_pipeline, render_pipeline_json,
};
pub use parser::parse_pipeline;
