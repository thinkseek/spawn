//! `GateSpec` AST nodes.

use serde::{Deserialize, Serialize};

use crate::span::Span;

/// Flags declared on the scenario header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScenarioFlags {
    /// Emit `# rsi: ratchet`.
    pub ratchet: bool,
    /// Emit `# rsi: task-only`.
    pub task_only: bool,
}

/// Environment variable assignment `env KEY = "VALUE";`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvAssign {
    /// Environment variable name.
    pub key: String,
    /// Environment variable literal value.
    pub value: String,
    /// Source span.
    pub span: Span,
}

/// Top-level `scenario "<name>" [flags] { ... }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioAst {
    /// Scenario name (e.g., `180` or `check-version`).
    pub name: String,
    /// Header flags.
    pub flags: ScenarioFlags,
    /// Environment variables set before running steps.
    pub env: Vec<EnvAssign>,
    /// Ordered execution and assertion steps.
    pub steps: Vec<StepAst>,
    /// Source span.
    pub span: Span,
}

/// `step "<label>" { ... }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepAst {
    /// Step label.
    pub label: String,
    /// Ordered statements inside the step.
    pub stmts: Vec<StepStmt>,
    /// Source span.
    pub span: Span,
}

/// Statement inside a `GateSpec` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StepStmt {
    /// `run "cmd" "arg1" ...;`
    Run {
        /// Command and arguments.
        argv: Vec<String>,
        /// Source span.
        span: Span,
    },
    /// `submit agent="a" session="s" action="...";`
    Submit {
        /// Agent ID.
        agent: String,
        /// Session ID.
        session: String,
        /// JSON action string.
        action: String,
        /// Source span.
        span: Span,
    },
    /// `tick_until state="waiting" timeout_s=30 [session="s1"];`
    TickUntil {
        /// Expected semantic state (`working`, `waiting`, `blocked`, `completed`).
        state: String,
        /// Maximum seconds to wait.
        timeout_s: u32,
        /// Optional structured session id matched against `spawn status --json`.
        /// When absent, any live session in `state` satisfies the wait.
        session: Option<String>,
        /// Source span.
        span: Span,
    },
    /// `assert_exit 0;`
    AssertExit {
        /// Expected exit status.
        code: i32,
        /// Source span.
        span: Span,
    },
    /// `assert_stdout_contains "needle";`
    AssertStdoutContains {
        /// Expected substring.
        needle: String,
        /// Source span.
        span: Span,
    },
    /// `assert_json_eq "$.verdict" "accepted";`
    AssertJsonEq {
        /// Simple JSON path (`$.a.b`).
        json_path: String,
        /// Expected scalar string.
        expected: String,
        /// Source span.
        span: Span,
    },
    /// `metric "<name>" from_json "$.ms";`
    Metric {
        /// Metric name (`[A-Za-z0-9_]+`).
        name: String,
        /// JSON field path holding numeric value.
        from_json: String,
        /// Source span.
        span: Span,
    },
}
