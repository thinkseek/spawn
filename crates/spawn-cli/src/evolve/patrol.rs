//! Pure-Rust standing RSI patrol (`spawn evolve patrol`):
//! 1. Verifies all `spec/cairn/*.ca` kernels in parallel (`verify_cairn_fleet`).
//! 2. Runs `grade eval-router` regression + metamorphic gates on `holdout_60` & `adversarial_vault`.
//! 3. Scans coupling complexity (`check-code-health.py --coupling --json`).
//! 4. Periodically runs bounded cross-family white-box `red-team` probes against compiled
//!    `brief-v5` rules into `<state-dir>/candidate-vault.json` and records survival rate.
//! 5. Atomically persists `<state-dir>/latest.json` and bounded `<state-dir>/history.jsonl`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::adversary::{RedTeamCfg, run_red_team_round};
use super::{DEFAULT_API_URL, flag, verify_cairn_fleet};
use crate::config::home_dir;

const MAX_HISTORY_LINES: usize = 200;
const PATROL_SCHEMA: &str = "spawn.evolve-patrol.v1";
const ROTATING_ATTACKERS: [&str; 2] = ["kimi-k3-2-flash-261221", "deepseek-v4-1-flash-261214"];
const CLASSIFIER_RUBRIC: &str = "Two-axis task classification into {\"difficulty\":\"l1|l2|l3\",\"urgency\":\"interactive|async\"}.\n\
- l1: Mechanical/deterministic edit, typo, lint/format, config/flag/version edit, read-only list/grep.\n\
- l2: Self-contained feature, UI, API, benchmark/eval report, test suite, localized bugfix, standalone greenfield tool.\n\
- l3: High-blast-radius systems core, concurrency/deadlock/race/consensus, storage/object-db data loss, security/sandbox/auth audit, ReDoS, compiler/SMT backend soundness, zero-downtime migration, cross-cutting redesign, formal proof.\n\
- interactive (default): Human/live incident waiting now (urgent/outage overrides batch mentions).\n\
- async: Deferred/background/nightly/batch/offline/periodic/relaxed deadline (tonight, tomorrow, EOD, no rush).";

#[derive(Debug, Default, Serialize, Deserialize)]
struct PatrolMeta {
    last_red_team_ms: i64,
    round: usize,
}

fn default_state_dir() -> PathBuf {
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state/spawn/evolve-patrol")
}

fn run_eval_router_gate(cases_path: &Path) -> Value {
    let Ok(exe) = std::env::current_exe() else {
        return json!({"ok": false, "error": "current_exe unavailable"});
    };
    let Ok(out) = Command::new(exe)
        .args(["grade", "eval-router", "--cases"])
        .arg(cases_path)
        .args(["--skip-replay", "--json"])
        .output()
    else {
        return json!({"ok": false, "error": "exec eval-router failed"});
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout) else {
        return json!({"ok": false, "error": "bad eval-router json"});
    };
    let cg = &doc["classifier_gate"];
    let verdict = doc["verdict"].as_str().unwrap_or("unknown");
    json!({
        "ok": verdict == "promote" && cg["fatal_l3_to_l1_misses"].as_u64() == Some(0),
        "verdict": verdict,
        "total": cg["total"],
        "joint_acc_bps": cg["joint_acc_bps"],
        "difficulty_acc_bps": cg["difficulty_acc_bps"],
        "urgency_acc_bps": cg["urgency_acc_bps"],
        "fatal_l3_to_l1_misses": cg["fatal_l3_to_l1_misses"],
        "metamorphic_stability_pct": cg["metamorphic_stability_pct"],
    })
}

fn run_coupling_scan(repo: &Path) -> Value {
    let script = repo.join("scripts/check-code-health.py");
    if !script.is_file() {
        return json!({"ok": false, "error": "missing scripts/check-code-health.py"});
    }
    let Ok(out) = Command::new("python3")
        .args(["-I"])
        .arg(&script)
        .args(["--coupling", "--json"])
        .output()
    else {
        return json!({"ok": false, "error": "exec check-code-health failed"});
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout) else {
        return json!({"ok": false, "error": "bad check-code-health json"});
    };
    let cp = &doc["coupling"];
    let top: Vec<Value> = cp["compress_candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .take(5)
        .map(|c| {
            json!({
                "module": c["module"], "cochange_debt": c["cochange_debt"],
                "min_headroom": c["min_headroom"], "reasons": c["reasons"],
            })
        })
        .collect();
    json!({
        "ok": doc["ok"].as_bool().unwrap_or(false),
        "analyzed_commits": cp["analyzed_commits"],
        "compress_history_due": cp["compress_history_due"],
        "candidates_count": cp["compress_candidates"].as_array().map_or(0, Vec::len),
        "top_candidates": top,
    })
}

pub(super) fn slice_classifier_rules(grading_rs: &str) -> String {
    let start = grading_rs.find("const SECURITY_STEMS").unwrap_or(0);
    let end = grading_rs[start..]
        .find("pub const REPROBE_INTERVAL_MS")
        .map_or(grading_rs.len(), |off| start + off);
    grading_rs[start..end].to_string()
}

fn maybe_run_periodic_red_team(
    repo: &Path,
    state_dir: &Path,
    count: usize,
    every_hours: u64,
    api_url: &str,
) -> Value {
    let meta_path = state_dir.join("patrol-meta.json");
    let mut meta: PatrolMeta = fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let now_ms = spawn_core::server_error::now_ms();
    let interval_ms = i64::try_from(every_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX);
    let vault_path = state_dir.join("candidate-vault.json");
    if meta.last_red_team_ms > 0 && now_ms.saturating_sub(meta.last_red_team_ms) < interval_ms {
        let survival = vault_path
            .is_file()
            .then(|| run_eval_router_gate(&vault_path));
        return json!({"status": "cooldown", "round": meta.round, "candidate_vault_eval": survival});
    }
    let grading_path = repo.join("crates/spawn-core/src/grading.rs");
    let Ok(raw_rs) = fs::read_to_string(&grading_path) else {
        return json!({"status": "skipped", "reason": "missing grading.rs"});
    };
    let code = slice_classifier_rules(&raw_rs);
    let attacker = ROTATING_ATTACKERS[meta.round % ROTATING_ATTACKERS.len()];
    let judges = vec![
        ROTATING_ATTACKERS[0].to_string(),
        ROTATING_ATTACKERS[1].to_string(),
    ];
    let exclude = [
        "evals/routing/adversarial_60.json",
        "evals/routing/holdout_60.json",
        "evals/routing/adversarial_vault.json",
    ]
    .into_iter()
    .map(|rel| repo.join(rel).to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(",");
    let cfg = RedTeamCfg {
        api_url,
        red_team_model: attacker,
        judge_models: &judges,
        rubric: CLASSIFIER_RUBRIC,
        vault_path: &vault_path,
        exclude_csv: Some(&exclude),
        count,
    };
    match run_red_team_round(&code, &cfg) {
        Ok(sum) => {
            meta.last_red_team_ms = now_ms;
            meta.round = meta.round.saturating_add(1);
            let _ = write_atomic(
                &meta_path,
                &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
            );
            let survival = vault_path
                .is_file()
                .then(|| run_eval_router_gate(&vault_path));
            json!({"status": "ran", "round": meta.round, "summary": sum, "candidate_vault_eval": survival})
        }
        Err(err) => json!({"status": "error", "attacker": attacker, "error": err}),
    }
}

pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {}: {e}", path.display())
    })
}

pub(super) fn append_bounded_jsonl(
    path: &Path,
    line: &str,
    max_lines: usize,
) -> Result<(), String> {
    let mut lines: Vec<String> = fs::read_to_string(path)
        .ok()
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default();
    lines.push(line.to_string());
    if lines.len() > max_lines {
        let drop_n = lines.len() - max_lines;
        lines.drain(0..drop_n);
    }
    let mut body = lines.join("\n");
    body.push('\n');
    write_atomic(path, body.as_bytes())
}

pub(super) fn patrol_cmd(args: &[String]) -> Result<i32, String> {
    let repo = flag(args, "--repo").map_or_else(|| PathBuf::from("."), PathBuf::from);
    let state_dir = flag(args, "--state-dir").map_or_else(default_state_dir, PathBuf::from);
    let rt_count: usize = flag(args, "--red-team-count")
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
        .clamp(0, 12);
    let rt_hours: u64 = flag(args, "--red-team-every-hours")
        .and_then(|s| s.parse().ok())
        .unwrap_or(12);
    let skip_rt = args.iter().any(|a| a == "--skip-red-team") || rt_count == 0;
    let api_url = flag(args, "--api-url").unwrap_or_else(|| DEFAULT_API_URL.into());
    let as_json = args.iter().any(|a| a == "--json");

    let cairn =
        verify_cairn_fleet(&repo, false, 4).unwrap_or_else(|e| json!({"ok": false, "error": e}));
    let holdout = run_eval_router_gate(&repo.join("evals/routing/holdout_60.json"));
    let vault = run_eval_router_gate(&repo.join("evals/routing/adversarial_vault.json"));
    let coupling = run_coupling_scan(&repo);
    let red_team = if skip_rt {
        json!({"status": "skipped"})
    } else {
        maybe_run_periodic_red_team(&repo, &state_dir, rt_count, rt_hours, &api_url)
    };

    let ok = cairn["ok"].as_bool().unwrap_or(false)
        && holdout["ok"].as_bool().unwrap_or(false)
        && vault["ok"].as_bool().unwrap_or(false)
        && coupling["ok"].as_bool().unwrap_or(false);
    let now_ms = spawn_core::server_error::now_ms();
    let report = json!({
        "schema": PATROL_SCHEMA, "timestamp_ms": now_ms, "ok": ok,
        "repo": repo.display().to_string(),
        "cairn_fleet": cairn,
        "classifier_gates": {"holdout_60": holdout, "adversarial_vault": vault},
        "coupling": coupling,
        "red_team": red_team,
    });
    let latest_bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
    write_atomic(&state_dir.join("latest.json"), &latest_bytes)?;
    let compact = json!({
        "ts": now_ms, "ok": ok,
        "cairn": format!("{}/{}", report["cairn_fleet"]["passed"], report["cairn_fleet"]["total"]),
        "holdout_bps": report["classifier_gates"]["holdout_60"]["joint_acc_bps"],
        "vault_bps": report["classifier_gates"]["adversarial_vault"]["joint_acc_bps"],
        "compress_due": report["coupling"]["compress_history_due"],
        "red_team": report["red_team"]["status"],
    });
    append_bounded_jsonl(
        &state_dir.join("history.jsonl"),
        &compact.to_string(),
        MAX_HISTORY_LINES,
    )?;
    if as_json {
        println!("{}", String::from_utf8_lossy(&latest_bytes));
    } else {
        println!(
            "evolve patrol: ok={ok} cairn={}/{} holdout={}bps vault={}bps compress_due={} red_team={}",
            report["cairn_fleet"]["passed"],
            report["cairn_fleet"]["total"],
            report["classifier_gates"]["holdout_60"]["joint_acc_bps"],
            report["classifier_gates"]["adversarial_vault"]["joint_acc_bps"],
            report["coupling"]["compress_history_due"],
            report["red_team"]["status"].as_str().unwrap_or("unknown"),
        );
    }
    Ok(i32::from(!ok))
}
