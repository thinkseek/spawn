#![allow(missing_docs)]

//! R2 Codex R1 process-level regression suite for `GateSpec`.
//!
//! These tests compile real `.gate` sources through `compile_gate_spec`,
//! write the generated POSIX shell to a temp directory, and execute it with
//! `sh` against mock `SPAWN_BIN` scripts and Python JSON printers. They cover
//! the runtime halves of findings #1–#6:
//!
//! * strict typed JSON equality and NaN/Infinity rejection (both sides);
//! * stdout/stderr separation and `-`-prefixed fixed-string needles;
//! * operand quoting — shell metacharacters in operands are data, never code;
//! * the monotonic-deadline `tick_until` poller: happy path with session
//!   filter and exact `spawn submit` payload, ~1s timeout bounds (the Seed
//!   low-severity timing race), and clamping of a hanging `tick` subprocess;
//! * the `SPAWN_BIN` executable guard (exit 2);
//! * compile-time rejection of the shared strict JSON path grammar and the
//!   strict metric leaf-key rule.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spawn_dsl::gate_spec::compile_gate_spec;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Ran {
    status: i32,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

fn fresh_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("n252-r1-gate-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_gate(dir: &Path, name: &str, src: &str) -> PathBuf {
    let bundle =
        compile_gate_spec(src).unwrap_or_else(|e| panic!("gate `{name}` must compile: {e}"));
    let sh = dir.join(format!("{name}.sh"));
    fs::write(&sh, &bundle.posix_sh).expect("write generated sh");
    sh
}

fn run_sh(sh: &Path, envs: &[(&str, &str)]) -> Ran {
    let start = Instant::now();
    let output = Command::new("sh")
        .arg(sh)
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute generated sh");
    Ran {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        elapsed: start.elapsed(),
    }
}

/// Python one-liner that prints `MOCK_JSON` verbatim to stdout. It uses only
/// single quotes inside; the GateSpec string escapes its own double quotes
/// where needed by the caller.
const JSON_PRINTER_RUN: &str =
    r#"run "python3" "-I" "-c" "import os,sys; sys.stdout.write(os.environ['MOCK_JSON'])""#;

fn json_gate(assertions: &str) -> String {
    format!(
        "scenario \"r1-json\" {{\n    step \"json\" {{\n        {JSON_PRINTER_RUN};\n        assert_exit 0;\n        {assertions}\n    }}\n}}\n"
    )
}

/// Mock `spawn` CLI driven by environment variables.
///
/// It mirrors the real wire contract enforced by `spawn-core::id` and
/// `SemanticState::key`: `submit` ids must carry the `agent_`/`session_`
/// prefixes (violations exit 3, like the real CLI's id validation), and
/// `status --json` reports UPPERCASE states (`WORKING`/`WAITING/...`).
/// `MOCK_STATE_FILE`, when set, is read by the status arm so a `tick` arm can
/// flip the observed state mid-scenario (the F2 immediate-check regression).
const MOCK_SPAWN_SH: &str = r#"#!/bin/sh
# Mock spawn CLI for spawn-dsl gate_spec_r1 process tests.
case "$1" in
  submit)
    if [ -n "${MOCK_SUBMIT_LOG:-}" ]; then
      printf '%s\n' "$*" >> "$MOCK_SUBMIT_LOG"
    fi
    mock_agent=""; mock_session=""; mock_action=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --agent) mock_agent="$2"; shift 2 ;;
        --session) mock_session="$2"; shift 2 ;;
        --action) mock_action="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    case "$mock_agent" in
      agent_[A-Za-z0-9_-]*) ;;
      *) echo "mock submit: invalid agent id `$mock_agent` (expected agent_ prefix)" >&2; exit 3 ;;
    esac
    case "$mock_session" in
      session_[A-Za-z0-9_-]*) ;;
      *) echo "mock submit: invalid session id `$mock_session` (expected session_ prefix)" >&2; exit 3 ;;
    esac
    if [ -z "$mock_action" ]; then
      echo "mock submit: missing --action" >&2
      exit 3
    fi
    exit 0
    ;;
  version)
    echo "spawn 0.1.0-mock"
    exit 0
    ;;
  status)
    mock_state="${MOCK_STATUS_STATE:-WORKING}"
    if [ -n "${MOCK_STATE_FILE:-}" ] && [ -r "${MOCK_STATE_FILE}" ]; then
      mock_file_state=$(cat "${MOCK_STATE_FILE}")
      if [ -n "$mock_file_state" ]; then
        mock_state="$mock_file_state"
      fi
    fi
    printf '{"sessions":[{"session_id":"%s","agent_id":"%s","state":"%s","live":true}]}' \
      "${MOCK_SESSION_ID:-session_mock}" "${MOCK_AGENT_ID:-agent_mock}" "$mock_state"
    echo
    exit 0
    ;;
  tick)
    # Deterministic delayed transition: sleep first (the poller's tick timeout
    # is clamped to the remaining budget), then publish the new wire state.
    if [ -n "${MOCK_TICK_FLIP_DELAY_S:-}" ]; then
      sleep "$MOCK_TICK_FLIP_DELAY_S"
      if [ -n "${MOCK_STATE_FILE:-}" ]; then
        printf '%s\n' "${MOCK_TICK_FLIP_STATE:-WORKING}" > "$MOCK_STATE_FILE"
      fi
    fi
    if [ -n "${MOCK_TICK_SLEEP:-}" ]; then
      exec sleep "$MOCK_TICK_SLEEP"
    fi
    if [ -n "${MOCK_TICK_LOG:-}" ]; then
      printf 'tick\n' >> "$MOCK_TICK_LOG"
    fi
    exit 0
    ;;
  *)
    echo "mock-spawn: unknown subcommand $1" >&2
    exit 2
    ;;
esac
"#;

fn write_mock_spawn(dir: &Path) -> PathBuf {
    let mock = dir.join("mock-spawn");
    fs::write(&mock, MOCK_SPAWN_SH).expect("write mock spawn");
    let mut perms = fs::metadata(&mock).expect("mock metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock, perms).expect("chmod mock");
    mock
}

fn tick_gate(timeout_s: u32, session: &str, state: &str, submit: bool) -> String {
    let submit_line = if submit {
        "        submit agent=\"agent_r1\" session=\"session_r1\" action=\"{\\\"type\\\":\\\"input\\\",\\\"text\\\":\\\"check queue\\\"}\";\n"
    } else {
        ""
    };
    format!(
        "scenario \"r1-tick\" {{\n    step \"wait\" {{\n{submit_line}        tick_until session=\"{session}\" state=\"{state}\" timeout_s={timeout_s};\n        run \"$SPAWN_BIN\" \"version\";\n        assert_exit 0;\n        assert_stdout_contains \"spawn \";\n    }}\n}}\n"
    )
}

#[test]
fn strict_json_accepts_exact_typed_matrix_and_emits_metrics() {
    let dir = fresh_dir("json-accept");
    let payload = r#"{"s":"42","n":42,"ratio":1.5,"btrue":true,"bone":1,"nullv":null,"arr":[1,2],"obj":{"a":1},"flag":"true","items":[{"id":7,"name":"alpha"}]}"#;
    let assertions = r#"
        assert_json_eq "$.n" "42";
        assert_json_eq "$.ratio" "1.5";
        assert_json_eq "$.s" "\"42\"";
        assert_json_eq "$.btrue" "true";
        assert_json_eq "$.bone" "1";
        assert_json_eq "$.nullv" "null";
        assert_json_eq "$.arr" "[1,2]";
        assert_json_eq "$.obj" "{\"a\":1}";
        assert_json_eq "$.obj.a" "1";
        assert_json_eq "$.flag" "\"true\"";
        assert_json_eq "$.items[0].id" "7";
        assert_json_eq "$.items[0].name" "alpha";
        metric "score" from_json "$.n";
        metric "item_id" from_json "$.items[0].id";
    "#;
    let sh = write_gate(&dir, "json-accept", &json_gate(assertions));
    let ran = run_sh(&sh, &[("MOCK_JSON", payload)]);
    assert_eq!(
        ran.status, 0,
        "stdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );
    assert!(
        ran.stdout.contains("METRIC score n=42"),
        "metric line missing: {}",
        ran.stdout
    );
    assert!(
        ran.stdout.contains("METRIC item_id id=7"),
        "nested metric line missing: {}",
        ran.stdout
    );
}

#[test]
fn strict_json_rejects_type_confusions_with_diagnostic_types() {
    #[derive(Debug)]
    struct Case {
        payload: &'static str,
        assertion: &'static str,
        expected_markers: &'static [&'static str],
    }
    let cases = [
        // number 42 vs JSON string "42".
        Case {
            payload: r#"{"code":42}"#,
            assertion: r#"assert_json_eq "$.code" "\"42\"";"#,
            expected_markers: &["mismatch", "number", "string"],
        },
        // string "42" vs number 42.
        Case {
            payload: r#"{"code":"42"}"#,
            assertion: r#"assert_json_eq "$.code" "42";"#,
            expected_markers: &["mismatch", "string", "number"],
        },
        // true vs 1 (bool is not int under the strict comparator).
        Case {
            payload: r#"{"flag":true}"#,
            assertion: r#"assert_json_eq "$.flag" "1";"#,
            expected_markers: &["mismatch", "bool", "number"],
        },
        // 1 vs true.
        Case {
            payload: r#"{"n":1}"#,
            assertion: r#"assert_json_eq "$.n" "true";"#,
            expected_markers: &["mismatch", "number", "bool"],
        },
        // null vs the JSON string "null".
        Case {
            payload: r#"{"nothing":null}"#,
            assertion: r#"assert_json_eq "$.nothing" "\"null\"";"#,
            expected_markers: &["mismatch", "null", "string"],
        },
        // Object vs array are distinct exact types.
        Case {
            payload: r#"{"v":{"a":1}}"#,
            assertion: r#"assert_json_eq "$.v" "[1]";"#,
            expected_markers: &["mismatch", "object", "array"],
        },
    ];

    for (i, case) in cases.iter().enumerate() {
        let dir = fresh_dir(&format!("json-mismatch-{i}"));
        let sh = write_gate(&dir, &format!("mismatch-{i}"), &json_gate(case.assertion));
        let ran = run_sh(&sh, &[("MOCK_JSON", case.payload)]);
        assert_ne!(ran.status, 0, "case {i} should fail: {case:#?}");
        for marker in case.expected_markers {
            assert!(
                ran.stderr.contains(marker),
                "case {i}: stderr missing `{marker}`:\n{}",
                ran.stderr
            );
        }
    }
}

#[test]
fn strict_json_rejects_non_standard_constants_on_stdout_and_expected() {
    // NaN in the command stdout: strict load fails before comparison.
    let dir = fresh_dir("json-nan-stdout");
    let sh = write_gate(
        &dir,
        "nan-stdout",
        &json_gate(r#"assert_json_eq "$.x" "1";"#),
    );
    let ran = run_sh(&sh, &[("MOCK_JSON", r#"{"x": NaN}"#)]);
    assert_ne!(ran.status, 0);
    assert!(
        ran.stderr.contains("last stdout is not strict JSON"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr.contains("non-standard JSON constant"),
        "{}",
        ran.stderr
    );

    // A composite expected operand containing NaN passes the bare-token
    // compile check but is rejected by the runtime strict parser.
    let dir2 = fresh_dir("json-nan-expected");
    let sh2 = write_gate(
        &dir2,
        "nan-expected",
        &json_gate(r#"assert_json_eq "$.x" "[NaN]";"#),
    );
    let ran2 = run_sh(&sh2, &[("MOCK_JSON", r#"{"x":1}"#)]);
    assert_ne!(ran2.status, 0);
    assert!(
        ran2.stderr
            .contains("expected operand `[NaN]` is not strict JSON"),
        "{}",
        ran2.stderr
    );

    // A non-numeric metric value fails cleanly.
    let dir3 = fresh_dir("metric-nonnumeric");
    let sh3 = write_gate(
        &dir3,
        "metric-nonnumeric",
        &json_gate(r#"metric "m" from_json "$.name";"#),
    );
    let ran3 = run_sh(&sh3, &[("MOCK_JSON", r#"{"name":"score"}"#)]);
    assert_ne!(ran3.status, 0);
    assert!(ran3.stderr.contains("is not numeric"), "{}", ran3.stderr);
}

#[test]
fn stdout_and_stderr_are_separated_and_dash_needle_is_data() {
    // Positive: stdout carries the `-`-prefixed needle; stderr has a warning
    // that must not interfere with stdout matching or JSON parsing.
    let ok_src = r#"
scenario "r1-sep-ok" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; print('usage: spawn --verbose'); sys.stderr.write('SPAWN WARNING deprecated flag')";
        assert_exit 0;
        assert_stdout_contains "--verbose";
        assert_stdout_contains "usage: spawn";
    }
}
"#;
    let dir = fresh_dir("sep-ok");
    let sh = write_gate(&dir, "sep-ok", ok_src);
    let ran = run_sh(&sh, &[]);
    assert_eq!(ran.status, 0, "stderr={}", ran.stderr);

    // Negative: a needle that exists ONLY on stderr must not match stdout.
    // The JSON assertion on stdout still succeeds (stderr cannot corrupt it),
    // and the diagnostic replays the captured stderr.
    let neg_src = r#"
scenario "r1-sep-neg" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; print('{\"ok\":true}'); sys.stderr.write('SPAWN WARNING secret-boom')";
        assert_exit 0;
        assert_json_eq "$.ok" "true";
        assert_stdout_contains "SPAWN WARNING secret-boom";
    }
}
"#;
    let dir2 = fresh_dir("sep-neg");
    let sh2 = write_gate(&dir2, "sep-neg", neg_src);
    let ran2 = run_sh(&sh2, &[]);
    assert_ne!(ran2.status, 0);
    assert!(
        ran2.stderr
            .contains("needle not found in stdout: SPAWN WARNING secret-boom"),
        "{}",
        ran2.stderr
    );
    assert!(
        ran2.stderr.contains("SPAWN WARNING secret-boom"),
        "diagnostics must replay captured stderr: {}",
        ran2.stderr
    );
    assert!(
        !ran2.stderr.contains("not strict JSON"),
        "stderr noise must not corrupt the stdout JSON parse: {}",
        ran2.stderr
    );
}

#[test]
fn shell_metacharacter_needle_is_quoted_data_never_code() {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pwn_path = format!("/tmp/n252-r1-pwn-{}-{n}", std::process::id());
    let _ = fs::remove_file(&pwn_path);
    let needle = format!("PWN'; touch {pwn_path}; echo 'PWN");
    let dir = fresh_dir("injection");
    let src = format!(
        "scenario \"r1-injection\" {{\n    step \"capture\" {{\n        run \"python3\" \"-I\" \"-c\" \"print(\\\"{needle}\\\")\";\n        assert_exit 0;\n        assert_stdout_contains \"{needle}\";\n    }}\n}}\n"
    );
    let sh = write_gate(&dir, "injection", &src);
    let ran = run_sh(&sh, &[]);
    assert_eq!(
        ran.status, 0,
        "injection gate should match the literal needle:\n{}\n{}",
        ran.stdout, ran.stderr
    );
    assert!(
        !Path::new(&pwn_path).exists(),
        "the operand payload must never be executed as shell code"
    );

    // Structural companion for finding #1: operand-derived markers (session
    // value and stdout needle) must never appear in generated comment lines.
    // Scenario/step-name markers ARE allowed in the header/step comments
    // because those strings are control-char validated.
    let name_marker = format!("CMNAME{n}");
    let operand_marker = format!("CMOP{n}");
    let comment_src = format!(
        "scenario \"r1-comment-{name_marker}\" {{\n    step \"label-{name_marker}\" {{\n        tick_until session=\"session_{operand_marker}\" state=\"working\" timeout_s=1;\n        assert_stdout_contains \"needle-{operand_marker}\";\n    }}\n}}\n"
    );
    let bundle = compile_gate_spec(&comment_src).expect("comment-marker gate compiles");
    for line in bundle.posix_sh.lines() {
        if line.starts_with('#') {
            assert!(
                !line.contains(&operand_marker),
                "operand marker leaked into a comment line: {line}"
            );
        }
    }
    // The operand markers are present as quoted call arguments.
    assert!(
        bundle
            .posix_sh
            .contains(&format!("session_{operand_marker}"))
    );
    assert!(
        bundle
            .posix_sh
            .contains(&format!("needle-{operand_marker}"))
    );
    // The name marker still reaches the generated header/step comments.
    assert!(
        bundle
            .posix_sh
            .contains(&format!("r1-comment-{name_marker}"))
    );
}

#[test]
fn tick_happy_path_filters_session_and_passes_exact_submit_payload() {
    let dir = fresh_dir("tick-happy");
    let mock = write_mock_spawn(&dir);
    let submit_log = dir.join("submit.log");
    let sh = write_gate(
        &dir,
        "tick-happy",
        &tick_gate(5, "session_r1", "working", true),
    );
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            // The mock reports the real uppercase wire state; the compiler maps
            // the DSL lowercase `working` to `WORKING`.
            ("MOCK_STATUS_STATE", "WORKING"),
            ("MOCK_SESSION_ID", "session_r1"),
            ("MOCK_AGENT_ID", "agent_r1"),
            ("MOCK_SUBMIT_LOG", submit_log.to_str().unwrap()),
        ],
    );
    assert_eq!(
        ran.status, 0,
        "stdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );

    let logged = fs::read_to_string(&submit_log).expect("submit log written");
    assert!(
        logged.contains("submit --agent agent_r1 --session session_r1 --action {\"type\":\"input\",\"text\":\"check queue\"}"),
        "exact structured submit payload must reach SPAWN_BIN as one argv:\n{logged}"
    );
}

#[test]
fn mock_spawn_rejects_unprefixed_ids_like_the_real_cli() {
    let dir = fresh_dir("mock-id-guard");
    let mock = write_mock_spawn(&dir);

    let bad = Command::new("sh")
        .arg(mock.as_path())
        .args([
            "submit",
            "--agent",
            "claude",
            "--session",
            "s1",
            "--action",
            "{}",
        ])
        .output()
        .expect("run mock");
    assert_eq!(
        bad.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("invalid agent id"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    let bad_session = Command::new("sh")
        .arg(mock.as_path())
        .args([
            "submit",
            "--agent",
            "agent_ok",
            "--session",
            "s1",
            "--action",
            "{}",
        ])
        .output()
        .expect("run mock");
    assert_eq!(bad_session.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&bad_session.stderr).contains("invalid session id"));

    let good = Command::new("sh")
        .arg(mock.as_path())
        .args([
            "submit",
            "--agent",
            "agent_040_queue_core",
            "--session",
            "session_040_queue_core",
            "--action",
            "{\"type\":\"input\"}",
        ])
        .output()
        .expect("run mock");
    assert_eq!(
        good.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&good.stderr)
    );
}

#[test]
fn tick_timeout_uses_monotonic_deadline_and_exits_one_near_budget() {
    let dir = fresh_dir("tick-timeout");
    let mock = write_mock_spawn(&dir);
    let tick_log = dir.join("ticks.log");
    let sh = write_gate(
        &dir,
        "tick-timeout",
        &tick_gate(1, "session_r1", "working", false),
    );
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "WAITING"),
            ("MOCK_SESSION_ID", "session_r1"),
            ("MOCK_TICK_LOG", tick_log.to_str().unwrap()),
        ],
    );
    assert_eq!(ran.status, 1, "timeout must exit 1: {}", ran.stderr);
    assert!(
        ran.stderr
            .contains("timed out after 1s waiting for state=working"),
        "{}",
        ran.stderr
    );
    // The monotonic deadline honors the full float budget (the old integer
    // clock race could fire at ~half the requested seconds).
    assert!(
        ran.elapsed >= Duration::from_millis(850),
        "timeout returned too early: {:?}",
        ran.elapsed
    );
    assert!(
        ran.elapsed < Duration::from_secs(10),
        "timeout took too long: {:?}",
        ran.elapsed
    );
    let ticks = fs::read_to_string(&tick_log).unwrap_or_default();
    let count = ticks.lines().count();
    assert!(
        count >= 2,
        "poll loop should drive tick repeatedly, got {count}"
    );
}

#[test]
fn tick_hanging_tick_subprocess_is_clamped_to_deadline() {
    let dir = fresh_dir("tick-hang");
    let mock = write_mock_spawn(&dir);
    let sh = write_gate(
        &dir,
        "tick-hang",
        &tick_gate(1, "session_r1", "working", false),
    );
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "WAITING"),
            ("MOCK_SESSION_ID", "session_r1"),
            // The mock's tick arm execs `sleep 30`; the per-call timeout must
            // kill it at the ~1s deadline instead of waiting 30s.
            ("MOCK_TICK_SLEEP", "30"),
        ],
    );
    assert_eq!(ran.status, 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("timed out after"), "{}", ran.stderr);
    assert!(
        ran.elapsed < Duration::from_secs(8),
        "hanging tick was not clamped: {:?}",
        ran.elapsed
    );
    assert!(
        ran.elapsed >= Duration::from_millis(700),
        "clamp fired implausibly early: {:?}",
        ran.elapsed
    );
}

#[test]
fn tick_without_executable_spawn_bin_exits_two() {
    let dir = fresh_dir("tick-no-bin");
    let sh = write_gate(
        &dir,
        "tick-no-bin",
        &tick_gate(1, "session_r1", "working", false),
    );

    let ran_missing = run_sh(&sh, &[("SPAWN_BIN", "/nonexistent/n252-spawn-bin")]);
    assert_eq!(ran_missing.status, 2, "missing SPAWN_BIN must exit 2");

    let ran_empty = run_sh(&sh, &[("SPAWN_BIN", "")]);
    assert_eq!(ran_empty.status, 2, "empty SPAWN_BIN must exit 2");

    // A non-executable file fails the `[ -x ]` guard too.
    let not_exec = dir.join("not-executable");
    fs::write(&not_exec, b"not a binary").unwrap();
    let ran_mode = run_sh(&sh, &[("SPAWN_BIN", not_exec.to_str().unwrap())]);
    assert_eq!(ran_mode.status, 2, "non-executable SPAWN_BIN must exit 2");
}

#[test]
fn compile_time_path_grammar_rejects_malformed_paths() {
    let bad_paths = [
        "", "foo", "$.", "$..a", "$.a..b", "$.a[0]c", "$.a[]", "$.a[-1]", "$.a[", "$.a[0",
        "$.a[0]]", "$.a.b.", "$[", "$[a]", "$.a-b", "$.a b",
    ];
    for path in bad_paths {
        let src = format!(
            "scenario \"bad-path\" {{\n    step \"s\" {{\n        run \"true\";\n        assert_exit 0;\n        assert_json_eq \"{path}\" \"1\";\n    }}\n}}\n"
        );
        let err = compile_gate_spec(&src)
            .expect_err(&format!("path `{path}` must be rejected at compile time"));
        let msg = err.to_string();
        assert!(
            msg.contains("invalid assert_json_eq json_path"),
            "path `{path}` gave wrong diagnostic: {msg}"
        );
    }
}

#[test]
fn compile_time_metric_leaf_and_name_rules() {
    let bad_metrics = [
        (r#"metric "m" from_json "$.score_ms";"#, "metric leaf key"),
        (r#"metric "m" from_json "$.Score";"#, "metric leaf key"),
        (r#"metric "m" from_json "$.duration ms=bogus";"#, "invalid"),
        (r#"metric "m" from_json "$.items[0]";"#, "bracket index"),
        (r#"metric "m" from_json "$";"#, "must name a field"),
        (
            r#"metric "bad-name" from_json "$.score";"#,
            "invalid metric name",
        ),
    ];
    for (stmt, marker) in bad_metrics {
        let src = format!(
            "scenario \"bad-metric\" {{\n    step \"s\" {{\n        run \"true\";\n        assert_exit 0;\n        {stmt}\n    }}\n}}\n"
        );
        let err =
            compile_gate_spec(&src).expect_err(&format!("metric stmt `{stmt}` must be rejected"));
        let msg = err.to_string();
        assert!(
            msg.contains(marker),
            "stmt `{stmt}` expected marker `{marker}`, got: {msg}"
        );
    }
}

#[test]
fn compile_time_rejects_bare_nan_infinity_expected_operands() {
    for token in ["NaN", "Infinity", "-Infinity"] {
        let src = format!(
            "scenario \"bad-constant\" {{\n    step \"s\" {{\n        run \"true\";\n        assert_exit 0;\n        assert_json_eq \"$.x\" \"{token}\";\n    }}\n}}\n"
        );
        let err = compile_gate_spec(&src)
            .expect_err(&format!("bare {token} expected operand must be rejected"));
        let msg = err.to_string();
        assert!(
            msg.contains("not strict JSON") && msg.contains(token),
            "token {token}: {msg}"
        );
    }
}

#[test]
fn compile_time_rejects_wire_ids_without_spawn_prefixes() {
    let cases: [(&str, &str); 3] = [
        (
            r#"scenario "bad-agent" {
    step "s" {
        submit agent="claude" session="session_ok" action="{}";
        assert_exit 0;
    }
}
"#,
            "agent_",
        ),
        (
            r#"scenario "bad-session" {
    step "s" {
        submit agent="agent_ok" session="s1" action="{}";
        assert_exit 0;
    }
}
"#,
            "session_",
        ),
        (
            r#"scenario "bad-tick-session" {
    step "s" {
        tick_until session="sess-x" state="working" timeout_s=1;
        assert_stdout_contains "ok";
    }
}
"#,
            "session_",
        ),
    ];
    for (src, marker) in cases {
        let err = compile_gate_spec(src).expect_err("unprefixed wire id must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains(marker) && msg.contains("prefix"),
            "expected prefix diagnostic containing `{marker}`: {msg}"
        );
    }

    // The shipped 040 queue-core gate now speaks the real wire contract.
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = std::fs::read_to_string(root.join("specs/gates/040-queue-core.gate"))
        .expect("040-queue-core.gate exists");
    let bundle = compile_gate_spec(&src).expect("updated 040 gate compiles");
    assert!(bundle.posix_sh.contains("agent_040_queue_core"));
    assert!(bundle.posix_sh.contains("session_040_queue_core"));
    assert!(!bundle.posix_sh.contains("agent=\"claude\""));
}

#[test]
fn strict_json_decimal_numbers_keep_exact_values_beyond_float64() {
    let dir = fresh_dir("decimal-accept");
    let payload = r#"{"big_float":9007199254740992.0,"big_next":9007199254740993.0,"big_int":9007199254740993,"huge_a":1e400,"huge_b":2e400,"tiny":0.0000001}"#;
    let assertions = r#"
        assert_json_eq "$.big_float" "9007199254740992.0";
        assert_json_eq "$.big_int" "9007199254740993";
        assert_json_eq "$.huge_a" "1e400";
        assert_json_eq "$.huge_b" "2e400";
        assert_json_eq "$.tiny" "0.0000001";
        metric "tiny_m" from_json "$.tiny";
    "#;
    let sh = write_gate(&dir, "decimal-accept", &json_gate(assertions));
    let ran = run_sh(&sh, &[("MOCK_JSON", payload)]);
    assert_eq!(
        ran.status, 0,
        "decimal exactness gate must pass:\nstdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );
    assert!(
        ran.stdout.contains("METRIC tiny_m tiny=0.0000001"),
        "fixed-point tiny metric line missing: {}",
        ran.stdout
    );

    // The float64 rounding collision 9007199254740992.0 vs 9007199254740993.0
    // must be a mismatch with exact decimal diagnostics on both sides.
    let dir2 = fresh_dir("decimal-precision-mismatch");
    let sh2 = write_gate(
        &dir2,
        "decimal-precision",
        &json_gate(r#"assert_json_eq "$.x" "9007199254740993.0";"#),
    );
    let ran2 = run_sh(&sh2, &[("MOCK_JSON", r#"{"x":9007199254740992.0}"#)]);
    assert_ne!(ran2.status, 0);
    assert!(ran2.stderr.contains("mismatch"), "{}", ran2.stderr);
    assert!(
        ran2.stderr.contains("9007199254740992.0") && ran2.stderr.contains("9007199254740993.0"),
        "diagnostics must preserve exact decimal literals:\n{}",
        ran2.stderr
    );

    // Overflow-scale tokens must stay distinct instead of both becoming inf.
    let dir3 = fresh_dir("decimal-huge-mismatch");
    let sh3 = write_gate(
        &dir3,
        "decimal-huge",
        &json_gate(r#"assert_json_eq "$.a" "2e400";"#),
    );
    let ran3 = run_sh(&sh3, &[("MOCK_JSON", r#"{"a":1e400}"#)]);
    assert_ne!(
        ran3.status, 0,
        "1e400 and 2e400 must not compare equal after Decimal parsing:\n{}",
        ran3.stderr
    );
    assert!(ran3.stderr.contains("mismatch"), "{}", ran3.stderr);
    assert!(
        !ran3.stderr.contains("inf"),
        "diagnostics must not mention inf:\n{}",
        ran3.stderr
    );
}

#[test]
fn metric_formats_fixed_point_and_rejects_negative_and_bool() {
    // Tiny decimal stays fixed-point (the old float `str()` emitted 1e-07).
    let dir = fresh_dir("metric-tiny");
    let sh = write_gate(
        &dir,
        "metric-tiny",
        &json_gate(r#"metric "score" from_json "$.score";"#),
    );
    let ran = run_sh(&sh, &[("MOCK_JSON", r#"{"score":0.0000001}"#)]);
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    assert!(
        ran.stdout.contains("METRIC score score=0.0000001"),
        "{}",
        ran.stdout
    );

    // Exponent spelling in the source still renders plain fixed point.
    let dir_e = fresh_dir("metric-exp");
    let sh_e = write_gate(
        &dir_e,
        "metric-exp",
        &json_gate(r#"metric "score" from_json "$.score";"#),
    );
    let ran_e = run_sh(&sh_e, &[("MOCK_JSON", r#"{"score":1e-7}"#)]);
    assert_eq!(ran_e.status, 0, "{}", ran_e.stderr);
    assert!(
        ran_e.stdout.contains("METRIC score score=0.0000001"),
        "{}",
        ran_e.stdout
    );

    // Large integer renders without exponent or precision loss.
    let dir_big = fresh_dir("metric-big");
    let sh_big = write_gate(
        &dir_big,
        "metric-big",
        &json_gate(r#"metric "score" from_json "$.score";"#),
    );
    let ran_big = run_sh(
        &sh_big,
        &[("MOCK_JSON", r#"{"score":123456789012345678901234567890}"#)],
    );
    assert_eq!(ran_big.status, 0, "{}", ran_big.stderr);
    assert!(
        ran_big
            .stdout
            .contains("METRIC score score=123456789012345678901234567890"),
        "{}",
        ran_big.stdout
    );

    // Negative metric values cannot match the consumer `[0-9.]+` regex.
    let dir_neg = fresh_dir("metric-negative");
    let sh_neg = write_gate(
        &dir_neg,
        "metric-negative",
        &json_gate(r#"metric "score" from_json "$.score";"#),
    );
    let ran_neg = run_sh(&sh_neg, &[("MOCK_JSON", r#"{"score":-0.5}"#)]);
    assert_ne!(ran_neg.status, 0);
    assert!(
        ran_neg.stderr.contains("must be non-negative"),
        "{}",
        ran_neg.stderr
    );

    // Bool is not a metric number (bool-before-number distinction).
    let dir_bool = fresh_dir("metric-bool");
    let sh_bool = write_gate(
        &dir_bool,
        "metric-bool",
        &json_gate(r#"metric "score" from_json "$.score";"#),
    );
    let ran_bool = run_sh(&sh_bool, &[("MOCK_JSON", r#"{"score":true}"#)]);
    assert_ne!(ran_bool.status, 0);
    assert!(
        ran_bool.stderr.contains("is not numeric"),
        "{}",
        ran_bool.stderr
    );
}

#[test]
fn contains_uses_literal_full_buffer_substring_with_newlines() {
    // Positive: an embedded newline in the needle matches the same newline in
    // the captured stdout as one literal buffer.
    let ok_src = r#"
scenario "r3-contains-multiline-ok" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; sys.stdout.write('alpha'+chr(10)+'beta')";
        assert_exit 0;
        assert_stdout_contains "alpha\nbeta";
    }
}
"#;
    let dir = fresh_dir("contains-ml-ok");
    let sh = write_gate(&dir, "contains-ml-ok", ok_src);
    let ran = run_sh(&sh, &[]);
    assert_eq!(
        ran.status, 0,
        "multiline literal needle should match:\n{}",
        ran.stderr
    );

    // The F4 regression: `alpha\nbeta` must NOT become grep OR-patterns
    // (`alpha` OR empty) that match stdout containing only `alpha`.
    let neg_src = r#"
scenario "r3-contains-multiline-neg" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; sys.stdout.write('alpha')";
        assert_exit 0;
        assert_stdout_contains "alpha\nbeta";
    }
}
"#;
    let dir2 = fresh_dir("contains-ml-neg");
    let sh2 = write_gate(&dir2, "contains-ml-neg", neg_src);
    let ran2 = run_sh(&sh2, &[]);
    assert_ne!(
        ran2.status, 0,
        "newline needle must be literal, not OR-split"
    );
    assert!(
        ran2.stderr.contains("needle not found in stdout: alpha"),
        "diagnostic must show the literal needle prefix:\n{}",
        ran2.stderr
    );

    // Empty needle is a literal substring of every buffer (including empty).
    let empty_src = r#"
scenario "r3-contains-empty" {
    step "capture" {
        run "true";
        assert_exit 0;
        assert_stdout_contains "";
    }
}
"#;
    let dir3 = fresh_dir("contains-empty");
    let sh3 = write_gate(&dir3, "contains-empty", empty_src);
    let ran3 = run_sh(&sh3, &[]);
    assert_eq!(ran3.status, 0, "empty needle must match:\n{}", ran3.stderr);

    // A trailing-newline needle is treated as a literal newline character
    // (the old grep split produced an empty alternative that matched). The
    // command-substitution capture strips trailing output newlines, so the
    // strict literal comparison correctly fails here.
    let trail_src = r#"
scenario "r3-contains-trailing-nl" {
    step "capture" {
        run "python3" "-I" "-c" "print('alpha')";
        assert_exit 0;
        assert_stdout_contains "alpha\n";
    }
}
"#;
    let dir4 = fresh_dir("contains-trail-nl");
    let sh4 = write_gate(&dir4, "contains-trail-nl", trail_src);
    let ran4 = run_sh(&sh4, &[]);
    assert_ne!(ran4.status, 0);
    assert!(
        ran4.stderr.contains("needle not found in stdout: alpha"),
        "{}",
        ran4.stderr
    );
}

#[test]
fn tick_checks_status_immediately_after_tick_and_returns_at_transition() {
    // F2 regression: the mock `tick` sleeps 0.8s of a 1.0s budget and then
    // publishes WORKING to the state file. The poller must run tick with the
    // clamped budget, probe status immediately, and succeed at ~0.8s instead of
    // sleeping a poll interval and missing the deadline check (old ordering
    // returned exit 1 at ~1.0s).
    let dir = fresh_dir("tick-immediate");
    let mock = write_mock_spawn(&dir);
    let state_file = dir.join("flip-state");
    let sh = write_gate(
        &dir,
        "tick-immediate",
        &tick_gate(1, "session_r1", "working", false),
    );
    let start = Instant::now();
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "WAITING"),
            ("MOCK_SESSION_ID", "session_r1"),
            ("MOCK_STATE_FILE", state_file.to_str().unwrap()),
            ("MOCK_TICK_FLIP_DELAY_S", "0.8"),
            ("MOCK_TICK_FLIP_STATE", "WORKING"),
        ],
    );
    let elapsed = start.elapsed();
    assert_eq!(
        ran.status, 0,
        "immediate post-tick status check must observe the flip:\nstdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );
    assert!(
        elapsed >= Duration::from_millis(650),
        "returned implausibly early for an 0.8s flip: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "poller wasted the budget/interval instead of returning at the transition: {elapsed:?}\nstderr={}",
        ran.stderr
    );
}
