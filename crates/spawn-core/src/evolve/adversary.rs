//! Four-layer multi-adversarial verification & counterfactual diff primitives.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Per-case evaluation outcome (continuous score in `[0.0, 1.0]`, pass at `>= 1.0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseVerdict {
    /// Stable case identifier.
    pub id: String,
    /// Case score in `[0.0, 1.0]` (`1.0` = exact pass).
    pub score: f64,
    /// Concise diagnostic note when score < 1.0.
    #[serde(default)]
    pub detail: String,
}

impl CaseVerdict {
    /// Returns `true` when this case passed cleanly.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.score >= 1.0 - 1e-9
    }
}

/// Counterfactual delta comparing a candidate's per-case verdicts against its parent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseDiff {
    /// Cases that failed on parent and now pass on candidate.
    pub fixed: Vec<String>,
    /// Cases that passed on parent and now fail on candidate.
    pub regressed: Vec<String>,
    /// Cases failing on both parent and candidate.
    pub still_failing: Vec<String>,
}

/// Compute exact `fixed`, `regressed`, and `still_failing` sets between parent and candidate.
#[must_use]
pub fn diff_case_verdicts(parent: &[CaseVerdict], cand: &[CaseVerdict]) -> CaseDiff {
    let p_map: BTreeMap<&str, bool> = parent.iter().map(|v| (v.id.as_str(), v.passed())).collect();
    let mut diff = CaseDiff::default();
    for v in cand {
        match (
            p_map.get(v.id.as_str()).copied().unwrap_or(false),
            v.passed(),
        ) {
            (false, true) => diff.fixed.push(v.id.clone()),
            (true, false) => diff.regressed.push(v.id.clone()),
            (false, false) => diff.still_failing.push(v.id.clone()),
            (true, true) => {}
        }
    }
    diff
}

/// Render a bounded counterfactual summary for next-step reflection prompts.
#[must_use]
pub fn format_case_diff(diff: &CaseDiff, limit: usize) -> String {
    let join = |xs: &[String]| {
        if xs.is_empty() {
            return "none".into();
        }
        let take = xs.len().min(limit);
        let mut s = xs[..take].join(", ");
        if xs.len() > take {
            let _ = write!(s, " (+{})", xs.len() - take);
        }
        s
    };
    format!(
        "fixed({}): {}\nregressed({}): {}\nstill_failing({}): {}",
        diff.fixed.len(),
        join(&diff.fixed),
        diff.regressed.len(),
        join(&diff.regressed),
        diff.still_failing.len(),
        join(&diff.still_failing),
    )
}

/// One independent model family's blind label vote for anti-poisoning verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeVote {
    /// Model family identifier (e.g. `"deepseek"`, `"kimi"`).
    pub family: String,
    /// Normalized predicted label.
    pub label: String,
}

/// Admission verdict from the cross-family anti-poisoning consensus gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConsensusVerdict {
    /// Admitted: at least `min_families` distinct families unanimously agreed.
    Admitted {
        /// Consensus label.
        label: String,
        /// Distinct concurring model families.
        families: Vec<String>,
    },
    /// Rejected because too few distinct model families voted.
    RejectedInsufficientFamilies {
        /// Count of distinct non-empty family votes observed.
        count: usize,
    },
    /// Rejected because distinct model families disagreed on the blind label.
    RejectedDisagreement {
        /// Deduplicated per-family votes that failed consensus.
        votes: Vec<JudgeVote>,
    },
}

/// Enforce cross-family blind consensus: deduplicates same-family votes and demands 100% agreement.
#[must_use]
pub fn resolve_consensus(votes: &[JudgeVote], min_families: usize) -> ConsensusVerdict {
    let mut by_fam: BTreeMap<String, String> = BTreeMap::new();
    for v in votes {
        let (fam, lbl) = (
            v.family.trim().to_ascii_lowercase(),
            v.label.trim().to_ascii_lowercase(),
        );
        if !fam.is_empty() && !lbl.is_empty() {
            by_fam.entry(fam).or_insert(lbl);
        }
    }
    if by_fam.len() < min_families.max(1) {
        return ConsensusVerdict::RejectedInsufficientFamilies {
            count: by_fam.len(),
        };
    }
    let unique: BTreeSet<&str> = by_fam.values().map(String::as_str).collect();
    if unique.len() == 1 {
        let label = unique.into_iter().next().unwrap_or_default().to_string();
        ConsensusVerdict::Admitted {
            label,
            families: by_fam.into_keys().collect(),
        }
    } else {
        let votes = by_fam
            .into_iter()
            .map(|(family, label)| JudgeVote { family, label })
            .collect();
        ConsensusVerdict::RejectedDisagreement { votes }
    }
}

/// Canonical alphanumeric deduplication key for preventing vault duplicates and leakage.
#[must_use]
pub fn normalize_case_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// One meaning-preserving metamorphic invariance test pair (`base` vs `variant`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetamorphicCheck {
    /// Original case identifier.
    pub base_id: String,
    /// Perturbed variant identifier.
    pub variant_id: String,
    /// Candidate output on base input.
    pub base_out: String,
    /// Candidate output on perturbed input.
    pub variant_out: String,
}

/// Aggregate zero-label metamorphic stability summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetamorphicReport {
    /// Total metamorphic pairs checked.
    pub total_pairs: usize,
    /// Pairs whose output stayed invariant under meaning-preserving perturbation.
    pub invariant_pairs: usize,
    /// Invariance percentage in `[0.0, 100.0]`.
    pub stability_pct: f64,
    /// Variant identifiers where output flipped unexpectedly.
    pub flipped_ids: Vec<String>,
}

/// Score zero-label metamorphic invariance across semantic-preserving input perturbations.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn score_metamorphic_invariance(checks: &[MetamorphicCheck]) -> MetamorphicReport {
    let (mut invariant, mut flipped) = (0usize, Vec::new());
    for c in checks {
        if c.base_out.trim().eq_ignore_ascii_case(c.variant_out.trim()) {
            invariant += 1;
        } else {
            flipped.push(format!("{}!={}", c.base_id, c.variant_id));
        }
    }
    let stability_pct = if checks.is_empty() {
        100.0
    } else {
        (((invariant as f64) * 100.0 / (checks.len() as f64)) * 100.0).round() / 100.0
    };
    MetamorphicReport {
        total_pairs: checks.len(),
        invariant_pairs: invariant,
        stability_pct,
        flipped_ids: flipped,
    }
}

/// One deterministic structural fault mutant generated to attack a verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMutant {
    /// Stable mutant identifier (e.g. `"m01"`).
    pub id: String,
    /// 1-indexed source line mutated.
    pub line: usize,
    /// Mutation operator label (e.g. `">=" -> ">"`).
    pub rule: String,
    /// Full mutated source code.
    #[serde(skip_serializing)]
    pub code: String,
}

/// Verifier quality audit summary from mutation testing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationAuditReport {
    /// Total generated fault mutants evaluated.
    pub total_mutants: usize,
    /// Mutants caught by the verifier.
    pub killed: usize,
    /// Identifiers of mutants that survived undetected (verifier blind spots).
    pub survived: Vec<String>,
    /// Percentage of mutants killed in `[0.0, 100.0]`.
    pub kill_rate_pct: f64,
}

const MUTATION_OPS: &[(&str, &str)] = &[
    (">=", ">"),
    ("<=", "<"),
    ("==", "!="),
    ("!=", "=="),
    ("&&", "||"),
    ("||", "&&"),
    (" and ", " or "),
    (" or ", " and "),
    (" + 1", " - 1"),
    (" - 1", " + 1"),
];

/// Generate up to `max_mutants` evenly distributed structural fault mutants across `source`.
#[must_use]
pub fn generate_code_mutants(source: &str, max_mutants: usize) -> Vec<SourceMutant> {
    if max_mutants == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();
    let mut all = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty()
            || ["//", "#", "/*", "*", "const ", "import ", "use "]
                .iter()
                .any(|p| t.starts_with(p))
        {
            continue;
        }
        for &(from, to) in MUTATION_OPS {
            if let Some(pos) = line.find(from) {
                let mut m = lines.clone();
                let rep = format!("{}{to}{}", &line[..pos], &line[pos + from.len()..]);
                m[idx] = &rep;
                all.push((idx + 1, format!("{from}->{to}"), m.join("\n")));
                break;
            }
        }
    }
    let step = (all.len() / max_mutants).max(1);
    all.into_iter()
        .step_by(step)
        .take(max_mutants)
        .enumerate()
        .map(|(i, (line, rule, code))| SourceMutant {
            id: format!("m{:02}", i + 1),
            line,
            rule,
            code,
        })
        .collect()
}

/// Aggregate mutation-testing outcomes (`(mutant_id, killed)`) into a [`MutationAuditReport`].
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn summarize_mutation_audit(results: &[(String, bool)]) -> MutationAuditReport {
    let (mut killed, mut survived) = (0usize, Vec::new());
    for (id, ok) in results {
        if *ok {
            killed += 1;
        } else {
            survived.push(id.clone());
        }
    }
    let kill_rate_pct = if results.is_empty() {
        0.0
    } else {
        (((killed as f64) * 100.0 / (results.len() as f64)) * 100.0).round() / 100.0
    };
    MutationAuditReport {
        total_mutants: results.len(),
        killed,
        survived,
        kill_rate_pct,
    }
}

/// 1-bit statistical verdict from the sealed blind holdout gate (leaks zero case details).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum BootstrapVerdict {
    /// Promoted: 95% paired bootstrap CI lower bound is strictly positive.
    Promoted {},
    /// Rejected: insufficient samples or confidence interval crosses zero.
    Rejected {
        /// Aggregate non-leaking rejection reason.
        reason: String,
    },
}

/// Aggregate paired bootstrap holdout gate summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootstrapGateReport {
    /// Number of paired holdout samples evaluated.
    pub samples: usize,
    /// Observed mean `(candidate - baseline)` delta.
    pub mean_delta: f64,
    /// Lower bound of the 95% paired bootstrap confidence interval.
    pub ci_low: f64,
    /// Upper bound of the 95% paired bootstrap confidence interval.
    pub ci_high: f64,
    /// 1-bit promotion decision.
    pub verdict: BootstrapVerdict,
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic paired bootstrap test (`resamples` draws) over per-case `(baseline, candidate)` scores.
#[must_use]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn paired_bootstrap_gate(
    baseline: &[f64],
    candidate: &[f64],
    resamples: usize,
    seed: u64,
) -> BootstrapGateReport {
    let n = baseline.len().min(candidate.len());
    if n < 5 {
        return BootstrapGateReport {
            samples: n,
            mean_delta: 0.0,
            ci_low: 0.0,
            ci_high: 0.0,
            verdict: BootstrapVerdict::Rejected {
                reason: format!("insufficient_samples:{n}<5"),
            },
        };
    }
    let deltas: Vec<f64> = (0..n).map(|i| candidate[i] - baseline[i]).collect();
    let mean_delta = deltas.iter().sum::<f64>() / (n as f64);
    let rounds = resamples.max(200);
    let (mut rng, mut boot) = (seed ^ 0x517C_C1B7_2722_0A95, Vec::with_capacity(rounds));
    for _ in 0..rounds {
        let sum: f64 = (0..n)
            .map(|_| deltas[(splitmix64(&mut rng) as usize) % n])
            .sum();
        boot.push(sum / (n as f64));
    }
    boot.sort_by(f64::total_cmp);
    let lo_i = rounds * 25 / 1000;
    let hi_i = (rounds * 975).div_ceil(1000).min(rounds - 1);
    let r4 = |v: f64| (v * 10_000.0).round() / 10_000.0;
    let (mean_r, lo_r, hi_r) = (r4(mean_delta), r4(boot[lo_i]), r4(boot[hi_i]));
    let verdict = if lo_r > 0.0 {
        BootstrapVerdict::Promoted {}
    } else {
        BootstrapVerdict::Rejected {
            reason: format!("ci_crosses_zero:[{lo_r:.4},{hi_r:.4}]"),
        }
    };
    BootstrapGateReport {
        samples: n,
        mean_delta: mean_r,
        ci_low: lo_r,
        ci_high: hi_r,
        verdict,
    }
}
