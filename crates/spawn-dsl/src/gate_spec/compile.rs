//! IR and portable POSIX `sh` compiler for `GateSpec`.
//!
//! `assert_json_eq` and `metric ... from_json` compile to strict `python3 -I`
//! JSON path traversal over the captured `$last_out`; `tick_until` compiles
//! to a bounded POSIX polling loop honoring `timeout_s`. The generated
//! scripts stay ShellCheck `error`-clean and run with only `python3` plus
//! the optional `$SPAWN_BIN`.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::gate_spec::ast::{ScenarioAst, ScenarioFlags, StepStmt};

/// Serializable IR compiled from a checked [`ScenarioAst`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledScenario {
    /// Scenario name.
    pub name: String,
    /// Header flags.
    pub flags: ScenarioFlags,
    /// Ordered environment pairs.
    pub env: Vec<(String, String)>,
    /// Ordered compiled steps.
    pub steps: Vec<CompiledStep>,
}

/// One step inside [`CompiledScenario`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledStep {
    /// Step label.
    pub label: String,
    /// Step statements.
    pub stmts: Vec<StepStmt>,
}

/// Compile a checked [`ScenarioAst`] into structured [`CompiledScenario`] IR.
pub fn compile_ir(ast: &ScenarioAst) -> CompiledScenario {
    CompiledScenario {
        name: ast.name.clone(),
        flags: ast.flags,
        env: ast
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect(),
        steps: ast
            .steps
            .iter()
            .map(|s| CompiledStep {
                label: s.label.clone(),
                stmts: s.stmts.clone(),
            })
            .collect(),
    }
}

/// Strict JSON path assertion helper embedded once per generated script that
/// uses `assert_json_eq`. Reads `DSL_JSON_PATH`, `DSL_JSON_EXPECTED`, and
/// `DSL_LAST_OUT` from the environment. Exits non-zero on invalid JSON, a
/// missing path, or a value mismatch.
const JSON_ASSERT_PY: &str = r#"
import json
import os
import re
import sys

path = os.environ.get("DSL_JSON_PATH", "")
expected = os.environ.get("DSL_JSON_EXPECTED", "")
raw = os.environ.get("DSL_LAST_OUT", "")

try:
    data = json.loads(raw)
except Exception as exc:
    sys.stderr.write("assert_json_eq: last output is not valid JSON: %s\n" % exc)
    sys.exit(1)

tokens = re.findall(r"[^.\[\]]+|\[\d+\]", path[1:] if path.startswith("$") else path)
cur = data
try:
    for tok in tokens:
        if tok.startswith("["):
            idx = int(tok[1:-1])
            if not isinstance(cur, list) or idx < 0 or idx >= len(cur):
                raise KeyError(tok)
            cur = cur[idx]
        else:
            if not isinstance(cur, dict) or tok not in cur:
                raise KeyError(tok)
            cur = cur[tok]
except (KeyError, IndexError, ValueError):
    sys.stderr.write("assert_json_eq: path %s not found in JSON output\n" % path)
    sys.exit(1)

def render(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if value is None:
        return "null"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, str):
        return value
    return json.dumps(value, sort_keys=True, separators=(",", ":"))

actual = render(cur)
if actual != expected:
    sys.stderr.write(
        "assert_json_eq: %s expected %r but got %r (value=%s)\n"
        % (path, expected, actual, json.dumps(cur, sort_keys=True))
    )
    sys.exit(1)
"#;

/// Strict numeric metric extraction helper. Reads `DSL_METRIC_NAME`,
/// `DSL_JSON_PATH`, and `DSL_LAST_OUT`; prints
/// `METRIC <name> <key>=<value>` and exits 1 when the path is missing or the
/// value is not a finite number (booleans are rejected).
const JSON_METRIC_PY: &str = r#"
import json
import math
import os
import re
import sys

name = os.environ.get("DSL_METRIC_NAME", "")
path = os.environ.get("DSL_JSON_PATH", "")
raw = os.environ.get("DSL_LAST_OUT", "")

try:
    data = json.loads(raw)
except Exception as exc:
    sys.stderr.write("metric %s: last output is not valid JSON: %s\n" % (name, exc))
    sys.exit(1)

tokens = re.findall(r"[^.\[\]]+|\[\d+\]", path[1:] if path.startswith("$") else path)
cur = data
try:
    for tok in tokens:
        if tok.startswith("["):
            idx = int(tok[1:-1])
            if not isinstance(cur, list) or idx < 0 or idx >= len(cur):
                raise KeyError(tok)
            cur = cur[idx]
        else:
            if not isinstance(cur, dict) or tok not in cur:
                raise KeyError(tok)
            cur = cur[tok]
except (KeyError, IndexError, ValueError):
    sys.stderr.write("metric %s: path %s not found in JSON output\n" % (name, path))
    sys.exit(1)

if isinstance(cur, bool) or not isinstance(cur, (int, float)):
    sys.stderr.write("metric %s: value at %s is not numeric\n" % (name, path))
    sys.exit(1)
if not math.isfinite(float(cur)):
    sys.stderr.write("metric %s: value at %s is not finite\n" % (name, path))
    sys.exit(1)

key = tokens[-1] if tokens else "value"
if key.startswith("["):
    key = "value"
value_text = str(cur)
print("METRIC %s %s=%s" % (name, key, value_text))
"#;

/// Compile a checked [`ScenarioAst`] into a portable POSIX `sh` black-box scenario script.
pub fn compile_posix_sh(ast: &ScenarioAst) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "#!/bin/sh");
    let _ = writeln!(out, "# Generated by spawn-dsl GateSpec: {}", ast.name);
    if ast.flags.ratchet {
        let _ = writeln!(out, "# rsi: ratchet");
    }
    if ast.flags.task_only {
        let _ = writeln!(out, "# rsi: task-only");
    }
    let _ = writeln!(out, "set -eu");
    if scenario_uses_spawn_bin(ast) {
        let _ = writeln!(out, "[ -x \"${{SPAWN_BIN:-}}\" ] || exit 2");
    }
    for e in &ast.env {
        let _ = writeln!(out, "export {}={}", e.key, sh_quote(&e.value));
    }
    let _ = writeln!(out, "last_rc=0");
    let _ = writeln!(out, "last_out=\"\"");

    if scenario_has_tick_until(ast) {
        emit_tick_helper(&mut out);
    }
    if scenario_has_json(ast) {
        emit_json_helpers(&mut out);
    }

    for step in &ast.steps {
        let _ = writeln!(out, "# step: {}", step.label);
        for stmt in &step.stmts {
            emit_stmt(&mut out, stmt);
        }
    }
    let _ = writeln!(out, "exit 0");
    out
}

fn scenario_uses_spawn_bin(ast: &ScenarioAst) -> bool {
    ast.steps
        .iter()
        .flat_map(|s| &s.stmts)
        .any(stmt_uses_spawn_bin)
}

fn stmt_uses_spawn_bin(stmt: &StepStmt) -> bool {
    match stmt {
        StepStmt::Submit { .. } | StepStmt::TickUntil { .. } => true,
        StepStmt::Run { argv, .. } => argv.iter().any(|a| run_arg_is_spawn_bin(a)),
        _ => false,
    }
}

fn run_arg_is_spawn_bin(arg: &str) -> bool {
    if arg == "$SPAWN_BIN" || arg == "${SPAWN_BIN}" {
        return true;
    }
    if is_safe_shell_var_ref(arg) {
        let ident = arg
            .strip_prefix('$')
            .and_then(|r| r.strip_prefix('{'))
            .and_then(|r| r.strip_suffix('}'))
            .unwrap_or_else(|| arg.strip_prefix('$').unwrap_or(arg));
        return ident == "SPAWN_BIN";
    }
    false
}

fn scenario_has_tick_until(ast: &ScenarioAst) -> bool {
    ast.steps
        .iter()
        .flat_map(|s| &s.stmts)
        .any(|s| matches!(s, StepStmt::TickUntil { .. }))
}

fn scenario_has_json(ast: &ScenarioAst) -> bool {
    ast.steps
        .iter()
        .flat_map(|s| &s.stmts)
        .any(|s| matches!(s, StepStmt::AssertJsonEq { .. } | StepStmt::Metric { .. }))
}

/// Emit the bounded `tick_until` polling function.
fn emit_tick_helper(out: &mut String) {
    let _ = writeln!(
        out,
        "\
dsl_tick_until() {{
    _dsl_tu_state=\"$1\"
    _dsl_tu_timeout=\"$2\"
    _dsl_tu_deadline=$(( $(date +%s) + _dsl_tu_timeout ))
    while [ \"$(date +%s)\" -lt \"$_dsl_tu_deadline\" ]; do
        _dsl_tu_out=$(\"$SPAWN_BIN\" tick 2>&1) && _dsl_tu_rc=0 || _dsl_tu_rc=$?
        if [ \"$_dsl_tu_rc\" -eq 0 ] && printf '%s\\n' \"$_dsl_tu_out\" | grep -Fq \"$_dsl_tu_state\"; then
            return 0
        fi
        sleep 1
    done
    echo \"tick_until: timed out after ${{_dsl_tu_timeout}}s waiting for state=${{_dsl_tu_state}}\" >&2
    return 1
}}"
    );
}

/// Emit the shared Python JSON assertion/metric helpers.
fn emit_json_helpers(out: &mut String) {
    let _ = writeln!(out, "DSL_JSON_ASSERT_PY={}", sh_quote(JSON_ASSERT_PY));
    let _ = writeln!(
        out,
        "\
dsl_json_assert() {{
    DSL_JSON_PATH=\"$1\" DSL_JSON_EXPECTED=\"$2\" DSL_LAST_OUT=\"$last_out\" \
python3 -I -c \"$DSL_JSON_ASSERT_PY\" || exit 1
}}"
    );
    let _ = writeln!(out, "DSL_JSON_METRIC_PY={}", sh_quote(JSON_METRIC_PY));
    let _ = writeln!(
        out,
        "\
dsl_json_metric() {{
    DSL_METRIC_NAME=\"$1\" DSL_JSON_PATH=\"$2\" DSL_LAST_OUT=\"$last_out\" \
python3 -I -c \"$DSL_JSON_METRIC_PY\" || exit 1
}}"
    );
}

fn emit_stmt(out: &mut String, stmt: &StepStmt) {
    match stmt {
        StepStmt::Run { argv, .. } => {
            let cmd = argv
                .iter()
                .map(|a| sh_quote_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            let _ = writeln!(out, "set +e");
            let _ = writeln!(out, "last_out=$({cmd} 2>&1)");
            let _ = writeln!(out, "last_rc=$?");
            let _ = writeln!(out, "set -e");
        }
        StepStmt::Submit {
            agent,
            session,
            action,
            ..
        } => {
            let _ = writeln!(
                out,
                "\"$SPAWN_BIN\" submit --agent {} --session {} --action {} >/dev/null || exit 1",
                sh_quote(agent),
                sh_quote(session),
                sh_quote(action)
            );
        }
        StepStmt::TickUntil {
            state, timeout_s, ..
        } => {
            let _ = writeln!(
                out,
                "# tick_until state={state} timeout_s={timeout_s}\ndsl_tick_until {} {timeout_s} || exit 1",
                sh_quote(state)
            );
        }
        StepStmt::AssertExit { code, .. } => {
            let _ = writeln!(out, "[ \"$last_rc\" -eq {code} ] || exit 1");
        }
        StepStmt::AssertStdoutContains { needle, .. } => {
            let _ = writeln!(
                out,
                "printf '%s\\n' \"$last_out\" | grep -Fq {} || exit 1",
                sh_quote(needle)
            );
        }
        StepStmt::AssertJsonEq {
            json_path,
            expected,
            ..
        } => {
            let _ = writeln!(
                out,
                "# assert_json_eq {json_path} == {expected}\ndsl_json_assert {} {}",
                sh_quote(json_path),
                sh_quote(expected)
            );
        }
        StepStmt::Metric {
            name, from_json, ..
        } => {
            let _ = writeln!(
                out,
                "# metric {name} from_json {from_json}\ndsl_json_metric {} {}",
                sh_quote(name),
                sh_quote(from_json)
            );
        }
    }
}

fn sh_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn sh_quote_arg(s: &str) -> String {
    if is_safe_shell_var_ref(s) {
        format!("\"{s}\"")
    } else {
        sh_quote(s)
    }
}

fn is_safe_shell_var_ref(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('$') else {
        return false;
    };
    let ident = rest
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or(rest);
    if ident.is_empty() {
        return false;
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
