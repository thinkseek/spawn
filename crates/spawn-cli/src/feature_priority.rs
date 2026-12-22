//! `spawn features priority`: programmatic chain-tier, heat-weight, and fatality priority ranking.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::{Value, json};

const USAGE: &str =
    "usage: spawn features priority [--days <N>] [--root <dir>] [--registry <file>] [--json]";

const MAIN_CHAIN: &[&str] = &[
    "cap-mission-dispatch",
    "cap-rsi-integration-gate",
    "cap-node-registry",
    "cap-postgres-event-log",
    "cap-git-workspaces",
    "cap-cow-cas-workspaces",
    "cap-verifiable-chain-kernel",
];
const CORE_CHAIN: &[&str] = &[
    "cap-agent-grading",
    "cap-fleet-self-healing",
    "cap-mission-resident-runtime",
    "cap-interactive-terminal-bridge",
    "cap-bridge-events",
    "cap-serve-http-api",
    "cap-alerts-and-acks",
    "cap-semantic-observer",
    "cap-deploy-and-systemd",
    "cap-dual-arch-release-pipeline",
    "cap-feature-map-status",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub(crate) enum ChainTier {
    Main {},
    Core {},
    Support {},
}

impl ChainTier {
    fn of(id: &str) -> Self {
        if MAIN_CHAIN.contains(&id) {
            Self::Main {}
        } else if CORE_CHAIN.contains(&id) {
            Self::Core {}
        } else {
            Self::Support {}
        }
    }
    const fn name(self) -> &'static str {
        match self {
            Self::Main {} => "main_chain",
            Self::Core {} => "core_chain",
            Self::Support {} => "support_chain",
        }
    }
    const fn fatality_base(self) -> u32 {
        match self {
            Self::Main {} => 85,
            Self::Core {} => 60,
            Self::Support {} => 30,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CapabilityPriority {
    pub(crate) id: String,
    pub(crate) domain: String,
    pub(crate) chain: ChainTier,
    pub(crate) verified: bool,
    pub(crate) fan_in: usize,
    pub(crate) churn_commits: usize,
    pub(crate) heat_score: u32,
    pub(crate) fatality_score: u32,
    pub(crate) priority_score: u32,
    pub(crate) band: &'static str,
}

fn git_file_churn(root: &Path, days: u32) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let Ok(out) = Command::new("git")
        .current_dir(root)
        .args([
            "log",
            &format!("--since={days} days ago"),
            "--name-only",
            "--pretty=format:",
        ])
        .output()
    else {
        return counts;
    };
    if out.status.success() {
        for p in String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *counts.entry(p.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub(crate) fn compute_priority(
    registry: &Value,
    file_churn: &HashMap<String, usize>,
) -> Vec<CapabilityPriority> {
    let feats = registry["features"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut fan_in: HashMap<&str, usize> = HashMap::new();
    for f in feats {
        for rel in f["relations"].as_array().into_iter().flatten() {
            if matches!(
                rel["kind"].as_str(),
                Some("depends_on" | "uses" | "verified_by")
            ) && let Some(t) = rel["target"].as_str()
            {
                *fan_in.entry(t).or_insert(0) += 1;
            }
        }
    }
    let rows: Vec<_> = feats
        .iter()
        .filter(|f| f["kind"].as_str() == Some("capability"))
        .filter_map(|f| {
            let id = f["id"].as_str()?;
            let churn: usize = f["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|p| file_churn.get(p).copied().unwrap_or(0))
                .sum();
            Some((
                id,
                f["parent"].as_str().unwrap_or("unknown"),
                f.get("verification").is_some_and(Value::is_object),
                fan_in.get(id).copied().unwrap_or(0),
                churn,
            ))
        })
        .collect();
    let max_churn = rows.iter().map(|r| r.4).max().unwrap_or(1).max(1);
    let max_fan = rows.iter().map(|r| r.3).max().unwrap_or(1).max(1);
    let mut caps: Vec<_> = rows
        .into_iter()
        .map(|(id, dom, verified, fan, churn)| {
            let chain = ChainTier::of(id);
            let heat = u32::try_from((churn * 100) / max_churn).unwrap_or(100);
            let blast = u32::try_from((fan * 100) / max_fan).unwrap_or(100);
            let fatality = (chain.fatality_base() + if verified { 0 } else { 15 }).min(100);
            let score = ((55 * fatality + 30 * heat + 15 * blast) / 100).min(100);
            let band = if score >= 75 {
                "P0"
            } else if score >= 50 {
                "P1"
            } else {
                "P2"
            };
            CapabilityPriority {
                id: id.into(),
                domain: dom.into(),
                chain,
                verified,
                fan_in: fan,
                churn_commits: churn,
                heat_score: heat,
                fatality_score: fatality,
                priority_score: score,
                band,
            }
        })
        .collect();
    caps.sort_by(|a, b| {
        b.priority_score
            .cmp(&a.priority_score)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| a.id.cmp(&b.id))
    });
    caps
}

fn chain_rollups(caps: &[CapabilityPriority]) -> Vec<Value> {
    let mut m: BTreeMap<&'static str, (usize, usize, usize, usize, u32)> = BTreeMap::new();
    for c in caps {
        let e = m.entry(c.chain.name()).or_default();
        e.0 += 1;
        e.1 += usize::from(c.band == "P0");
        e.2 += usize::from(c.band == "P1");
        e.3 += c.churn_commits;
        e.4 += c.priority_score;
    }
    ["main_chain", "core_chain", "support_chain"]
        .into_iter()
        .filter_map(|k| {
            let &(n, p0, p1, churn, sum) = m.get(k)?;
            Some(json!({"chain": k, "capabilities": n, "p0_count": p0, "p1_count": p1,
                        "total_churn": churn, "avg_priority": sum / u32::try_from(n.max(1)).unwrap_or(1)}))
        })
        .collect()
}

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
    let churn = git_file_churn(&root, days);
    let caps = compute_priority(&registry, &churn);
    let chains = chain_rollups(&caps);
    let mut hotspots: Vec<_> = churn.iter().collect();
    hotspots.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    hotspots.truncate(12);
    if flags.switch("json") {
        let out = json!({"window_days": days, "chains": chains, "capabilities": caps,
            "top_hotspots": hotspots.iter().map(|(p, c)| json!({"path": p, "commits": c})).collect::<Vec<_>>()});
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    println!("Feature-Map Chain & Heat Priority ({days}d window):");
    for ch in &chains {
        println!(
            "  {:<14} caps={:<2} P0={:<2} P1={:<2} churn={:<5} avg={}",
            ch["chain"].as_str().unwrap_or(""),
            ch["capabilities"],
            ch["p0_count"],
            ch["p1_count"],
            ch["total_churn"],
            ch["avg_priority"]
        );
    }
    println!("\nTop Capabilities (55% Fatality + 30% Heat + 15% Blast):");
    for c in caps.iter().take(15) {
        println!(
            "  [{}] {:>3}  {:<13} heat={:>3} (churn={:>4}) fan={:>2}  {}",
            c.band,
            c.priority_score,
            c.chain.name(),
            c.heat_score,
            c.churn_commits,
            c.fan_in,
            c.id
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn priority_ranks_hot_main_chain_above_cold_support() {
        let reg = json!({"features": [
            {"id": "cap-mission-dispatch", "kind": "capability", "parent": "domain-missions-fleet",
             "files": ["src/a.rs"], "verification": {"check": {"kind": "check", "name": "t"}}},
            {"id": "cap-web-show-view", "kind": "capability", "parent": "domain-dashboard-web",
             "files": ["src/b.rs"], "relations": [{"kind": "depends_on", "target": "cap-mission-dispatch"}]}
        ]});
        let caps = compute_priority(
            &reg,
            &HashMap::from([("src/a.rs".into(), 40), ("src/b.rs".into(), 2)]),
        );
        assert_eq!(caps[0].id, "cap-mission-dispatch");
        assert_eq!(caps[0].band, "P0");
        assert!(caps[0].priority_score > caps[1].priority_score);
    }
}
