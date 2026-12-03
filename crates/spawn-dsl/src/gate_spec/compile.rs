//! IR and portable POSIX `sh` compiler for `GateSpec`.
//!
//! `assert_json_eq` and `metric ... from_json` compile to strict `python3 -I`
//! helpers that parse a shared strict JSON path grammar (mirroring
//! [`crate::gate_spec::jsonpath`]), reject non-standard `NaN`/`Infinity`
//! constants, and compare expected/actual values with exact JSON type rules
//! (`"42"` string ≠ `42` number, `true` ≠ `1`). `tick_until` compiles to a
//! monotonic-deadline Python poller over structured `spawn status --json --all`
//! output (so ended sessions such as `COMPLETED` are observable) that drives
//! `"$SPAWN_BIN" tick` with per-subprocess timeouts clamped to the remaining
//! deadline. A non-`COMPLETED` target state additionally requires the row's
//! `live` JSON bool to be exactly `true`, so a stale ended row left in a
//! live state cannot satisfy the wait. Every `Run` executes inside an
//! isolating `( ... )` subshell and redirects stdout and stderr into a pair of
//! `mktemp`-created files (0600, removed by EXIT/INT/TERM traps); the subshell
//! confines shell special builtins (e.g. `run "exit" "0"`) so their status is
//! captured as `last_rc` instead of terminating the gate. The Python
//! helpers receive those file paths as positional argv and read the captured
//! buffers as raw bytes, so trailing newlines, embedded NUL-free binary-ish
//! content, and multi-megabyte output survive exactly (no command
//! substitution, no stdout-through-environment). Operand-bearing values are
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
from decimal import Decimal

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
    # Every JSON number is parsed as Decimal (see json_loads_strict below),
    # so the diagnostic type marker is a single exact `number`.
    if isinstance(value, Decimal):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    return type(value).__name__

def json_loads_strict(raw):
    # Decimal on BOTH integer and float tokens: Python's float64 parsing rounds
    # large integers (9007199254740993 -> 9007199254740992) and turns overflow
    # tokens such as 1e400 into inf. Decimal keeps the exact source value and
    # rejects non-standard NaN/Infinity constants via reject_constant.
    return json.loads(
        raw,
        parse_int=Decimal,
        parse_float=Decimal,
        parse_constant=reject_constant,
    )

def diag_json(value):
    # Render parsed values for diagnostics without Decimal's non-JSON
    # serialization (and without quoting Decimal literals as strings).
    if isinstance(value, Decimal):
        return format(value, "f")
    if isinstance(value, bool):
        return "true" if value else "false"
    if value is None:
        return "null"
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ", ".join(diag_json(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{" + ", ".join(
            json.dumps(str(key), ensure_ascii=False) + ": " + diag_json(val)
            for key, val in value.items()
        ) + "}"
    return json.dumps(value, ensure_ascii=False, default=str)

def decimal_fixed(value):
    # Canonical plain fixed-point rendering for METRIC lines (the consumer
    # regex is `[0-9.]+`). `format(d, "f")` is exact and never emits exponent
    # notation or rounds to the decimal context precision (unlike
    # `d.normalize()`, which rounds at the default 28 significant digits);
    # strip redundant trailing fractional zeros afterwards so 42.0 -> 42 while
    # 0.0000001 stays 0.0000001.
    text = format(value, "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    if text in ("", "-", "-0"):
        return "0"
    return text

def typed_eq(a, b):
    # `bool` is a subclass of `int` in Python; require exact bool-vs-bool so
    # `true` never compares equal to `1` (and `false` to `0`).
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a is b
    # Numbers on both sides are exact Decimals; compare numeric value exactly
    # (Decimal('42') == Decimal('42.0'), and 9007199254740992.0 !=
    # 9007199254740993.0 because the source tokens are preserved exactly).
    if isinstance(a, Decimal) or isinstance(b, Decimal):
        return isinstance(a, Decimal) and isinstance(b, Decimal) and a == b
    # Exact JSON type rules for the remaining types: string "42" != number 42.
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
///
/// Positional argv: `$1` = path of the file holding the last Run's raw stdout
/// bytes, `$2` = path of the file holding its raw stderr bytes. The buffers
/// are read straight from disk as bytes (never through shell command
/// substitution or an environment variable), so trailing newlines and the
/// exact byte length survive.
const JSON_ASSERT_BODY_PY: &str = r#"
import os
import sys

out_path = sys.argv[1] if len(sys.argv) > 1 else ""
err_path = sys.argv[2] if len(sys.argv) > 2 else ""
path = os.environ.get("DSL_JSON_PATH", "")
expected_text = os.environ.get("DSL_JSON_EXPECTED", "")

def read_capture(path):
    try:
        with open(path, "rb") as handle:
            return handle.read()
    except OSError as exc:
        sys.stderr.write(
            "assert_json_eq: cannot read captured output file `%s`: %s\n" % (path, exc)
        )
        sys.exit(1)

# JSON text is decoded by json.loads from bytes using its RFC 8259 encoding
# detection; the strict Decimal hooks still receive every number token exactly.
raw = read_capture(out_path)
err_bytes = read_capture(err_path) if err_path else b""
last_err = err_bytes.decode("utf-8", "replace")

def fail(message):
    sys.stderr.write(message)
    if last_err:
        sys.stderr.write("command stderr captured from the last Run:\n%s\n" % last_err)
    sys.exit(1)

try:
    data = json_loads_strict(raw)
except ValueError as exc:
    fail("assert_json_eq: last stdout is not strict JSON: %s\n" % exc)

try:
    tokens = parse_path(path)
except ValueError as exc:
    fail("assert_json_eq: invalid json_path `%s`: %s\n" % (path, exc))

try:
    actual = walk_path(data, tokens)
except KeyError:
    fail("assert_json_eq: path `%s` not found in JSON output\n" % path)

try:
    expected = json_loads_strict(expected_text)
except json.JSONDecodeError:
    # A non-JSON operand is a literal expected string (e.g. `accepted`).
    expected = expected_text
except ValueError as exc:
    fail(
        "assert_json_eq: expected operand `%s` is not strict JSON: %s\n"
        % (expected_text, exc)
    )

if not typed_eq(actual, expected):
    fail(
        "assert_json_eq: `%s` mismatch: expected %s (%s), got %s (%s)\n"
        % (
            path,
            diag_json(expected),
            type_name(expected),
            diag_json(actual),
            type_name(actual),
        )
    )
"#;

/// Body of the strict `metric ... from_json` helper (appended to
/// [`JSON_PY_COMMON`]). Positional argv: `$1` = raw stdout capture file,
/// `$2` = raw stderr capture file (replayed on failure).
const JSON_METRIC_BODY_PY: &str = r#"
import os
import sys

out_path = sys.argv[1] if len(sys.argv) > 1 else ""
err_path = sys.argv[2] if len(sys.argv) > 2 else ""
name = os.environ.get("DSL_METRIC_NAME", "")
path = os.environ.get("DSL_JSON_PATH", "")

try:
    with open(out_path, "rb") as handle:
        raw = handle.read()
except OSError as exc:
    sys.stderr.write(
        "metric %s: cannot read captured output file `%s`: %s\n" % (name, out_path, exc)
    )
    sys.exit(1)

try:
    with open(err_path, "rb") as handle:
        last_err = handle.read().decode("utf-8", "replace")
except OSError:
    last_err = ""

def metric_fail(message):
    sys.stderr.write(message)
    if last_err:
        sys.stderr.write("command stderr captured from the last Run:\n%s\n" % last_err)
    sys.exit(1)

try:
    data = json_loads_strict(raw)
except ValueError as exc:
    metric_fail("metric %s: last stdout is not strict JSON: %s\n" % (name, exc))

try:
    tokens = parse_path(path)
except ValueError as exc:
    metric_fail("metric %s: invalid json_path `%s`: %s\n" % (name, path, exc))

if not tokens or tokens[-1][0] != "field":
    metric_fail(
        "metric %s: path `%s` must end in a dot-field [a-z]+ key\n" % (name, path)
    )
key = tokens[-1][1]
if not key or any(not ("a" <= c <= "z") for c in key):
    metric_fail(
        "metric %s: leaf key `%s` must be a single [a-z]+ token\n" % (name, key)
    )

try:
    cur = walk_path(data, tokens)
except KeyError:
    metric_fail("metric %s: path `%s` not found in JSON output\n" % (name, path))

# The metric line is consumed by spawn-gate's verdict regex `[0-9.]+`, so the
# value must be a plain non-negative fixed-point number: no bool, no sign, no
# exponent notation, no NaN/Infinity. Decimal parsing keeps values like
# 0.0000001 exact instead of rendering `1e-07` via float `str()`.
if isinstance(cur, bool) or not isinstance(cur, Decimal):
    metric_fail("metric %s: value at `%s` is not numeric\n" % (name, path))
if cur.is_nan() or cur.is_infinite():
    metric_fail("metric %s: value at `%s` is not finite\n" % (name, path))
if cur < 0:
    metric_fail(
        "metric %s: value at `%s` must be non-negative, got %s\n"
        % (name, path, format(cur, "f"))
    )
rendered = decimal_fixed(cur)
if not rendered or any(ch not in "0123456789." for ch in rendered):
    metric_fail(
        "metric %s: value at `%s` cannot be rendered as a fixed-point number: %s\n"
        % (name, path, rendered)
    )

print("METRIC %s %s=%s" % (name, key, rendered))
"#;

/// Monotonic-deadline `tick_until` poller.
///
/// Reads `DSL_TICK_STATE` (the DSL lowercase spelling), `DSL_TICK_TIMEOUT_S`,
/// `DSL_TICK_SESSION`, and `DSL_TICK_SPAWN_BIN` from the environment. The DSL
/// state vocabulary (`working/waiting/blocked/completed`) is normalized to the
/// real `spawn status --json --all` wire vocabulary (`WORKING/WAITING/BLOCKED/
/// COMPLETED`, see `spawn-core::observation::SemanticState::key`).
///
/// Loop order per iteration: drive one `tick` with a subprocess timeout equal
/// to the *entire* remaining monotonic budget, then probe `status --json
/// --all` IMMEDIATELY (again clamped to the exact remaining budget) while time
/// remains, and only then sleep `min(poll_interval, remaining)`. `--all` is
/// required because the default status view lists only live sessions; a
/// `completed` target session has `live: false` and would otherwise be absent
/// from the JSON array until the deadline. A state reached shortly after a
/// long-ish tick therefore returns at the real transition time instead of
/// wasting a poll interval and possibly skipping the check at the deadline.
/// Every subprocess timeout is strictly clamped to the remaining budget, so a
/// hanging CLI can never run past the wait deadline.
const DSL_TICK_PY: &str = r#"
import json
import os
import subprocess
import sys
import time

# DSL `tick_until state=` vocabulary -> the uppercase wire states emitted by
# `spawn status --json --all` (SemanticState::key).
WIRE_STATES = {
    "working": "WORKING",
    "waiting": "WAITING",
    "blocked": "BLOCKED",
    "completed": "COMPLETED",
}

state = os.environ.get("DSL_TICK_STATE", "")
session = os.environ.get("DSL_TICK_SESSION", "")
timeout_text = os.environ.get("DSL_TICK_TIMEOUT_S", "")
spawn_bin = os.environ.get("DSL_TICK_SPAWN_BIN", "")

wire_state = WIRE_STATES.get(state)
if wire_state is None:
    sys.stderr.write(
        "tick_until: unsupported state `%s` (expected one of working, waiting, blocked, completed)\n"
        % state
    )
    sys.exit(2)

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
    # The timeout is always the exact remaining monotonic budget (or a smaller
    # caller-provided cap); never pass a non-positive timeout to subprocess.
    if timeout is None or timeout <= 0.0:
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
    # Structured status probe with --all so ended (live=false) sessions are
    # present; its timeout is clamped to the exact budget left.
    proc = run_cli(["status", "--json", "--all"], rem)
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
        # Compare the normalized uppercase wire state and, when given, the
        # exact target session id (real IDs carry `session_`/`agent_` prefixes).
        if row.get("state") != wire_state:
            continue
        if session and row.get("session_id") != session:
            continue
        # R5 F1: a stale ended row left in a non-terminal state (e.g. a prior
        # WAITING session whose execution has ended with live=false) must not
        # satisfy a live transition target. The per-row `live` bool is the
        # real liveness signal from `spawn status --json --all`; require the
        # exact JSON `true` (missing/None/false/0 all fail). COMPLETED is
        # itself the terminal/ended target state, so it matches with live
        # either true or false — the poller probes --all precisely to observe
        # ended COMPLETED sessions.
        if wire_state != "COMPLETED" and row.get("live") is not True:
            continue
        return True
    return False

while True:
    rem = remaining()
    if rem <= 0.0:
        break
    # 1) Drive the queue forward; the tick call is clamped to the whole budget.
    run_cli(["tick"], rem)
    # 2) Check the structured state IMMEDIATELY while budget remains, before
    #    any sleep, so a transition caused by this tick is observed at once.
    if state_reached():
        sys.exit(0)
    # 3) Wait only the smaller of the poll interval and the remaining budget.
    rem = remaining()
    if rem <= 0.0:
        break
    sleep_for = min(0.25, rem)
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

/// Literal full-buffer substring check for `assert_stdout_contains`.
///
/// The previous implementation piped `$last_out` through `grep -Fq -e <needle>`,
/// where a needle containing newlines was split by grep into multiple
/// OR-patterns (and an empty line alternative matched everything); a later
/// environment-transport version still lost trailing newlines to shell command
/// substitution. This helper reads the raw stdout capture file as bytes and
/// performs one exact UTF-8 byte-substring test with the needle (passed
/// through the environment, so leading `-` and shell metacharacters are data;
/// embedded newlines are literal bytes). Empty needles match, and trailing
/// newlines in the captured output are preserved exactly. On failure it
/// decodes the buffers for the diagnostic and appends the captured stderr.
const DSL_CONTAINS_PY: &str = r#"
import os
import sys

out_path = sys.argv[1] if len(sys.argv) > 1 else ""
err_path = sys.argv[2] if len(sys.argv) > 2 else ""
needle = os.environ.get("DSL_CONTAINS_NEEDLE", "")

try:
    with open(out_path, "rb") as handle:
        out_bytes = handle.read()
except OSError as exc:
    sys.stderr.write(
        "assert_stdout_contains: cannot read captured output file `%s`: %s\n"
        % (out_path, exc)
    )
    sys.exit(1)

needle_bytes = needle.encode("utf-8")
if needle_bytes in out_bytes:
    sys.exit(0)

out_display = out_bytes.decode("utf-8", "replace")
sys.stderr.write(
    "assert_stdout_contains: needle not found in stdout: %s\n" % needle
)
sys.stderr.write("captured stdout (exact bytes, shown with replacement):\n%s\n" % out_display)
if err_path:
    try:
        with open(err_path, "rb") as handle:
            err_bytes = handle.read()
    except OSError:
        err_bytes = b""
    last_err = err_bytes.decode("utf-8", "replace")
    if last_err:
        sys.stderr.write("command stderr captured from the last Run:\n%s\n" % last_err)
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
    // Every `Run` redirects stdout and stderr into a dedicated mktemp file
    // (created 0600). The paths are passed as positional argv to the embedded
    // Python helpers, which read the buffers as raw bytes; no command
    // substitution ever touches the captured output. A single cleanup function
    // removes both files on normal exit and on SIGINT/SIGTERM (the signal traps
    // re-raise the conventional 130/143 status, which also runs the EXIT trap).
    let _ = writeln!(
        out,
        "_dsl_out_file=$(mktemp \"${{TMPDIR:-/tmp}}/spawn-dsl-gate-out.XXXXXX\")"
    );
    let _ = writeln!(
        out,
        "_dsl_err_file=$(mktemp \"${{TMPDIR:-/tmp}}/spawn-dsl-gate-err.XXXXXX\")"
    );
    let _ = writeln!(out, "_dsl_cleanup() {{");
    let _ = writeln!(out, "    rm -f -- \"$_dsl_out_file\" \"$_dsl_err_file\"");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "trap '_dsl_cleanup' EXIT");
    let _ = writeln!(out, "trap '_dsl_cleanup; exit 130' INT");
    let _ = writeln!(out, "trap '_dsl_cleanup; exit 143' TERM");
    // `last_err` is the diagnostic view of the latest Run's stderr for
    // `assert_exit`; the Python assertion helpers read the raw err file
    // directly so trailing newlines are not lost.
    let _ = writeln!(out, "last_err=\"\"");

    if scenario_has_tick_until(ast) {
        emit_tick_helper(&mut out);
    }
    if scenario_has_json(ast) {
        emit_json_helpers(&mut out);
    }
    if scenario_has_contains(ast) {
        emit_contains_helper(&mut out);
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

fn scenario_has_contains(ast: &ScenarioAst) -> bool {
    ast.steps
        .iter()
        .flat_map(|s| &s.stmts)
        .any(|s| matches!(s, StepStmt::AssertStdoutContains { .. }))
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
///
/// The helpers receive the two capture file paths as positional argv and do
/// all diagnostics themselves (including replaying the raw captured stderr);
/// under the script's `set -e` a non-zero helper status aborts the scenario and
/// the EXIT trap removes the temp files.
fn emit_json_helpers(out: &mut String) {
    let assert_py = format!("{JSON_PY_COMMON}\n{JSON_ASSERT_BODY_PY}");
    let metric_py = format!("{JSON_PY_COMMON}\n{JSON_METRIC_BODY_PY}");
    let _ = writeln!(out, "DSL_JSON_ASSERT_PY={}", sh_quote(&assert_py));
    let _ = writeln!(
        out,
        "\
dsl_json_assert() {{
    DSL_JSON_PATH=\"$1\" DSL_JSON_EXPECTED=\"$2\" \
python3 -I -c \"$DSL_JSON_ASSERT_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\"
}}"
    );
    let _ = writeln!(out, "DSL_JSON_METRIC_PY={}", sh_quote(&metric_py));
    let _ = writeln!(
        out,
        "\
dsl_json_metric() {{
    DSL_METRIC_NAME=\"$1\" DSL_JSON_PATH=\"$2\" \
python3 -I -c \"$DSL_JSON_METRIC_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\"
}}"
    );
}

/// Emit the literal full-buffer `assert_stdout_contains` helper.
fn emit_contains_helper(out: &mut String) {
    let _ = writeln!(out, "DSL_CONTAINS_PY={}", sh_quote(DSL_CONTAINS_PY));
    let _ = writeln!(
        out,
        "\
dsl_stdout_contains() {{
    DSL_CONTAINS_NEEDLE=\"$1\" \
python3 -I -c \"$DSL_CONTAINS_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\"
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
            // Redirect both streams straight into the mktemp capture files.
            // No command substitution: the raw stdout bytes (including trailing
            // newlines and multi-megabyte output) stay on disk for the Python
            // helpers. `set +e` around the capture so a failing Run records
            // `last_rc` instead of aborting before assert_exit can inspect it.
            // The command runs inside a `( ... )` subshell: a Run argv may name
            // a shell special builtin (e.g. `run "exit" "0"` renders
            // `'exit' '0'`, which is the `exit` builtin after quote removal),
            // and without the subshell that builtin would terminate the whole
            // gate before `last_rc=$?`/`assert_exit` run. The subshell's own
            // status is exactly the captured Run result.
            let _ = writeln!(out, "set +e");
            let _ = writeln!(out, "( {cmd} ) > \"$_dsl_out_file\" 2> \"$_dsl_err_file\"");
            let _ = writeln!(out, "last_rc=$?");
            let _ = writeln!(out, "set -e");
            // Diagnostic-only view of stderr for assert_exit; the Python
            // helpers read the raw file themselves.
            let _ = writeln!(
                out,
                "last_err=$(cat \"$_dsl_err_file\" 2>/dev/null || true)"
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
            // The needle is passed as a quoted positional argument and reaches
            // Python through the environment, so leading `-`, shell
            // metacharacters, and embedded newlines are all literal data. The
            // helper performs one exact substring test over the whole buffer
            // (no grep newline→OR-pattern splitting). Under `set -e` a
            // non-zero helper status aborts the scenario.
            let _ = writeln!(out, "dsl_stdout_contains {}", sh_quote(needle));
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
