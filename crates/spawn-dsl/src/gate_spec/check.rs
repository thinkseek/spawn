//! Static semantic checks for `GateSpec`.

use std::collections::BTreeSet;

use crate::gate_spec::ast::{ScenarioAst, StepStmt};
use crate::span::DslError;

/// Validate scenario header flags, step names, assertions, and identifiers.
pub fn check_gate_spec(ast: &ScenarioAst) -> Result<(), DslError> {
    if ast.name.trim().is_empty() {
        return Err(DslError::new(ast.span, "scenario name cannot be empty"));
    }
    if has_control_char(&ast.name) {
        return Err(DslError::new(
            ast.span,
            "scenario name must not contain newlines or control characters",
        ));
    }
    if ast.flags.ratchet && ast.flags.task_only {
        return Err(DslError::new(
            ast.span,
            "scenario cannot declare both `ratchet` and `task_only`",
        ));
    }
    if ast.steps.is_empty() {
        return Err(DslError::new(
            ast.span,
            "scenario must contain at least one `step`",
        ));
    }

    let mut env_keys = BTreeSet::new();
    for e in &ast.env {
        if !is_shell_var_name(&e.key) {
            return Err(DslError::new(
                e.span,
                format!("invalid shell env variable name `{}`", e.key),
            ));
        }
        if !env_keys.insert(e.key.as_str()) {
            return Err(DslError::new(
                e.span,
                format!("duplicate env variable `{}`", e.key),
            ));
        }
    }

    let mut step_labels = BTreeSet::new();
    let mut has_assertion = false;
    for step in &ast.steps {
        if has_control_char(&step.label) {
            return Err(DslError::new(
                step.span,
                format!(
                    "step label `{}` must not contain newlines or control characters",
                    step.label
                ),
            ));
        }
        if !step_labels.insert(step.label.as_str()) {
            return Err(DslError::new(
                step.span,
                format!("duplicate step label `{}`", step.label),
            ));
        }
        if step.stmts.is_empty() {
            return Err(DslError::new(
                step.span,
                format!("step `{}` cannot be empty", step.label),
            ));
        }
        for stmt in &step.stmts {
            check_stmt(stmt, &mut has_assertion)?;
        }
    }

    if !has_assertion {
        return Err(DslError::new(
            ast.span,
            "scenario must include at least one `assert_*` statement",
        ));
    }
    Ok(())
}

fn check_stmt(stmt: &StepStmt, has_assertion: &mut bool) -> Result<(), DslError> {
    match stmt {
        StepStmt::Run { argv, span } => {
            if argv.is_empty() {
                return Err(DslError::new(*span, "`run` requires at least a command"));
            }
        }
        StepStmt::Submit { action, span, .. } => {
            if serde_json::from_str::<serde_json::Value>(action).is_err() {
                return Err(DslError::new(*span, "`submit` action must be valid JSON"));
            }
        }
        StepStmt::TickUntil {
            state,
            timeout_s,
            span,
        } => {
            if *timeout_s == 0 {
                return Err(DslError::new(*span, "`tick_until` timeout_s must be > 0"));
            }
            if !matches!(
                state.as_str(),
                "working" | "waiting" | "blocked" | "completed"
            ) {
                return Err(DslError::new(
                    *span,
                    format!("unknown semantic state `{state}` in tick_until"),
                ));
            }
        }
        StepStmt::AssertExit { .. } | StepStmt::AssertStdoutContains { .. } => {
            *has_assertion = true;
        }
        StepStmt::AssertJsonEq {
            json_path, span, ..
        } => {
            *has_assertion = true;
            if !json_path.starts_with("$.") {
                return Err(DslError::new(*span, "json_path must start with `$.`"));
            }
        }
        StepStmt::Metric {
            name,
            from_json,
            span,
        } => {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(DslError::new(
                    *span,
                    format!("invalid metric name `{name}` (must match [A-Za-z0-9_]+)"),
                ));
            }
            if !from_json.starts_with("$.") {
                return Err(DslError::new(*span, "from_json path must start with `$.`"));
            }
        }
    }
    Ok(())
}

fn is_shell_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// True when `s` contains an ASCII control character (including newline,
/// tab, carriage return, and DEL). Scenario names and step labels are
/// interpolated into generated shell comments, so control chars are rejected.
fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}
