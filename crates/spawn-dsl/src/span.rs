//! Source spans and formatted DSL diagnostics.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Byte and 1-based line/column span in DSL source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Span {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Byte start offset.
    pub start: usize,
    /// Byte end offset.
    pub end: usize,
}

/// Syntax, type, or causal-invariant error produced while compiling a DSL file.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslError {
    /// Source location.
    pub span: Span,
    /// Human-readable error explanation.
    pub message: String,
}

impl DslError {
    /// Construct a new error at `span`.
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}

impl fmt::Display for DslError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.span.line, self.span.col, self.message)
    }
}
