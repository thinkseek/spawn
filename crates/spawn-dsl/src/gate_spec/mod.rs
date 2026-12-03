//! `GateSpec`: declarative black-box scenario DSL compiling to IR and POSIX `sh`.

pub mod ast;
pub mod check;
pub mod compile;
pub mod jsonpath;
pub mod lexer;
pub mod parser;

use crate::span::DslError;

pub use ast::ScenarioAst;
pub use check::check_gate_spec;
pub use compile::{CompiledScenario, compile_ir, compile_posix_sh};
pub use jsonpath::{JsonPath, JsonPathToken, parse_json_path, validate_metric_path};
pub use parser::parse_gate_spec;

/// Output of compiling a `GateSpec` scenario file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSpecBundle {
    /// Structured IR executable by `spawn-gate`.
    pub ir: CompiledScenario,
    /// Portable POSIX shell script compatible with `scripts/rsi/gate.sh`.
    pub posix_sh: String,
}

/// Lex, parse, statically validate, and compile a `GateSpec` scenario.
pub fn compile_gate_spec(src: &str) -> Result<GateSpecBundle, DslError> {
    let ast = parse_gate_spec(src)?;
    check_gate_spec(&ast)?;
    let ir = compile_ir(&ast);
    let posix_sh = compile_posix_sh(&ast);
    Ok(GateSpecBundle { ir, posix_sh })
}
