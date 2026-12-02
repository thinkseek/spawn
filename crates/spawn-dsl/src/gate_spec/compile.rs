//! IR and portable POSIX `sh` compiler for `GateSpec`.
//!
//! `assert_json_eq` and `metric ... from_json` compile to strict `python3 -I`
//! helpers that parse a shared strict JSON path grammar (mirroring
//! [`crate::gate_spec::jsonpath`]), reject non-standard `NaN`/`Infinity`
//! constants, and compare expected/actual values with exact JSON type rules
//! (`"42"` string ≠ `42` number, `true` ≠ `1`). `tick_until` compiles to a
//! monotonic-deadline Python poller over structured `spawn status --json`
//! output that drives `"$SPAWN_BIN" tick` with per-subprocess timeouts clamped
//! to the remaining deadline. `Run` captures stdout only; stderr is diverted
//! to a temp file and replayed in diagnostics. Operand-bearing values are
//! never interpolated into generated shell comments.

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

/// Shared Python prelude for the JSON assertion and metric helpers.
///
/// This is a line-for-line mirror of the strict grammar in
/// [`crate::gate_spec::jsonpath`]: `$` followed by `.field` (`[A-Za-z_]
/// [A-Za-z0-9_]*`) and/or `[non-negative digits]` segments. Both embedded
/// helpers use the same parser, walker, constant rejector, and typed equality.
const JSON_PY_COMMON: &str = r#"
import json
import sys

def reject_constant(token):
    raise ValueError("non-standard JSON constant is not allowed: " + token)

def parse_path(path):
    if not path or path[0] != "$":
        raise ValueError("path must start with `$`")
    pos = 1
    n = len(path)
    tokens = []
    while pos < n:
        ch = path[pos]
        if ch == ".":
            pos += 1
            start = pos
            if pos >= n:
                raise ValueError("expected a field name after `.`")
            first = ord(path[pos])
            if not (first < 128 and (path[pos].isalpha() or path[pos] == "_")):
                raise ValueError("invalid field name at byte " + str(pos))
            pos += 1
            while pos < n:
                o = ord(path[pos])
                if o < 128 and (path[pos].isalnum() or path[pos] == "_"):
                    pos += 1
                else:
                    break
            tokens.append(("field", path[start:pos]))
        elif ch == "[":
            pos += 1
            start = pos
            while pos < n and "0" <= path[pos] <= "9":
                pos += 1
            if pos == start:
                raise ValueError("expected a non-negative integer index inside `[...]`")
            if pos >= n or path[pos] != "]":
                raise ValueError("unterminated or invalid bracket index")
            tokens.append(("index", int(path[start:pos])))
            pos += 1
        else:
            raise ValueError("unexpected character at position " + str(pos))
    return tokens

def walk_path(data, tokens):
    cur = data
    for kind, tok in tokens:
        if kind == "field":
            if not isinstance(cur, dict) or tok not in cur:
                raise KeyError(tok)
            cur = cur[tok]
        else:
            if not isinstance(cur, list) or tok >= len(cur):
                raise KeyError(str(tok))
            cur = cur[tok]
    return cur

def type_name(value):
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "bool"
    if isinstance(value, int):
        return "number(int)"
    if isinstance(value, float):
        return "number(float)"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    return type(value).__name__

def typed_eq(a, b):
    # `bool` is a subclass of `int` in Python; require exact bool-vs-bool so
    # `true` never compares equal to `1` (and `false` to `0`).
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a is b
    # Exact JSON type: int 42 != float 42.0, string "42" != number 42.
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        if set(a.keys()) != set(b.keys()):
            return False
        return all(typed_eq(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(typed_eq(x, y) for x, y in zip(a, b))
    return a == b
"#;

/// Body of the strict `assert_json_eq` helper (appended to [`JSON_PY_COMMON`]).
const JSON_ASSERT_BODY_PY: &str = r#"
import os

path = os.environ.get("DSL_JSON_PATH", "")
expected_text = os.environ.get("DSL_JSON_EXPECTED", "")
raw = os.environ.get("DSL_LAST_OUT", "")
last_err = os.environ.get("DSL_LAST_ERR", "")

try:
    data = json.loads(raw, parse_constant=reject_constant)
except ValueError as exc:
    sys.stderr.write("assert_json_eq: last stdout is not strict JSON: %s\n" % exc)
    if last_err:
        sys.stderr.write("command stderr captured from the last Run:\n%s\n" % last_err)
    sys.exit(1)

try:
    tokens = parse_path(path)
except ValueError as exc:
    sys.stderr.write("assert_json_eq: invalid json_path `%s`: %s\n" % (path, exc))
    sys.exit(1)

try:
    actual = walk_path(data, tokens)
except KeyError:
    sys.stderr.write("assert_json_eq: path `%s` not found in JSON output\n" % path)
    sys.exit(1)

try:
    expected = json.loads(expected_text, parse_constant=reject_constant)
except json.JSONDecodeError:
    # A non-JSON operand is a literal expected string (e.g. `accepted`).
    expected = expected_text
except ValueError as exc:
    sys.stderr.write(
        "assert_json_eq: expected operand `%s` is not strict JSON: %s\n"
        % (expected_text, exc)
    )
    sys.exit(1)

if not typed_eq(actual, expected):
    sys.stderr.write(
        "assert_json_eq: `%s` mismatch: expected %s (%s), got %s (%s)\n"
        % (
            path,
            json.dumps(expected, sort_keys=True, ensure_ascii=False),
            type_name(expected),
            json.dumps(actual, sort_keys=True, ensure_ascii=False),
            type_name(actual),
        )
    )
    if last_err:
        sys.stderr.write("command stderr captured from the last Run:\n%s\n" % last_err)
    sys.exit(1)
"#;

/// Body of the strict `metric ... from_json` helper (appended to
/// [`JSON_PY_COMMON`]).
const JSON_METRIC_BODY_PY: &str = r#"
import math
import os

name = os.environ.get("DSL_METRIC_NAME", "")
path = os.environ.get("DSL_JSON_PATH", "")
raw = os.environ.get("DSL_LAST_OUT", "")

try:
    data = json.loads(raw, parse_constant=reject_constant)
except ValueError as exc:
    sys.stderr.write("metric %s: last stdout is not strict JSON: %s\n" % (name, exc))
    sys.exit(1)

try:
    tokens = parse_path(path)
except ValueError as exc:
    sys.stderr.write("metric %s: invalid json_path `%s`: %s\n" % (name, path, exc))
    sys.exit(1)

if not tokens or tokens[-1][0] != "field":
    sys.stderr.write(
        "metric %s: path `%s` must end in a dot-field [a-z]+ key\n" % (name, path)
    )
    sys.exit(1)
key = tokens[-1][1]
if not key or any(not ("a" <= c <= "z") for c in key):
    sys.stderr.write(
        "metric %s: leaf key `%s` must be a single [a-z]+ token\n" % (name, key)
    )
    sys.exit(1)

try:
    cur = walk_path(data, tokens)
except KeyError:
    sys.stderr.write("metric %s: path `%s` not found in JSON output\n" % (name, path))
    sys.exit(1)

if isinstance(cur, bool) or not isinstance(cur, (int, float)):
    sys.stderr.write("metric %s: value at `%s` is not numeric\n" % (name, path))
    sys.exit(1)
if not math.isfinite(float(cur)):
    sys.stderr.write("metric %s: value at `%s` is not finite\n" % (name, path))
    sys.exit(1)

print("METRIC %s %s=%s" % (name, key, cur))
"#;

/// Monotonic-deadline `tick_until` poller.
///
/// Reads `DSL_TICK_STATE`, `DSL_TICK_TIMEOUT_S`, `DSL_TICK_SESSION`, and
/// `DSL_TICK_SPAWN_BIN` from the environment. Each CLI subprocess gets a
/// timeout equal to the remaining monotonic deadline (capped for the status
/// probe only to keep polls responsive), so a hanging `tick` can never run
/// past the wait budget and the timeout floor is exact (fixes the old
/// integer-second `date +%s` race that could report timeout after ~1s for a
/// 2s budget).
const DSL_TICK_PY: &str = r#"
import json
import os
import subprocess
import sys
import time

state = os.environ.get("DSL_TICK_STATE", "")
session = os.environ.get("DSL_TICK_SESSION", "")
timeout_text = os.environ.get("DSL_TICK_TIMEOUT_S", "")
spawn_bin = os.environ.get("DSL_TICK_SPAWN_BIN", "")

try:
    timeout_s = float(timeout_text)
except ValueError:
    sys.stderr.write("tick_until: invalid timeout_s `%s`\n" % timeout_text)
    sys.exit(2)
if timeout_s <= 0.0 or not spawn_bin:
    sys.stderr.write("tick_until: timeout_s must be > 0 and SPAWN_BIN must be set\n")
    sys.exit(2)

deadline = time.monotonic() + timeout_s

def remaining():
    return max(0.0, deadline - time.monotonic())

def run_cli(args, timeout):
    if timeout <= 0.0:
        return None
    try:
        return subprocess.run(
            [spawn_bin] + args,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return None
    except OSError as exc:
        sys.stderr.write("tick_until: failed to exec %s: %s\n" % (spawn_bin, exc))
        return None

def state_reached():
    rem = remaining()
    if rem <= 0.0:
        return False
    proc = run_cli(["status", "--json"], min(rem, 5.0))
    if proc is None or proc.returncode != 0:
        return False
    try:
        report = json.loads(proc.stdout)
    except ValueError:
        return False
    sessions = report.get("sessions")
    if not isinstance(sessions, list):
        return False
    for row in sessions:
        if not isinstance(row, dict):
            continue
        if row.get("state") != state:
            continue
        if session and row.get("session_id") != session:
            continue
        return True
    return False

while True:
    if remaining() <= 0.0:
        break
    if state_reached():
        sys.exit(0)
    rem = remaining()
    if rem <= 0.0:
        break
    # Drive the queue forward; the tick call is clamped to the deadline.
    run_cli(["tick"], rem)
    sleep_for = min(0.25, remaining())
    if sleep_for > 0.0:
        time.sleep(sleep_for)

# Final structured check exactly at the deadline boundary.
if state_reached():
    sys.exit(0)

message = "tick_until: timed out after %ss waiting for state=%s" % (timeout_text, state)
if session:
    message += " session=%s" % session
sys.stderr.write(message + "\n")
sys.exit(1)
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
    // `Run` captures stdout into `last_out`; stderr goes to a per-script temp
    // file so CLI warnings cannot corrupt JSON parsing or stdout assertions,
    // while the diagnostics remain available via `last_err` on failure.
    let _ = writeln!(
        out,
        "last_err_file=$(mktemp \"${{TMPDIR:-/tmp}}/spawn-dsl-gate-err.XXXXXX\")"
    );
    let _ = writeln!(out, "trap 'rm -f \"$last_err_file\"' EXIT");
    let _ = writeln!(out, "last_err=\"\"");

    if scenario_has_tick_until(ast) {
        emit_tick_helper(&mut out);
    }
    if scenario_has_json(ast) {
        emit_json_helpers(&mut out);
    }

    for step in &ast.steps {
        // Step labels are control-character checked by the checker, so the
        // comment cannot be escaped by a decoded newline.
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

/// Emit the monotonic `tick_until` polling function and its embedded Python.
fn emit_tick_helper(out: &mut String) {
    let _ = writeln!(out, "DSL_TICK_PY={}", sh_quote(DSL_TICK_PY));
    let _ = writeln!(
        out,
        "\
dsl_tick_until() {{
    DSL_TICK_STATE=\"$1\" DSL_TICK_TIMEOUT_S=\"$2\" DSL_TICK_SESSION=\"${{3:-}}\" \
DSL_TICK_SPAWN_BIN=\"${{SPAWN_BIN:-}}\" \
python3 -I -c \"$DSL_TICK_PY\"
}}"
    );
}

/// Emit the shared Python JSON assertion/metric helpers.
fn emit_json_helpers(out: &mut String) {
    let assert_py = format!("{JSON_PY_COMMON}\n{JSON_ASSERT_BODY_PY}");
    let metric_py = format!("{JSON_PY_COMMON}\n{JSON_METRIC_BODY_PY}");
    let _ = writeln!(out, "DSL_JSON_ASSERT_PY={}", sh_quote(&assert_py));
    let _ = writeln!(
        out,
        "\
dsl_json_assert() {{
    DSL_JSON_PATH=\"$1\" DSL_JSON_EXPECTED=\"$2\" DSL_LAST_OUT=\"$last_out\" \
DSL_LAST_ERR=\"$last_err\" python3 -I -c \"$DSL_JSON_ASSERT_PY\" || {{
        printf '%s\\n' \"$last_err\" >&2
        exit 1
    }}
}}"
    );
    let _ = writeln!(out, "DSL_JSON_METRIC_PY={}", sh_quote(&metric_py));
    let _ = writeln!(
        out,
        "\
dsl_json_metric() {{
    DSL_METRIC_NAME=\"$1\" DSL_JSON_PATH=\"$2\" DSL_LAST_OUT=\"$last_out\" \
DSL_LAST_ERR=\"$last_err\" python3 -I -c \"$DSL_JSON_METRIC_PY\" || {{
        printf '%s\\n' \"$last_err\" >&2
        exit 1
    }}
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
            let _ = writeln!(out, "last_out=$({cmd} 2>\"$last_err_file\")");
            let _ = writeln!(out, "last_rc=$?");
            let _ = writeln!(out, "set -e");
            let _ = writeln!(
                out,
                "last_err=$(cat \"$last_err_file\" 2>/dev/null || true)"
            );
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
            state,
            timeout_s,
            session,
            ..
        } => {
            // No operand-bearing comment: `state`/`session` are passed only as
            // properly quoted positional arguments (and reach Python via env).
            let session_arg = session.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "dsl_tick_until {} {timeout_s} {} || exit 1",
                sh_quote(state),
                sh_quote(session_arg)
            );
        }
        StepStmt::AssertExit { code, .. } => {
            let _ = writeln!(
                out,
                "\
[ \"$last_rc\" -eq {code} ] || {{
    printf 'assert_exit: expected {code} but got %s\\n' \"$last_rc\" >&2
    printf '%s\\n' \"$last_err\" >&2
    exit 1
}}"
            );
        }
        StepStmt::AssertStdoutContains { needle, .. } => {
            // `-e`/`--` ensure a needle beginning with `-` is treated as data.
            let _ = writeln!(
                out,
                "\
if printf '%s\\n' \"$last_out\" | grep -Fq -e {} --; then
    :
else
    printf 'assert_stdout_contains: needle not found in stdout: %s\\n' {} >&2
    printf '%s\\n' \"$last_err\" >&2
    exit 1
fi",
                sh_quote(needle),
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
                "dsl_json_assert {} {}",
                sh_quote(json_path),
                sh_quote(expected)
            );
        }
        StepStmt::Metric {
            name, from_json, ..
        } => {
            let _ = writeln!(
                out,
                "dsl_json_metric {} {}",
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
