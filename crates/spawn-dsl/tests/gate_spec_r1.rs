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
//! * file-backed raw-byte capture: trailing/multi-line newlines match exactly,
//!   a ~3 MB buffer passes JSON/metric/contains, and the mktemp pair is removed
//!   by EXIT (success and failure) and SIGTERM process-group traps;
//! * operand quoting — shell metacharacters in operands are data, never code;
//! * the monotonic-deadline `tick_until` poller: happy path with session
//!   filter and exact `spawn submit` payload, `status --json --all` probing so
//!   ended `live=false` sessions (COMPLETED) are observed, ~1s timeout bounds
//!   (the Seed low-severity timing race), and clamping of a hanging `tick`
//!   subprocess;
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
/// `status --json --all` reports UPPERCASE states (`WORKING`/`WAITING/...`)
/// with a real `live` bool. `MOCK_STATE_FILE`, when set, is read by the
/// status arm so a `tick` arm can flip the observed state mid-scenario (the
/// F2 immediate-check regression). `MOCK_STATUS_LIVE` (default `true`) drives
/// the row's `live` field; without `--all` a `live=false` row is filtered out
/// exactly like the real default status view, and every status argv line is
/// appended to `MOCK_STATUS_LOG` so tests can pin the `--all` probe.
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
    if [ -n "${MOCK_STATUS_LOG:-}" ]; then
      printf '%s\n' "$*" >> "$MOCK_STATUS_LOG"
    fi
    mock_all=0
    for mock_arg in "$@"; do
      if [ "$mock_arg" = "--all" ]; then
        mock_all=1
      fi
    done
    mock_state="${MOCK_STATUS_STATE:-WORKING}"
    if [ -n "${MOCK_STATE_FILE:-}" ] && [ -r "${MOCK_STATE_FILE}" ]; then
      mock_file_state=$(cat "${MOCK_STATE_FILE}")
      if [ -n "$mock_file_state" ]; then
        mock_state="$mock_file_state"
      fi
    fi
    mock_live="${MOCK_STATUS_LIVE:-true}"
    # Mirror the real CLI: the default view lists live sessions only; an ended
    # (live=false) session appears solely with --all.
    if [ "$mock_all" -eq 0 ] && [ "$mock_live" = "false" ]; then
      printf '{"sessions":[]}\n'
      exit 0
    fi
    printf '{"sessions":[{"session_id":"%s","agent_id":"%s","state":"%s","live":%s}]}' \
      "${MOCK_SESSION_ID:-session_mock}" "${MOCK_AGENT_ID:-agent_mock}" "$mock_state" "$mock_live"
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
#[allow(clippy::too_many_lines)] // one test covers the multiline positive and several negative cases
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

    // A trailing-newline needle is a literal newline character. With the
    // file-backed capture (F2), `print('alpha')` writes `alpha\n` verbatim to
    // the capture file, so the exact trailing-newline needle now MATCHES (the
    // old command-substitution capture stripped the trailing newline and the
    // same assertion failed).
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
    assert_eq!(
        ran4.status, 0,
        "trailing newline must be preserved by file capture and match exactly:\n{}",
        ran4.stderr
    );

    // Exact multi-line buffer including the FINAL newline matches too. The
    // Python side builds the internal newline with chr(10) because the GateSpec
    // lexer decodes `\n` escapes inside every string literal (including the
    // `-c` argv); `print` supplies the trailing newline.
    let trail_multi_src = r#"
scenario "r3-contains-trailing-nl-multi" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; print('alpha'+chr(10)+'beta')";
        assert_exit 0;
        assert_stdout_contains "alpha\nbeta\n";
    }
}
"#;
    let dir5 = fresh_dir("contains-trail-nl-multi");
    let sh5 = write_gate(&dir5, "contains-trail-nl-multi", trail_multi_src);
    let ran5 = run_sh(&sh5, &[]);
    assert_eq!(
        ran5.status, 0,
        "full multi-line buffer with final newline must match:\n{}",
        ran5.stderr
    );

    // The inverse strictness: output WITHOUT the trailing newline must not
    // satisfy a needle that requires it (byte-exact, not line-trimmed).
    let missing_trail_src = r#"
scenario "r3-contains-missing-trail-nl" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; sys.stdout.write('alpha')";
        assert_exit 0;
        assert_stdout_contains "alpha\n";
    }
}
"#;
    let dir6 = fresh_dir("contains-missing-trail-nl");
    let sh6 = write_gate(&dir6, "contains-missing-trail-nl", missing_trail_src);
    let ran6 = run_sh(&sh6, &[]);
    assert_ne!(
        ran6.status, 0,
        "a buffer without the trailing newline must not match the newline needle"
    );
    assert!(
        ran6.stderr.contains("needle not found in stdout: alpha"),
        "{}",
        ran6.stderr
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

#[test]
fn generated_gate_uses_capture_file_pair_signal_traps_and_argv_helpers() {
    // Structural F2 pin: the compiled script must use the two mktemp capture
    // files with EXIT/INT/TERM cleanup, redirect Run streams to them, pass the
    // paths as Python argv, and probe `status --json --all`. The old
    // `last_out` command-substitution / `DSL_LAST_OUT` environment transport
    // must be gone.
    let src = r#"
scenario "r4-capture-structure" {
    step "all helpers" {
        tick_until session="session_done" state="completed" timeout_s=1;
        run "python3" "-I" "-c" "print('{\"ok\":true}')";
        assert_exit 0;
        assert_json_eq "$.ok" "true";
        metric "ok" from_json "$.ok";
        assert_stdout_contains "ok";
    }
}
"#;
    let bundle = compile_gate_spec(src).expect("structural gate compiles");
    let sh = &bundle.posix_sh;
    assert!(
        sh.contains("_dsl_out_file=$(mktemp \"${TMPDIR:-/tmp}/spawn-dsl-gate-out.XXXXXX\")"),
        "stdout mktemp pair missing:\n{sh}"
    );
    assert!(
        sh.contains("_dsl_err_file=$(mktemp \"${TMPDIR:-/tmp}/spawn-dsl-gate-err.XXXXXX\")"),
        "stderr mktemp pair missing:\n{sh}"
    );
    assert!(
        sh.contains("trap '_dsl_cleanup' EXIT"),
        "EXIT trap missing:\n{sh}"
    );
    assert!(
        sh.contains("trap '_dsl_cleanup; exit 130' INT"),
        "INT trap missing:\n{sh}"
    );
    assert!(
        sh.contains("trap '_dsl_cleanup; exit 143' TERM"),
        "TERM trap missing:\n{sh}"
    );
    assert!(
        sh.contains(" > \"$_dsl_out_file\" 2> \"$_dsl_err_file\""),
        "Run must redirect into the capture files:\n{sh}"
    );
    assert!(
        sh.contains("python3 -I -c \"$DSL_JSON_ASSERT_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\""),
        "json assert helper must receive capture paths as argv:\n{sh}"
    );
    assert!(
        sh.contains("python3 -I -c \"$DSL_JSON_METRIC_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\""),
        "metric helper must receive capture paths as argv:\n{sh}"
    );
    assert!(
        sh.contains("python3 -I -c \"$DSL_CONTAINS_PY\" \"$_dsl_out_file\" \"$_dsl_err_file\""),
        "contains helper must receive capture paths as argv:\n{sh}"
    );
    assert!(
        sh.contains(r#"run_cli(["status", "--json", "--all"], rem)"#),
        "tick poller must probe status with --all:\n{sh}"
    );
    assert!(
        !sh.contains("DSL_LAST_OUT"),
        "old env stdout transport must be removed"
    );
    assert!(
        !sh.contains("DSL_LAST_ERR"),
        "old env stderr transport must be removed"
    );
    assert!(
        !sh.contains("last_out="),
        "command-substitution capture must be removed"
    );
    assert!(
        !sh.contains("last_err_file"),
        "old single err-file name must be gone"
    );
}

#[test]
fn run_capture_preserves_three_megabyte_buffer_and_cleans_temp_files() {
    // F2 scale/byte-exactness regression: a ~3 MB stdout buffer must survive
    // file capture end-to-end (strict JSON parse with Decimal hooks, metric
    // extraction, and a large substring needle), and the mktemp pair must be
    // removed by the EXIT trap in the caller-chosen TMPDIR.
    let dir = fresh_dir("f2-big-capture");
    let tmp = fresh_dir("f2-big-tmpdir");
    let pad_needle = "x".repeat(1024);
    // The Python one-liner deliberately contains no double-quote characters:
    // `dict(...)` + `chr(120)` build the JSON object at runtime, keeping the
    // GateSpec source itself tiny and quote-trivial.
    let src = format!(
        r#"
scenario "r4-big-capture" {{
    step "big" {{
        run "python3" "-I" "-c" "import sys,json; sys.stdout.write(json.dumps(dict(pad=chr(120)*3000000, score=42)))";
        assert_exit 0;
        assert_json_eq "$.score" "42";
        metric "big" from_json "$.score";
        assert_stdout_contains "42}}";
        assert_stdout_contains "{pad_needle}";
    }}
}}
"#
    );
    let sh = write_gate(&dir, "big-capture", &src);
    let ran = run_sh(&sh, &[("TMPDIR", tmp.to_str().unwrap())]);
    assert_eq!(
        ran.status,
        0,
        "3 MB capture must pass JSON/metric/contains:\nstdout tail={}\nstderr={}",
        &ran.stdout[ran.stdout.len().saturating_sub(200)..],
        ran.stderr
    );
    assert!(
        ran.stdout.contains("METRIC big score=42"),
        "metric over the 3 MB buffer missing:\n{}",
        ran.stdout
    );
    let leftovers: Vec<String> = fs::read_dir(&tmp)
        .expect("read TMPDIR")
        .filter_map(std::result::Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("spawn-dsl-gate-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "EXIT trap must remove both capture files from TMPDIR; leftovers: {leftovers:?}"
    );
}

#[test]
fn capture_temp_files_are_removed_after_failed_assertion() {
    // The EXIT trap must also fire when `set -e` aborts the script on a failed
    // assertion (the missing-trailing-newline case fails the contains helper).
    let dir = fresh_dir("f2-cleanup-fail");
    let tmp = fresh_dir("f2-cleanup-fail-tmp");
    let src = r#"
scenario "r4-cleanup-fail" {
    step "capture" {
        run "python3" "-I" "-c" "import sys; sys.stdout.write('alpha')";
        assert_exit 0;
        assert_stdout_contains "alpha\n";
    }
}
"#;
    let sh = write_gate(&dir, "cleanup-fail", src);
    let ran = run_sh(&sh, &[("TMPDIR", tmp.to_str().unwrap())]);
    assert_ne!(ran.status, 0, "the newline-strict assertion must fail");
    let leftovers: Vec<String> = fs::read_dir(&tmp)
        .expect("read TMPDIR")
        .filter_map(std::result::Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("spawn-dsl-gate-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "capture files must be cleaned on failure exit too; leftovers: {leftovers:?}"
    );
}

#[test]
fn capture_temp_files_removed_on_sigterm_process_group() {
    // Cancellation path: the gate runs a long Sleep as its Run command. Once
    // the mktemp files are observable, SIGTERM is broadcast to the gate's
    // whole process group (the realistic harness cancellation). The TERM trap
    // must run the cleanup function and exit 143, leaving no capture files.
    use std::os::unix::process::CommandExt as _;

    let dir = fresh_dir("f2-term-clean");
    let tmp = fresh_dir("f2-term-tmp");
    let src = r#"
scenario "r4-term-cleanup" {
    step "sleep" {
        run "python3" "-I" "-c" "import time; time.sleep(30)";
        assert_exit 0;
    }
}
"#;
    let sh = write_gate(&dir, "term-cleanup", src);
    let mut child = Command::new("sh")
        .arg(&sh)
        .env("TMPDIR", tmp.to_str().unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn gate");
    let pgid = child.id();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen_pair = false;
    while Instant::now() < deadline {
        if let Ok(entries) = fs::read_dir(&tmp) {
            let names: Vec<String> = entries
                .filter_map(std::result::Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            if names.iter().any(|n| n.starts_with("spawn-dsl-gate-out."))
                && names.iter().any(|n| n.starts_with("spawn-dsl-gate-err."))
            {
                seen_pair = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        seen_pair,
        "capture file pair should appear while Run is in flight"
    );

    let kill = Command::new("sh")
        .args(["-c", &format!("kill -TERM -{pgid}")])
        .status()
        .expect("invoke kill builtin");
    assert!(kill.success(), "kill -TERM -pgid must succeed");

    let status = child.wait().expect("wait for terminated gate");
    assert_eq!(
        status.code(),
        Some(143),
        "TERM trap must `exit 143` after cleanup (got {status:?})"
    );

    let leftovers: Vec<String> = fs::read_dir(&tmp)
        .expect("read TMPDIR")
        .filter_map(std::result::Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("spawn-dsl-gate-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "TERM trap must remove capture files; leftovers: {leftovers:?}"
    );
}

#[test]
fn tick_until_all_flag_observes_ended_session_with_live_false() {
    // F1/F2 cross-contract: a `completed` target session is ended and carries
    // live=false. The poller must probe `status --json --all` (proven by the
    // mock argv log) and accept the row; the mock itself mirrors the real
    // default-view filtering (plain `status --json` hides live=false rows).
    let dir = fresh_dir("f2-tick-all");
    let mock = write_mock_spawn(&dir);
    let status_log = dir.join("status-args.log");
    let sh = write_gate(
        &dir,
        "tick-all-ended",
        &tick_gate(5, "session_done", "completed", false),
    );
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "COMPLETED"),
            ("MOCK_STATUS_LIVE", "false"),
            ("MOCK_SESSION_ID", "session_done"),
            ("MOCK_AGENT_ID", "agent_done"),
            ("MOCK_STATUS_LOG", status_log.to_str().unwrap()),
        ],
    );
    assert_eq!(
        ran.status, 0,
        "ended session must be observable via --all poll:\nstdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );
    let log = fs::read_to_string(&status_log).expect("status argv log written");
    assert!(
        log.lines().any(|line| line == "status --json --all"),
        "poller must probe `status --json --all`; log was:\n{log}"
    );

    // Direct mock contract check: without --all the live=false row is filtered
    // to an empty sessions array (exactly why the poller needs the flag).
    let plain = Command::new("sh")
        .arg(mock.as_path())
        .args(["status", "--json"])
        .env("MOCK_STATUS_STATE", "COMPLETED")
        .env("MOCK_STATUS_LIVE", "false")
        .env("MOCK_SESSION_ID", "session_done")
        .output()
        .expect("mock status plain");
    assert_eq!(plain.status.code(), Some(0));
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain_out.contains(r#""sessions":[]"#),
        "default view must hide ended live=false rows: {plain_out}"
    );

    let all = Command::new("sh")
        .arg(mock.as_path())
        .args(["status", "--json", "--all"])
        .env("MOCK_STATUS_STATE", "COMPLETED")
        .env("MOCK_STATUS_LIVE", "false")
        .env("MOCK_SESSION_ID", "session_done")
        .output()
        .expect("mock status all");
    assert_eq!(all.status.code(), Some(0));
    let all_out = String::from_utf8_lossy(&all.stdout);
    assert!(
        all_out.contains(r#""session_id":"session_done""#)
            && all_out.contains(r#""state":"COMPLETED""#)
            && all_out.contains(r#""live":false"#),
        "--all view must include the ended row with live=false: {all_out}"
    );
}

// ===== R5 F1: strict liveness for non-COMPLETED tick targets =====

#[test]
fn r5_tick_rejects_stale_ended_waiting_row_with_session_filter() {
    // R5 F1: a WAITING row whose session has ended (live=false) is stale and
    // must NOT satisfy `tick_until state="waiting"` even when the session id
    // matches. The poller still probes `status --json --all` (so the row is
    // visible), but the new `live is True` gate rejects the exact JSON false
    // until the deadline → the tick helper exits 1 and the gate aborts.
    let dir = fresh_dir("r5-stale-wait-session");
    let mock = write_mock_spawn(&dir);
    let sh = write_gate(
        &dir,
        "r5-stale-wait-session",
        &tick_gate(1, "session_r5", "waiting", false),
    );
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "WAITING"),
            ("MOCK_STATUS_LIVE", "false"),
            ("MOCK_SESSION_ID", "session_r5"),
        ],
    );
    assert_eq!(
        ran.status, 1,
        "stale ended WAITING row must time out: {}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("timed out after 1s waiting for state=waiting session=session_r5"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.elapsed >= Duration::from_millis(700),
        "deadline budget should be honored, elapsed={:?}",
        ran.elapsed
    );
    assert!(
        ran.elapsed < Duration::from_secs(10),
        "timeout took too long: {:?}",
        ran.elapsed
    );
}

#[test]
fn r5_tick_rejects_stale_ended_waiting_row_without_session_filter() {
    // Same stale-row trap with NO session filter: the state match alone plus
    // live=false must still be rejected by the R5 liveness gate.
    let dir = fresh_dir("r5-stale-wait-no-session");
    let mock = write_mock_spawn(&dir);
    let src = "scenario \"r5-stale-no-session\" {\n    step \"wait\" {\n        tick_until state=\"waiting\" timeout_s=1;\n        run \"true\";\n        assert_exit 0;\n    }\n}\n";
    let sh = write_gate(&dir, "r5-stale-wait-no-session", src);
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "WAITING"),
            ("MOCK_STATUS_LIVE", "false"),
            ("MOCK_SESSION_ID", "session_any"),
        ],
    );
    assert_eq!(ran.status, 1, "{}", ran.stderr);
    assert!(
        ran.stderr
            .contains("timed out after 1s waiting for state=waiting"),
        "{}",
        ran.stderr
    );
    assert!(
        !ran.stderr.contains("session="),
        "no session filter means no session suffix in the diagnostic: {}",
        ran.stderr
    );
}

#[test]
fn r5_tick_accepts_ended_completed_row_without_session_filter() {
    // R5 F1 exemption: COMPLETED is itself the terminal/ended target state,
    // so a live=false COMPLETED row still satisfies the poller (the reason
    // the probe uses --all). This locks the exception opposite the WAITING
    // stale-row rejection above (the session-filtered COMPLETED case is
    // covered by `tick_until_all_flag_observes_ended_session_with_live_false`).
    let dir = fresh_dir("r5-completed-ended");
    let mock = write_mock_spawn(&dir);
    let src = "scenario \"r5-completed-ended\" {\n    step \"wait\" {\n        tick_until state=\"completed\" timeout_s=2;\n        run \"true\";\n        assert_exit 0;\n    }\n}\n";
    let sh = write_gate(&dir, "r5-completed-ended", src);
    let ran = run_sh(
        &sh,
        &[
            ("SPAWN_BIN", mock.to_str().unwrap()),
            ("MOCK_STATUS_STATE", "COMPLETED"),
            ("MOCK_STATUS_LIVE", "false"),
            ("MOCK_SESSION_ID", "session_done_r5"),
        ],
    );
    assert_eq!(
        ran.status, 0,
        "ended COMPLETED row must be accepted by the terminal-state exemption: {}",
        ran.stderr
    );
    assert!(
        ran.elapsed < Duration::from_secs(5),
        "COMPLETED should be observed on the first poll, elapsed={:?}",
        ran.elapsed
    );
}

// ===== R5 F2: Run shell builtins are confined to a subshell =====

#[test]
fn r5_run_exit_builtin_is_confined_to_subshell() {
    // `run "exit" "0"` renders `'exit' '0'`; after quote removal that is the
    // `exit` special builtin with status 0. It must execute inside a capturing
    // subshell so it cannot terminate the gate script: `last_rc` records 0 and
    // the following `assert_exit 9` fails with the exact diagnostic, making
    // the gate exit 1. Before the R5 fix the bare `exit 0` killed the whole
    // script with status 0 before assert_exit ran.
    let dir = fresh_dir("r5-run-exit-subshell");
    let src = "scenario \"r5-subshell-exit\" {\n    step \"exit-builtin\" {\n        run \"exit\" \"0\";\n        assert_exit 9;\n    }\n}\n";
    let sh = write_gate(&dir, "r5-run-exit-subshell", src);
    let script = fs::read_to_string(&sh).expect("read generated gate script");
    assert!(
        script.contains(
            "set +e\n( 'exit' '0' ) > \"$_dsl_out_file\" 2> \"$_dsl_err_file\"\nlast_rc=$?\nset -e"
        ),
        "Run must wrap the command in a capturing subshell:\n{script}"
    );
    let ran = run_sh(&sh, &[]);
    assert_eq!(
        ran.status, 1,
        "assert_exit 9 against a captured exit 0 must fail the gate:\nstdout={}\nstderr={}",
        ran.stdout, ran.stderr
    );
    assert!(
        ran.stderr.contains("assert_exit: expected 9 but got 0"),
        "{}",
        ran.stderr
    );
}
