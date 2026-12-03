//! Static semantic checks for `GateSpec`.

use std::collections::BTreeSet;

use crate::gate_spec::ast::{ScenarioAst, StepStmt};
use crate::gate_spec::jsonpath::{parse_json_path, validate_metric_path};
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
        StepStmt::Submit {
            agent,
            session,
            action,
            span,
        } => {
            check_wire_id(agent, "agent_", "submit `agent`", *span)?;
            check_wire_id(session, "session_", "submit `session`", *span)?;
            if serde_json::from_str::<serde_json::Value>(action).is_err() {
                return Err(DslError::new(*span, "`submit` action must be valid JSON"));
            }
        }
        StepStmt::TickUntil {
            state,
            timeout_s,
            session,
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
            if let Some(session) = session {
                check_wire_id(session, "session_", "tick_until `session`", *span)?;
            }
        }
        StepStmt::AssertExit { .. } | StepStmt::AssertStdoutContains { .. } => {
            *has_assertion = true;
        }
        StepStmt::AssertJsonEq {
            json_path,
            expected,
            span,
        } => {
            *has_assertion = true;
            parse_json_path(json_path).map_err(|reason| {
                DslError::new(
                    *span,
                    format!("invalid assert_json_eq json_path `{json_path}`: {reason}"),
                )
            })?;
            reject_non_standard_constant(expected, *span)?;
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
            validate_metric_path(from_json).map_err(|reason| {
                DslError::new(
                    *span,
                    format!("invalid metric from_json path `{from_json}`: {reason}"),
                )
            })?;
        }
    }
    Ok(())
}

/// Reject bare non-standard JSON constants as an `assert_json_eq` expected
/// operand. Strict JSON (`json.loads(parse_constant=...)` in the generated
/// helper) rejects `NaN`/`Infinity`/`-Infinity` on both sides; catching the
/// exact bare token here gives a precise source span and a remediation hint.
///
/// A JSON *string* containing those letters must be written with escaped
/// quotes in the DSL source (e.g. `"\"NaN\""`), which decodes to the operand
/// `"NaN"` including quote characters and parses as a JSON string.
fn reject_non_standard_constant(expected: &str, span: crate::span::Span) -> Result<(), DslError> {
    match expected.trim() {
        "NaN" | "Infinity" | "-Infinity" => Err(DslError::new(
            span,
            format!(
                "assert_json_eq expected operand `{expected}` is not strict JSON; \
                 NaN/Infinity/-Infinity are rejected. Compare against a JSON string by \
                 quoting it in the DSL, e.g. assert_json_eq \"$.field\" \"\\\"{expected}\\\"\";"
            ),
        )),
        _ => Ok(()),
    }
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

/// Validate a `spawn` wire identifier against the same contract as
/// `spawn_core::id::validate`: a required `prefix` (`agent_`/`session_`), a
/// non-empty body of `[A-Za-z0-9_-]`, and at most 256 bytes. Gate specs drive
/// the real CLI, so an unprefixed value such as `agent="claude"` or
/// `session="s1"` must be rejected at compile time rather than failing inside
/// `spawn submit`/`spawn status` at run time.
fn check_wire_id(
    value: &str,
    prefix: &str,
    field: &str,
    span: crate::span::Span,
) -> Result<(), DslError> {
    if value.is_empty() {
        return Err(DslError::new(
            span,
            format!("{field} must not be empty (expected the `{prefix}` prefix)"),
        ));
    }
    if value.len() > 256 {
        return Err(DslError::new(
            span,
            format!("{field} `{value}` exceeds the 256-byte identifier limit"),
        ));
    }
    let Some(body) = value.strip_prefix(prefix) else {
        return Err(DslError::new(
            span,
            format!(
                "{field} `{value}` must use the `{prefix}` prefix (the spawn CLI rejects bare ids)"
            ),
        ));
    };
    if body.is_empty() {
        return Err(DslError::new(
            span,
            format!("{field} `{value}` must have a non-empty body after `{prefix}`"),
        ));
    }
    if !body
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(DslError::new(
            span,
            format!(
                "{field} `{value}` may only contain ASCII letters, digits, `_`, and `-` after `{prefix}`"
            ),
        ));
    }
    Ok(())
}
