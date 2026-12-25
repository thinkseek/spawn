//! Real-PG integration test for `spawn dataset export` against a migrated,
//! disposable schema (SPAWN_TEST_DATABASE_URL). Seeds task/cost/event rows and
//! verifies ordering, redaction, honest missing-data counts and file modes.

#![allow(clippy::disallowed_methods)]

mod common;
#[path = "common/pg_schema.rs"]
mod pg_schema;

use std::path::PathBuf;
use std::process::{Command, Output};

use common::Scratch;
use serde_json::Value;
use spawn_postgres::testing::TestSchema;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn run_export(schema: &TestSchema, out: &std::path::Path, extra: &[&str]) -> Output {
    let url = pg_schema::schema_url(schema);
    let mut args = vec!["dataset", "export", "--out", out.to_str().unwrap()];
    args.extend(extra.iter().copied());
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(args)
        .env_clear()
        .env("SPAWN_DATABASE_URL", url)
        .env("HOME", out)
        .output()
        .expect("run spawn dataset export")
}

fn seed(client: &mut postgres::Client) {
    client
        .execute(
            "insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) \
             values (1, 'M1', 'human', 1000, 2000)",
            &[],
        )
        .unwrap();
    client
        .execute(
            "insert into mission_tasks \
             (id, mission_id, kind, agent_id, session_id, brief, state, created_by, \
              created_at_ms, updated_at_ms, revisions) \
             values (10, 1, 'ephemeral', 'agent_w1', 'session_t1', \
                     $1, 'landed', 'human', 1100, 2100, 1), \
                    (11, 1, 'ephemeral', 'agent_w2', 'session_t2', \
                     'still running', 'assigned', 'human', 1200, 2200, 0)",
            &[&"Goal with owner@example.com and /home/tiger/private and 10.0.0.1"],
        )
        .unwrap();

    // One priced and one unpriced (usd null) cost message for task 10.
    let cost_rows: [(&str, Option<&str>); 2] = [("m1", Some("0.002")), ("m2", None)];
    for (mid, usd) in cost_rows {
        client
            .execute(
                "insert into spawn_cost_messages \
                 (message_id, execution_id, agent_id, session_id, task_id, model, at_ms, \
                  input_tokens, output_tokens, cache_write_tokens, cache_read_tokens, \
                  usd, event_id, event_at_ms, recorded_at_ms) \
                 values ($1, 'exec_1', 'agent_w1', 'session_t1', 10, 'model-x', 1500, \
                         100, 50, 0, 10, $2::text::numeric, 1, 1500, 1500)",
                &[&mid, &usd],
            )
            .unwrap();
    }

    let control = serde_json::json!({
        "name": "control.recorded",
        "detail": {"record": {
            "type": "task.gated", "id": 10, "verdict": "accepted", "class": "quality",
            "revision": 1, "scenarios": 2, "passed": ["a.sh", "b.sh"],
            "reason": "ok", "judging": "j-test-1"
        }}
    });
    client
        .execute(
            "insert into spawn_events \
             (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
             values ('session_control', 'session_control', 'control', $1, 1, 1600)",
            &[&control],
        )
        .unwrap();

    let steps: [(i64, &str, Value); 3] = [
        (
            1,
            "tool.started",
            serde_json::json!({"tool_name": "Bash", "summary": format!("curl {}", fake_token())}),
        ),
        (
            2,
            "tool.failed",
            serde_json::json!({"tool_use_id": "u1", "error": "missing /home/tiger/x"}),
        ),
        (
            3,
            "artifact.committed",
            serde_json::json!({"reason": "tool_completed",
                "artifact": {"project": "missions", "branch": "b1", "commit": "a".repeat(40)},
                "files": ["src/main.rs"]}),
        ),
    ];
    for (seq, name, detail) in steps {
        let kind = serde_json::json!({"name": name, "detail": detail});
        client
            .execute(
                "insert into spawn_events \
                 (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
                 values ('agent_w1', 'session_t1', 'bridge', $1, $2, $3)",
                &[&kind, &seq, &(1700 + seq)],
            )
            .unwrap();
    }
}

fn fake_token() -> String {
    // Assembled at runtime so no complete provider-shaped literal is committed.
    format!("ghp_{}", "1".repeat(36))
}

fn read_jsonl(path: &std::path::Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn export_redacts_and_reports_honest_missing_data_over_pg() {
    let schema = TestSchema::new("swe_export");
    let _store = schema.store();
    let mut admin = spawn_postgres::testing::common::admin(schema.name());
    seed(&mut admin);

    let scratch = Scratch::new("swe", "export");
    let out = scratch.join("out");
    let output = run_export(&schema, out.as_path(), &[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let jsonl = out.join("swe-trajectories.jsonl");
    let summary_path = out.join("swe-summary.json");
    assert!(jsonl.is_file() && summary_path.is_file());
    let records = read_jsonl(&jsonl);
    assert_eq!(
        records.len(),
        1,
        "only the finished task is exported by default"
    );
    let rec = &records[0];
    assert_eq!(rec["task_id"], 10);
    assert_eq!(rec["state"], "landed");

    let raw = std::fs::read_to_string(jsonl.as_path()).unwrap();
    assert!(!raw.contains("owner@example.com"));
    assert!(!raw.contains("/home/tiger/private"));
    assert!(!raw.contains("10.0.0.1"));
    assert!(!raw.contains(&fake_token()));
    assert!(raw.contains("[EMAIL]") && raw.contains("[HOME_PATH]") && raw.contains("[HOST]"));
    assert!(raw.contains("[SECRET]"));

    // Ordered steps, projected detail, gate and commit.
    let steps = rec["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["seq"], 1);
    assert!(steps[0]["event_id"].as_i64().unwrap() > 0);
    assert_eq!(steps[0]["detail"]["tool"], "Bash");
    assert!(
        steps[1]["detail"]["error"]
            .as_str()
            .unwrap()
            .contains("[HOME_PATH]")
    );
    assert_eq!(rec["gates"][0]["verdict"], "accepted");
    assert_eq!(rec["gates"][0]["scenarios_passed"], 2);
    assert_eq!(rec["commits"][0]["commit"].as_str().unwrap().len(), 40);
    assert!(rec["diff_stats"].is_null());

    // Cost: one unpriced message keeps usd_total null, never 0.00.
    let cost = &rec["cost"];
    assert_eq!(cost["message_count"], 2);
    assert_eq!(cost["unpriced_messages"], 1);
    assert!(cost["usd_total"].is_null());

    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(summary_path.as_path()).unwrap()).unwrap();
    assert_eq!(summary["records"], 1);
    assert_eq!(summary["tasks_excluded_open"], 1);
    assert!(summary["cost_totals"]["usd_total"].is_null());
    assert_eq!(summary["cost_totals"]["usd_unpriced_messages"], 1);
    assert_eq!(summary["missing_data"]["tasks_without_diff_stats"], 1);
    assert!(summary["redaction_counts"]["secrets"].as_u64().unwrap() >= 1);
    assert!(summary["redaction_counts"]["emails"].as_u64().unwrap() >= 1);
    assert_eq!(summary["source"]["read_only"].as_bool(), Some(true));

    // 0600 files in a 0700 directory.
    assert_eq!(
        std::fs::metadata(out.as_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(jsonl.as_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Deterministic JSONL across runs.
    let out2 = scratch.join("out2");
    let output2 = run_export(&schema, out2.as_path(), &[]);
    assert_eq!(output2.status.code(), Some(0));
    let jsonl2 = std::fs::read(out2.join("swe-trajectories.jsonl")).unwrap();
    let jsonl_bytes = std::fs::read(&jsonl).unwrap();
    assert_eq!(jsonl_bytes, jsonl2);

    // --include-open adds the assigned task.
    let out3 = scratch.join("out3");
    let output3 = run_export(&schema, out3.as_path(), &["--include-open"]);
    assert_eq!(
        output3.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output3.stderr)
    );
    assert_eq!(read_jsonl(&out3.join("swe-trajectories.jsonl")).len(), 2);
}

#[test]
fn export_rejects_unknown_flag_without_db() {
    let out = PathBuf::from("/nonexistent-swe-out");
    let output = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args([
            "dataset",
            "export",
            "--out",
            out.to_str().unwrap(),
            "--nope",
        ])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--nope"));
}
