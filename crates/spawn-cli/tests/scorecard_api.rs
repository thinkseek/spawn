//! End-to-end contract for `/api/scorecard` control-plane fallback vs strict `spawn scorecard` CLI.

#![allow(clippy::disallowed_methods)]

mod common;
#[path = "common/pg_schema.rs"]
mod pg_schema;
#[path = "common/serve_proc.rs"]
mod serve_proc;

use std::path::Path;
use std::process::Command;

use common::Scratch;
use pg_schema::schema_url;
use serve_proc::ServeProcess;
use spawn_postgres::testing::TestSchema;

const BIN: &str = env!("CARGO_BIN_EXE_spawn");

fn scratch(case: &str) -> Scratch {
    Scratch::new("scorecard-api", case)
}

fn start_serve(url: &str, root: Option<&Path>, scratch: &Path) -> ServeProcess {
    ServeProcess::start(BIN, scratch, scratch, "", |cmd| {
        cmd.env("SPAWN_SERVE_DATABASE_URL", url);
        if let Some(r) = root {
            cmd.env("SPAWN_WORKSPACE_ROOT", r);
        }
    })
}

#[test]
fn scorecard_cli_strict_root_error_vs_api_200_degraded_window_matrix() {
    let schema = TestSchema::new("scorecard_api_matrix");
    let _migrated = schema.store();
    let url = schema_url(&schema);

    // 1. Strict CLI without --root or SPAWN_WORKSPACE_ROOT exits non-zero naming root contract.
    let cli_sc = scratch("cli");
    let home = cli_sc.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let cli = Command::new(BIN)
        .args(["scorecard", "--json"])
        .current_dir(&cli_sc.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("SPAWN_DATABASE_URL", &url)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&cli.stderr);
    assert!(cli.status.code() != Some(0) && cli.stdout.is_empty());
    assert!(
        err.contains("no transcript archive to read the cost from")
            && err.contains("SPAWN_WORKSPACE_ROOT is not set"),
        "{err}"
    );

    // 2. HTTP /api/scorecard degrades to 200 empty-archive window across all 4 missing/empty root shapes.
    let cases_sc = scratch("api-cases");
    let empty_ws = cases_sc.0.join("ws-empty");
    std::fs::create_dir_all(&empty_ws).unwrap();
    let absent_ws = cases_sc.0.join("ws-absent");
    for (label, root) in [
        ("unset", None),
        ("empty-dir", Some(empty_ws.as_path())),
        ("absent-dir", Some(absent_ws.as_path())),
        ("empty-string", Some(Path::new(""))),
    ] {
        let sub = scratch(label);
        let mut srv = start_serve(&url, root, &sub.0);
        let (status, body) = srv.get("/api/scorecard", "Accept: application/json\r\n");
        assert_eq!(status, 200, "{label}: {body}");
        let card: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (
                card.get("error"),
                card["tokens_short"].as_str(),
                card["tokens_from_ms"].is_null(),
                card["settling"].as_bool()
            ),
            (None, Some("window"), true, Some(false)),
            "{label}"
        );
        let fleet = card["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["scope"] == "fleet")
            .unwrap();
        assert_eq!(
            (
                fleet["system_friction"]["incidents"].as_i64(),
                fleet["system_friction"]["judged_tasks"].as_i64(),
                fleet["system_friction"]["tax"].is_null(),
                fleet["dimensions"]["cost"]["tokens"].as_i64(),
                fleet["dimensions"]["cost"]["value"].is_null()
            ),
            (Some(0), Some(0), true, Some(0), true),
            "{label}"
        );
    }
}

#[test]
fn scorecard_delivery_cli_matches_api_and_reports_window_modes() {
    let schema = TestSchema::new("scorecard_delivery_api");
    let _migrated = schema.store();
    let url = schema_url(&schema);
    let cli_sc = scratch("delivery-cli");
    let home = cli_sc.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let del_cli = Command::new(BIN)
        .args(["scorecard", "delivery", "--since", "7d", "--json"])
        .current_dir(&cli_sc.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("SPAWN_DATABASE_URL", &url)
        .output()
        .unwrap();
    assert!(
        del_cli.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&del_cli.stderr)
    );
    let del_json: serde_json::Value = serde_json::from_slice(&del_cli.stdout).unwrap();
    assert_eq!(del_json["coverage"]["window_tasks"].as_u64(), Some(0));
    assert_eq!(del_json["overall"]["closed_tasks"].as_u64(), Some(0));
    assert_eq!(del_json["window_mode"], "cohort_created");
    assert_eq!(
        del_json["activity_window"]["window_mode"],
        "activity_events"
    );
    assert_eq!(del_json["overall"]["wall_gap_ms"].as_i64(), Some(0));

    let del_sub = scratch("delivery-http");
    let mut del_srv = start_serve(&url, None, &del_sub.0);
    let (status, body) = del_srv.get(
        "/api/scorecard/delivery?since=7d",
        "Accept: application/json\r\n",
    );
    assert_eq!(status, 200, "{body}");
    let api_json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(api_json["coverage"]["window_tasks"].as_u64(), Some(0));
    assert_eq!(api_json["window_mode"], "cohort_created");
    assert_eq!(
        api_json["activity_window"]["window_mode"],
        "activity_events"
    );
    let (bad_status, _) = del_srv.get(
        "/api/scorecard/delivery?mission=abc",
        "Accept: application/json\r\n",
    );
    assert_eq!(bad_status, 400);
}
