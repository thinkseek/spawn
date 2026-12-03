//! `FoldSpec`: single-source event protocol, fold state machine, and §14 causal
//! invariant language compiling to PostgreSQL SQL, Rust ADTs, and TypeScript.

pub mod ast;
pub mod check;
pub mod codegen_rust;
pub mod codegen_sql;
pub mod codegen_ts;
pub mod lexer;
pub mod parser;
pub mod safe_int;
pub mod shape;

use crate::span::DslError;

pub use ast::ProtocolSpec;
pub use check::check_fold_spec;
pub use codegen_rust::emit_rust;
pub use codegen_sql::emit_sql;
pub use codegen_ts::emit_typescript;
pub use parser::parse_fold_spec;

/// Generated multi-target artifacts for a verified `FoldSpec` protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFoldSpec {
    /// Checked protocol AST.
    pub spec: ProtocolSpec,
    /// PostgreSQL DDL and view SQL.
    pub sql: String,
    /// Pure Rust ADTs and fold reducer.
    pub rust: String,
    /// TypeScript types and runtime validators.
    pub typescript: String,
}

/// Lex, parse, type-check, causal-verify, and compile a `FoldSpec` source into
/// PostgreSQL SQL, Rust, and TypeScript.
pub fn compile_fold_spec(src: &str) -> Result<CompiledFoldSpec, DslError> {
    let spec = parse_fold_spec(src)?;
    check_fold_spec(&spec)?;
    Ok(CompiledFoldSpec {
        sql: emit_sql(&spec),
        rust: emit_rust(&spec),
        typescript: emit_typescript(&spec),
        spec,
    })
}
