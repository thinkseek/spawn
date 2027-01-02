//! Language-agnostic heuristic-learning & evolutionary compilation primitives.
//!
//! Shared pure-Rust building blocks for `spawn evolve`: multi-dimensional [`ParetoArchive`],
//! multi-island 2D MAP-Elites [`IslandTopology`], strict Weng dual-conservation
//! [`check_compress_gate`], lexical 4-gram Jaccard novelty rejection, [`Ucb1Bandit`]
//! multi-model routing, 4-layer multi-adversarial verification primitives, and
//! `spawn.experiment-ledger.v1` projection.

pub mod adversary;
pub mod islands;

pub use adversary::*;
pub use islands::*;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::control::{ExperimentEntry, ExperimentVerdict};

/// Schema identifier emitted on serialized `spawn evolve` reports.
pub const EVOLVE_REPORT_SCHEMA: &str = "spawn.evolve-report.v1";

/// Evolutionary operator that produced a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvolveOperator {
    /// Initial baseline implementation.
    Seed {},
    /// Counterexample-guided single-parent mutation.
    ReflectMutate {},
    /// Multi-elite synthesis combining high-primary and high-tail/simplicity parents.
    Crossover {},
    /// Weng Compress-History pass folding patches into a smaller, cleaner abstraction.
    CompressHistory {},
}

/// Static complexity and lexical novelty metrics for a candidate source file.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceMetrics {
    /// Non-empty, non-comment lines of code.
    pub loc: usize,
    /// Approximate control-flow branch count.
    pub branches: usize,
    /// Conciseness score in `[0.0, 100.0]`.
    pub simplicity: f64,
    /// Lexical 4-gram shingles used for language-agnostic novelty deduplication.
    pub shingles: BTreeSet<String>,
}

/// Compute language-agnostic LOC, branch proxy, simplicity score, and 4-gram shingles.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn analyze_source(source: &str) -> SourceMetrics {
    let (mut loc, mut toks, mut cur) = (0usize, Vec::new(), String::new());
    for t in source
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !["//", "#", "/*", "*"].iter().any(|p| t.starts_with(p)))
    {
        loc += 1;
        for ch in t.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                cur.push(ch.to_ascii_lowercase());
            } else {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
                if !ch.is_whitespace() {
                    toks.push(ch.to_string());
                }
            }
        }
        if !cur.is_empty() {
            toks.push(std::mem::take(&mut cur));
        }
    }
    let kw = [
        "if", "for", "while", "match", "loop", "switch", "case", "elif", "catch",
    ];
    let branches = toks.iter().filter(|t| kw.contains(&t.as_str())).count();
    let pen = (loc.saturating_sub(35) as f64) * 0.45 + (branches.saturating_sub(10) as f64) * 1.1;
    let simplicity = ((100.0 - pen).clamp(0.0, 100.0) * 100.0).round() / 100.0;
    let shingles = if toks.len() >= 4 {
        toks.windows(4).map(|w| w.join("|")).collect()
    } else if !toks.is_empty() {
        [toks.join("|")].into_iter().collect()
    } else {
        BTreeSet::new()
    };
    SourceMetrics {
        loc,
        branches,
        simplicity,
        shingles,
    }
}

/// Jaccard similarity between two shingle sets in `[0.0, 1.0]`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn jaccard_similarity(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        (inter as f64) / (union as f64)
    }
}

/// One evaluated candidate held in the evolutionary archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvolveCandidate {
    /// Monotonic candidate identifier (`0` = baseline seed).
    pub cid: u32,
    /// Operator that produced this candidate.
    pub operator: EvolveOperator,
    /// Model identifier (or `"baseline"` for seed).
    pub model: String,
    /// Parent candidate identifiers.
    pub parent_ids: Vec<u32>,
    /// Candidate source code.
    #[serde(skip_serializing)]
    pub code: String,
    /// Non-empty, non-comment lines of code.
    pub loc: usize,
    /// Conciseness score in `[0.0, 100.0]`.
    pub simplicity: f64,
    /// Primary objective score (higher is better).
    pub primary: f64,
    /// Worst-case tail score across scenarios (higher is better).
    pub tail: f64,
    /// Minimal diagnostic counterexample trace for next-step reflection.
    #[serde(skip_serializing)]
    pub diag_summary: String,
    /// Concise causal hypothesis emitted by the mutator.
    pub hypothesis: String,
    /// Lexical 4-gram shingles for novelty rejection.
    #[serde(skip)]
    pub shingles: BTreeSet<String>,
}

impl EvolveCandidate {
    /// Returns `true` when `self` Pareto-dominates `other` across `(primary, tail, simplicity)`.
    #[must_use]
    pub fn dominates(&self, o: &Self) -> bool {
        (self.primary >= o.primary && self.tail >= o.tail && self.simplicity >= o.simplicity)
            && (self.primary > o.primary || self.tail > o.tail || self.simplicity > o.simplicity)
    }
}

/// Strict Weng Compress-History gate: compression may never increase LOC or reduce simplicity.
pub fn check_compress_gate(
    parent: &EvolveCandidate,
    cand_loc: usize,
    cand_simplicity: f64,
) -> Result<(), String> {
    if cand_loc > parent.loc {
        return Err(format!(
            "compress_bloat: loc {cand_loc} > parent {}",
            parent.loc
        ));
    }
    if cand_simplicity + 1e-6 < parent.simplicity {
        return Err(format!(
            "compress_complexity: simplicity {cand_simplicity:.1} < parent {:.1}",
            parent.simplicity
        ));
    }
    Ok(())
}

/// Outcome of attempting to insert a candidate into [`ParetoArchive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveInsert {
    /// Added to the non-dominated frontier.
    Added {},
    /// Rejected because an existing elite dominates it.
    Dominated {
        /// Identifier of the dominating elite.
        by_cid: u32,
    },
}

/// Multi-dimensional Pareto / MAP-Elites archive with novelty shingle tracking.
#[derive(Debug, Clone)]
pub struct ParetoArchive {
    elites: Vec<EvolveCandidate>,
    seen_shingles: Vec<BTreeSet<String>>,
    max_size: usize,
}

impl ParetoArchive {
    /// Construct an empty archive bounded to `max_size` elites (minimum 3).
    #[must_use]
    pub fn new(max_size: usize) -> Self {
        Self {
            elites: Vec::new(),
            seen_shingles: Vec::new(),
            max_size: max_size.max(3),
        }
    }

    /// Current Pareto frontier elites.
    #[must_use]
    pub fn elites(&self) -> &[EvolveCandidate] {
        &self.elites
    }

    /// Returns `true` when `shingles` meets or exceeds `threshold` Jaccard overlap with any prior candidate.
    #[must_use]
    pub fn is_duplicate(&self, shingles: &BTreeSet<String>, threshold: f64) -> bool {
        self.seen_shingles
            .iter()
            .any(|p| jaccard_similarity(shingles, p) >= threshold)
    }

    /// Insert a candidate, pruning dominated elites while preserving primary, tail, and simplicity niches.
    pub fn insert(&mut self, cand: EvolveCandidate) -> ArchiveInsert {
        self.seen_shingles.push(cand.shingles.clone());
        if let Some(dom) = self.elites.iter().find(|e| e.dominates(&cand)) {
            return ArchiveInsert::Dominated { by_cid: dom.cid };
        }
        self.elites.retain(|e| !cand.dominates(e));
        self.elites.push(cand);
        if self.elites.len() > self.max_size {
            self.prune();
        }
        ArchiveInsert::Added {}
    }

    fn prune(&mut self) {
        let top = self
            .elites
            .iter()
            .map(|c| c.primary)
            .fold(f64::NEG_INFINITY, f64::max);
        let simple = self
            .elites
            .iter()
            .filter(|c| c.primary >= top * 0.95)
            .max_by(|a, b| a.simplicity.total_cmp(&b.simplicity));
        let keep: BTreeSet<u32> = [self.best_primary(), self.best_tail(), simple]
            .into_iter()
            .flatten()
            .map(|c| c.cid)
            .collect();
        let (mut kept, mut rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.elites)
            .into_iter()
            .partition(|c| keep.contains(&c.cid));
        rest.sort_by(|a, b| {
            let s = |c: &EvolveCandidate| c.primary + 0.5 * c.tail + 0.1 * c.simplicity;
            s(b).total_cmp(&s(a))
        });
        kept.extend(
            rest.into_iter()
                .take(self.max_size.saturating_sub(kept.len())),
        );
        self.elites = kept;
    }

    /// Elite with highest `(primary, tail, simplicity)`.
    #[must_use]
    pub fn best_primary(&self) -> Option<&EvolveCandidate> {
        self.elites.iter().max_by(|a, b| {
            a.primary
                .total_cmp(&b.primary)
                .then_with(|| a.tail.total_cmp(&b.tail))
                .then_with(|| a.simplicity.total_cmp(&b.simplicity))
        })
    }

    /// Elite with highest `(tail, primary, simplicity)`.
    #[must_use]
    pub fn best_tail(&self) -> Option<&EvolveCandidate> {
        self.elites.iter().max_by(|a, b| {
            a.tail
                .total_cmp(&b.tail)
                .then_with(|| a.primary.total_cmp(&b.primary))
                .then_with(|| a.simplicity.total_cmp(&b.simplicity))
        })
    }
}

/// Per-model bandit summary statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BanditArmStats {
    /// Total times this model was selected.
    pub pulls: u32,
    /// Mean observed reward.
    pub avg_reward: f64,
}

/// UCB1 multi-model ensemble selector.
#[derive(Debug, Clone)]
pub struct Ucb1Bandit {
    arms: Vec<(String, u32, f64)>,
}

impl Ucb1Bandit {
    /// Create a bandit over a non-empty list of model names.
    #[must_use]
    pub fn new(models: Vec<String>) -> Self {
        Self {
            arms: models.into_iter().map(|m| (m, 0, 0.0)).collect(),
        }
    }

    /// Select the next model using UCB1 (unpulled arms are tried first in order).
    #[must_use]
    pub fn select(&self) -> Option<&str> {
        if let Some((m, _, _)) = self.arms.iter().find(|a| a.1 == 0) {
            return Some(m.as_str());
        }
        let ln_total = f64::from(self.arms.iter().map(|a| a.1).sum::<u32>().saturating_add(1)).ln();
        self.arms
            .iter()
            .max_by(|a, b| {
                let ucb = |x: &(String, u32, f64)| {
                    let p = f64::from(x.1.max(1));
                    x.2 / p + 0.8 * (ln_total / p).sqrt()
                };
                ucb(a).total_cmp(&ucb(b))
            })
            .map(|a| a.0.as_str())
    }

    /// Record an observed reward for `model`.
    pub fn update(&mut self, model: &str, reward: f64) {
        if let Some(arm) = self.arms.iter_mut().find(|a| a.0 == model) {
            arm.1 += 1;
            arm.2 += reward;
        } else {
            self.arms.push((model.to_string(), 1, reward));
        }
    }

    /// Snapshot per-model arm statistics.
    #[must_use]
    pub fn stats(&self) -> BTreeMap<String, BanditArmStats> {
        self.arms
            .iter()
            .map(|(m, pulls, r)| {
                let avg = if *pulls == 0 {
                    0.0
                } else {
                    ((*r / f64::from(*pulls)) * 1000.0).round() / 1000.0
                };
                (
                    m.clone(),
                    BanditArmStats {
                        pulls: *pulls,
                        avg_reward: avg,
                    },
                )
            })
            .collect()
    }
}

/// Build a `spawn.experiment-ledger.v1` [`ExperimentEntry`] for an evolutionary step.
#[must_use]
pub fn evolve_ledger_entry(
    step: u32,
    hypothesis: String,
    metric: Option<String>,
    outcome: ExperimentVerdict,
) -> ExperimentEntry {
    ExperimentEntry {
        task_id: i64::from(step),
        objective: None,
        hypothesis,
        candidate: Some(format!("c{step}")),
        gate_verdict: None,
        metric,
        quality_rejections: u32::from(matches!(outcome, ExperimentVerdict::Discard { .. })),
        outcome,
    }
}

/// Format recent `spawn.experiment-ledger.v1` entries as a compact reflection prompt snippet.
#[must_use]
pub fn format_experiment_ledger(entries: &[ExperimentEntry], limit: usize) -> String {
    if entries.is_empty() {
        return "(empty — first evolution step)".into();
    }
    entries[entries.len().saturating_sub(limit)..]
        .iter()
        .map(|e| {
            let tag = match &e.outcome {
                ExperimentVerdict::Keep {} => "keep".into(),
                ExperimentVerdict::Discard { reason } => format!("discard:{reason}"),
                ExperimentVerdict::Inconclusive { reason } => {
                    format!("inconclusive:{}", reason.as_deref().unwrap_or("-"))
                }
            };
            let id = e
                .candidate
                .as_deref()
                .map_or_else(|| format!("t{}", e.task_id), str::to_string);
            format!(
                "- {id} [{tag}] metric={} :: {}",
                e.metric.as_deref().unwrap_or("-"),
                e.hypothesis
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract the largest fenced code block from an LLM reply (falling back to trimmed raw text).
#[must_use]
pub fn extract_fenced_code(raw: &str) -> String {
    let (mut blocks, mut inside, mut buf) = (Vec::new(), false, String::new());
    for line in raw.lines() {
        if line.trim().starts_with("```") {
            if inside {
                blocks.push(std::mem::take(&mut buf).trim().to_string());
            }
            inside = !inside;
        } else if inside {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if inside && !buf.trim().is_empty() {
        blocks.push(buf.trim().to_string());
    }
    blocks
        .into_iter()
        .filter(|b| !b.is_empty())
        .max_by_key(String::len)
        .unwrap_or_else(|| raw.trim().to_string())
}

/// Extract a concise 1-line `Hypothesis:` summary from an LLM reply.
#[must_use]
pub fn extract_hypothesis(raw: &str) -> String {
    for t in raw.lines().map(str::trim) {
        if let Some(r) = t
            .strip_prefix("Hypothesis:")
            .or_else(|| t.strip_prefix("hypothesis:"))
        {
            return r.trim().chars().take(180).collect();
        }
    }
    raw.split("```")
        .next()
        .and_then(|h| h.lines().map(str::trim).find(|l| !l.is_empty()))
        .map_or_else(|| "code mutation".into(), |s| s.chars().take(180).collect())
}
