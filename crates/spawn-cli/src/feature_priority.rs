//! `spawn features priority`: programmatic chain-tier, heat-weight, and fatality priority ranking.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::Value;

const USAGE: &str =
    "usage: spawn features priority [--days <N>] [--root <dir>] [--registry <file>] [--json]";
const DEFAULT_DAYS: u32 = 30;
const MAX_DAYS: u32 = 365;

const MAIN_CHAIN_CAPS: &[&str] = &[
    "cap-mission-dispatch",
    "cap-rsi-integration-gate",
    "cap-node-registry",
    "cap-postgres-event-log",
    "cap-git-workspaces",
    "cap-cow-cas-workspaces",
    "cap-verifiable-chain-kernel",
];

const CORE_CHAIN_CAPS: &[&str] = &[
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub(crate) enum ChainTier {
    Main {},
    Core {},
    Support {},
}

impl ChainTier {
    fn for_capability(id: &str) -> Self {
        if MAIN_CHAIN_CAPS.contains(&id) {
            Self::Main {}
        } else if CORE_CHAIN_CAPS.contains(&id) {
            Self::Core {}
        } else {
            Self::Support {}
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Main {} => "main_chain",
            Self::Core {} => "core_chain",
            Self::Support {} => "support_chain",
        }
    }

    const fn base_fatality(self) -> u32 {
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

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FileHotspot {
    pub(crate) path: String,
    pub(crate) commits: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ChainSummary {
    pub(crate) chain: &'static str,
    pub(crate) capabilities: usize,
    pub(crate) p0_count: usize,
    pub(crate) p1_count: usize,
    pub(crate) total_churn: usize,
    pub(crate) avg_priority: u32,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PriorityReport {
    pub(crate) window_days: u32,
    pub(crate) chains: Vec<ChainSummary>,
    pub(crate) capabilities: Vec<CapabilityPriority>,
    pub(crate) top_hotspots: Vec<FileHotspot>,
}

fn git_file_churn(root: &Path, days: u32) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let since = format!("--since={days} days ago");
    let Ok(out) = Command::new("git")
        .current_dir(root)
        .args(["log", &since, "--name-only", "--pretty=format:"])
        .output()
    else {
        return counts;
    };
    if !out.status.success() {
        return counts;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let p = line.trim();
        if !p.is_empty() {
            *counts.entry(p.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub(crate) fn compute_priority(
    registry: &Value,
    file_churn: &HashMap<String, usize>,
    window_days: u32,
) -> PriorityReport {
    let features = registry["features"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut fan_in: HashMap<String, usize> = HashMap::new();
    for f in features {
        for rel in f["relations"].as_array().into_iter().flatten() {
            if matches!(
                rel["kind"].as_str(),
                Some("depends_on" | "uses" | "verified_by")
            ) && let Some(t) = rel["target"].as_str()
            {
                *fan_in.entry(t.to_string()).or_insert(0) += 1;
            }
        }
    }

    let mut raw_caps = Vec::new();
    let mut max_churn = 1usize;
    let mut max_fan = 1usize;
    for f in features {
        if f["kind"].as_str() != Some("capability") {
            continue;
        }
        let Some(id) = f["id"].as_str() else { continue };
        let domain = f["parent"].as_str().unwrap_or("unknown").to_string();
        let verified = f.get("verification").is_some_and(Value::is_object);
        let churn: usize = f["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|p| file_churn.get(p).copied().unwrap_or(0))
            .sum();
        let fan = fan_in.get(id).copied().unwrap_or(0);
        max_churn = max_churn.max(churn);
        max_fan = max_fan.max(fan);
        raw_caps.push((id.to_string(), domain, verified, fan, churn));
    }

    let mut capabilities: Vec<CapabilityPriority> = raw_caps
        .into_iter()
        .map(|(id, domain, verified, fan, churn)| {
            let chain = ChainTier::for_capability(&id);
            let heat_score = u32::try_from((churn * 100) / max_churn).unwrap_or(100);
            let blast_score = u32::try_from((fan * 100) / max_fan).unwrap_or(100);
            let fatality_score = (chain.base_fatality() + if verified { 0 } else { 15 }).min(100);
            let priority_score =
                ((55 * fatality_score + 30 * heat_score + 15 * blast_score) / 100).min(100);
            let band = if priority_score >= 75 {
                "P0"
            } else if priority_score >= 50 {
                "P1"
            } else {
                "P2"
            };
            CapabilityPriority {
                id,
                domain,
                chain,
                verified,
                fan_in: fan,
                churn_commits: churn,
                heat_score,
                fatality_score,
                priority_score,
                band,
            }
        })
        .collect();

    capabilities.sort_by(|a, b| {
        b.priority_score
            .cmp(&a.priority_score)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| a.id.cmp(&b.id))
    });

    PriorityReport {
        window_days,
        chains: summarize_chains(&capabilities),
        capabilities,
        top_hotspots: top_file_hotspots(file_churn, 12),
    }
}

fn summarize_chains(capabilities: &[CapabilityPriority]) -> Vec<ChainSummary> {
    let mut by_chain: BTreeMap<&'static str, (usize, usize, usize, usize, u32)> = BTreeMap::new();
    for c in capabilities {
        let e = by_chain.entry(c.chain.as_str()).or_default();
        e.0 += 1;
        if c.band == "P0" {
            e.1 += 1;
        } else if c.band == "P1" {
            e.2 += 1;
        }
        e.3 += c.churn_commits;
        e.4 += c.priority_score;
    }
    ["main_chain", "core_chain", "support_chain"]
        .into_iter()
        .filter_map(|name| {
            let &(n, p0, p1, churn, sum_p) = by_chain.get(name)?;
            Some(ChainSummary {
                chain: name,
                capabilities: n,
                p0_count: p0,
                p1_count: p1,
                total_churn: churn,
                avg_priority: sum_p / u32::try_from(n.max(1)).unwrap_or(1),
            })
        })
        .collect()
}

fn top_file_hotspots(file_churn: &HashMap<String, usize>, limit: usize) -> Vec<FileHotspot> {
    let mut top: Vec<FileHotspot> = file_churn
        .iter()
        .map(|(p, &c)| FileHotspot {
            path: p.clone(),
            commits: c,
        })
        .collect();
    top.sort_by(|a, b| b.commits.cmp(&a.commits).then_with(|| a.path.cmp(&b.path)));
    top.truncate(limit);
    top
}

pub(crate) fn cmd_priority(args: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse_with_switches(args, &["json"])?;
    for name in flags.names() {
        if !["days", "root", "registry"].contains(&name) {
            return Err(format!("unexpected flag --{name}\n{USAGE}"));
        }
    }
    let days = match flags.get("days") {
        Some(v) => v
            .parse::<u32>()
            .ok()
            .filter(|&d| (1..=MAX_DAYS).contains(&d))
            .ok_or_else(|| format!("--days must be 1..={MAX_DAYS}\n{USAGE}"))?,
        None => DEFAULT_DAYS,
    };
    let root = flags
        .get("root")
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let registry_path = flags.get("registry").map_or_else(
        || root.join("docs/feature-map/registry.json"),
        PathBuf::from,
    );
    let raw = std::fs::read_to_string(&registry_path)
        .map_err(|e| format!("read {}: {e}", registry_path.display()))?;
    let registry: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {}: {e}", registry_path.display()))?;
    let churn = git_file_churn(&root, days);
    let report = compute_priority(&registry, &churn, days);
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    println!(
        "Feature-Map Chain & Heat Priority ({}d window):",
        report.window_days
    );
    for ch in &report.chains {
        println!(
            "  {:<14} caps={:<2} P0={:<2} P1={:<2} churn={:<5} avg_score={}",
            ch.chain, ch.capabilities, ch.p0_count, ch.p1_count, ch.total_churn, ch.avg_priority
        );
    }
    println!("\nTop Capabilities (Priority = 55% Fatality + 30% Heat + 15% Blast):");
    for c in report.capabilities.iter().take(15) {
        println!(
            "  [{}] {:>3}  {:<13} heat={:>3} (churn={:>4}) fan={:>2}  {}",
            c.band,
            c.priority_score,
            c.chain.as_str(),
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
    use serde_json::json;

    #[test]
    fn priority_ranks_hot_main_chain_above_cold_support() {
        let reg = json!({
            "features": [
                {"id": "cap-mission-dispatch", "kind": "capability", "parent": "domain-missions-fleet",
                 "files": ["src/a.rs"], "verification": {"check": {"kind": "check", "name": "t"}}},
                {"id": "cap-web-show-view", "kind": "capability", "parent": "domain-dashboard-web",
                 "files": ["src/b.rs"], "relations": [{"kind": "depends_on", "target": "cap-mission-dispatch"}]}
            ]
        });
        let churn = HashMap::from([("src/a.rs".to_string(), 40), ("src/b.rs".to_string(), 2)]);
        let report = compute_priority(&reg, &churn, 30);
        assert_eq!(report.capabilities[0].id, "cap-mission-dispatch");
        assert_eq!(report.capabilities[0].band, "P0");
        assert_eq!(report.capabilities[1].id, "cap-web-show-view");
        assert!(report.capabilities[0].priority_score > report.capabilities[1].priority_score);
    }
}
