//! `spawn features priority`: CLI wrapper over `spawn_core::feature_priority`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use spawn_core::feature_priority::{GitChurn, LiveSignals, compute_priority};

fn git_churn_snapshot(repo: &Path, days: u32) -> GitChurn {
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "log",
            &format!("--since={days} days ago"),
            "--name-only",
            "--pretty=format:COMMIT:%H",
        ])
        .output()
    else {
        return GitChurn::default();
    };
    if !out.status.success() {
        return GitChurn::default();
    }
    GitChurn::from_git_log_output(&String::from_utf8_lossy(&out.stdout))
}

const USAGE: &str =
    "usage: spawn features priority [--days <N>] [--root <dir>] [--registry <file>] [--json]";

pub(crate) fn cmd_priority(args: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse_with_switches(args, &["json"])?;
    if let Some(bad) = flags
        .names()
        .find(|n| !["days", "root", "registry"].contains(n))
    {
        return Err(format!("unexpected flag --{bad}\n{USAGE}"));
    }
    let days = flags
        .get("days")
        .map(|v| {
            v.parse::<u32>()
                .ok()
                .filter(|&d| (1..=365).contains(&d))
                .ok_or_else(|| format!("--days must be 1..=365\n{USAGE}"))
        })
        .transpose()?
        .unwrap_or(30);
    let root = flags
        .get("root")
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let reg_path = flags.get("registry").map_or_else(
        || root.join("docs/feature-map/registry.json"),
        PathBuf::from,
    );
    let registry: Value = serde_json::from_str(
        &std::fs::read_to_string(&reg_path)
            .map_err(|e| format!("read {}: {e}", reg_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", reg_path.display()))?;
    let churn = git_churn_snapshot(&root, days);
    let report = compute_priority(&registry, &churn, &LiveSignals::default());
    if flags.switch("json") {
        let out = json!({
            "window_days": days,
            "chains": report.chains,
            "capabilities": report.capabilities,
            "top_hotspots": report.top_hotspots,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    println!("Feature-Map Chain & Heat Priority ({days}d code-only deduplicated window):");
    for ch in &report.chains {
        println!(
            "  {:<14} caps={:<2} P0={:<2} P1={:<2} P2={:<2} churn={:<5} avg={}",
            ch.chain,
            ch.capabilities,
            ch.p0_count,
            ch.p1_count,
            ch.p2_count,
            ch.total_churn,
            ch.avg_priority
        );
    }
    println!("\nTop Capabilities (55% Fatality + 30% Heat + 15% Blast):");
    for c in report.capabilities.iter().take(15) {
        let xrepo = if c.cross_repo { " xrepo" } else { "" };
        println!(
            "  [{}] {:>3}  {:<13} heat={:>3} (churn={:>3}) blast={:>3} (fan={:>2}{xrepo})  {}",
            c.band.as_str(),
            c.priority_score,
            c.chain.chain_name(),
            c.heat_score,
            c.churn_commits,
            c.blast_score,
            c.fan_in,
            c.id
        );
    }
    Ok(0)
}
