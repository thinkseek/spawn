//! Closed stage-ladder ADTs for the offline L1 preflight, gate `Verdict`, and
//! A/B scorecard. Ranks are strictly increasing; speedups are basis points so
//! the 1.05x / 0.95x boundaries are exact integers.

use serde::{Deserialize, Serialize};

/// Closed, strictly ordered gate stage reached by a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
pub enum GateStage {
    /// Contract and feature-registry hygiene before any build.
    ContractHygiene {},
    /// Static audits (docs, code health, ratchets).
    StaticAudit {},
    /// Scoped compilation and clippy.
    Build {},
    /// Test-list / test-discovery checks.
    TestList {},
    /// Task scenario execution.
    TaskScenario {},
    /// Full regression suite.
    FullRegression {},
    /// Every stage passed.
    Accepted {},
}

impl GateStage {
    /// Strictly increasing ladder rank (10 .. 100).
    pub const fn rank(self) -> u8 {
        match self {
            Self::ContractHygiene {} => 10,
            Self::StaticAudit {} => 20,
            Self::Build {} => 30,
            Self::TestList {} => 40,
            Self::TaskScenario {} => 50,
            Self::FullRegression {} => 60,
            Self::Accepted {} => 100,
        }
    }

    /// Stable snake_case wire label used in worker prompts.
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::ContractHygiene {} => "contract_hygiene",
            Self::StaticAudit {} => "static_audit",
            Self::Build {} => "build",
            Self::TestList {} => "test_list",
            Self::TaskScenario {} => "task_scenario",
            Self::FullRegression {} => "full_regression",
            Self::Accepted {} => "accepted",
        }
    }
}

/// Direction of progress relative to a previous gate round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "delta", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProgressDelta {
    /// Later stage, or fewer failures at the same stage.
    Advanced {},
    /// Same stage and failure count.
    Stalled {},
    /// Earlier stage, or more failures at the same stage.
    Regressed {},
}

/// Position on the gate ladder plus the number of blocking checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateStageProgress {
    /// Furthest stage reached.
    pub reached: GateStage,
    /// Number of failing checks at `reached`.
    pub failed_checks: usize,
}

impl Default for GateStageProgress {
    fn default() -> Self {
        Self {
            reached: GateStage::ContractHygiene {},
            failed_checks: 0,
        }
    }
}

impl GateStageProgress {
    /// The fully accepted terminal position.
    pub const fn accepted() -> Self {
        Self {
            reached: GateStage::Accepted {},
            failed_checks: 0,
        }
    }

    /// Compare this round with `previous`: rank first, then failure count.
    pub const fn compare(self, previous: Self) -> ProgressDelta {
        let (rank, prev) = (self.reached.rank(), previous.reached.rank());
        if rank > prev {
            ProgressDelta::Advanced {}
        } else if rank < prev {
            ProgressDelta::Regressed {}
        } else if self.failed_checks < previous.failed_checks {
            ProgressDelta::Advanced {}
        } else if self.failed_checks > previous.failed_checks {
            ProgressDelta::Regressed {}
        } else {
            ProgressDelta::Stalled {}
        }
    }
}

impl ProgressDelta {
    /// Stable snake_case wire label used in worker prompts.
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Advanced {} => "advanced",
            Self::Stalled {} => "stalled",
            Self::Regressed {} => "regressed",
        }
    }
}

/// Paired-benchmark verdict with the speedup in basis points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbBenchVerdict {
    /// At/above 1.05x (>= 10_500 bps).
    Improved {
        /// Speedup in basis points (1.05x == 10_500).
        speedup_bps: u32,
    },
    /// Neutral 0.95x..1.05x band (9_500..10_500 bps).
    NeutralPlateau {
        /// Speedup in basis points.
        speedup_bps: u32,
    },
    /// Below 0.95x (< 9_500 bps).
    Regressed {
        /// Speedup in basis points.
        speedup_bps: u32,
    },
}

impl AbBenchVerdict {
    /// Classify a base/candidate median pair; `None` for non-finite/<=0 inputs.
    pub fn classify(base_ms: f64, cand_ms: f64) -> Option<Self> {
        if !base_ms.is_finite() || !cand_ms.is_finite() || base_ms <= 0.0 || cand_ms <= 0.0 {
            return None;
        }
        let bps = (base_ms / cand_ms * 10_000.0).round();
        // Positive finite timings; clamp before the lossy float->u32 cast.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let speedup_bps = bps.min(f64::from(u32::MAX)) as u32;
        Some(if speedup_bps >= 10_500 {
            Self::Improved { speedup_bps }
        } else if speedup_bps >= 9_500 {
            Self::NeutralPlateau { speedup_bps }
        } else {
            Self::Regressed { speedup_bps }
        })
    }
}

/// Why a change is bound to a paired or meta A/B policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbReason {
    /// Touches the verification/gate/health surface itself.
    MetaVerificationSurface {},
    /// Recurring metric objective rather than a one-shot fix.
    RecurringMetricObjective {},
    /// Performance, latency or tuning claim.
    PerformanceOrTuningClaim {},
    /// Policy, routing, scheduling or hot-path refactor.
    PolicyOrHotPathRefactor {},
    /// An explicit CLI override (`--ab-policy`) emitted by spawn-gate v0.3.0.
    ManualOverride {},
}

/// Closed 3-class verification boundary; see [`classify_ab_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbPolicy {
    /// Feature, reproducer-backed fix, or cleanup: deterministic checks only.
    DirectVerify {},
    /// Needs paired Base A vs Candidate B evidence.
    PairedAbRequired {
        /// The signal mandating paired evidence.
        reason: AbReason,
    },
    /// Verification-surface edit: frozen calibration + Meta-A/B, PR-only.
    MetaAbLocked {
        /// Always [`AbReason::MetaVerificationSurface`].
        reason: AbReason,
    },
}

/// Lowercased summary carries a performance/tuning/benchmark claim.
fn is_performance_summary(lower: &str) -> bool {
    ["perf", "tune", "bench"]
        .iter()
        .any(|p| lower.starts_with(p))
        || [
            "perf(",
            "benchmark",
            "speedup",
            "latency",
            "throughput",
            "ab test",
            "a/b",
        ]
        .iter()
        .any(|k| lower.contains(k))
}

/// Classify a worker objective using only its own shape and summary.
///
/// File-path policy lives solely in `gate.toml` `[ab_policy]` and is evaluated
/// by native `spawn-gate`; this objective-side classifier deliberately takes no
/// paths so the two sides can never drift. Precedence: recurring metric
/// objective > performance claim (unless an explicit `fix(`/`docs(` scope
/// opts out) > [`AbPolicy::DirectVerify`].
pub fn classify_objective_policy(is_recurring: bool, summary: &str) -> AbPolicy {
    if is_recurring {
        return AbPolicy::PairedAbRequired {
            reason: AbReason::RecurringMetricObjective {},
        };
    }
    let lower = summary.to_lowercase();
    let exempt = lower.starts_with("fix(") || lower.starts_with("docs(");
    if !exempt && is_performance_summary(&lower) {
        return AbPolicy::PairedAbRequired {
            reason: AbReason::PerformanceOrTuningClaim {},
        };
    }
    AbPolicy::DirectVerify {}
}

/// Amdahl theoretical end-to-end speedup `1 / ((1 - w) + w / s)`.
///
/// Returns `None` for non-finite/non-positive inputs or a weight outside
/// `0.0..=1.0`. This is the single spawn-side formula; `spawn-gate` carries the
/// same canonical math in its own crate.
#[must_use]
pub fn amdahl_e2e_speedup(weight: f64, speedup: f64) -> Option<f64> {
    if !weight.is_finite()
        || !(0.0..=1.0).contains(&weight)
        || !speedup.is_finite()
        || speedup <= 0.0
    {
        return None;
    }
    Some(1.0 / ((1.0 - weight) + weight / speedup))
}

/// Round an aggregate ratio to four decimals for stable wire/JSON output.
fn round4(value: f64) -> Option<f64> {
    let rounded = (value * 10_000.0).round() / 10_000.0;
    rounded.is_finite().then_some(rounded)
}

/// One closed cumulative A/B gain observation folded from an accepted gate
/// event's `ab_benchmarks` array. The shape is the compact wire projection of
/// a native `spawn-gate` paired-benchmark result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbGainRecord {
    /// Benchmark stage id (e.g. `code_health_ab`).
    pub stage_id: String,
    /// Base A median wall time in milliseconds.
    pub base_median_ms: f64,
    /// Candidate B median wall time in milliseconds.
    pub cand_median_ms: f64,
    /// Measured base/candidate median speedup (`1.0 == neutral`).
    pub speedup: f64,
    /// Amdahl fraction of end-to-end runtime this stage represents.
    pub e2e_weight: f64,
    /// Amdahl theoretical E2E speedup at [`Self::e2e_weight`].
    pub amdahl_e2e_speedup: f64,
    /// Classified verdict with the integer basis-point speedup.
    pub verdict: AbBenchVerdict,
    /// Bare anchor ref used for Base A under E2E reconciliation, if any.
    pub anchor_ref: Option<String>,
}

/// Cumulative fold of [`AbGainRecord`]s inside a scorecard scope + window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbGainsSummary {
    /// Number of folded records.
    pub samples: usize,
    /// Records classified `improved`.
    pub improved: usize,
    /// Records classified `neutral_plateau`.
    pub neutral_plateau: usize,
    /// Records classified `regressed`.
    pub regressed: usize,
    /// Product of per-record Amdahl E2E speedups (canonical chain metric).
    pub chained_amdahl_e2e_speedup: Option<f64>,
    /// Amdahl E2E speedup of the most recent anchor-reconciled record.
    pub latest_anchor_e2e_speedup: Option<f64>,
    /// Realized-to-projected conversion (`measured speedup / Amdahl E2E`) for
    /// the latest anchor record; the cumulative descendant of the Python
    /// ledger `eta = actual / theory` reconciliation ratio.
    pub eta_conversion: Option<f64>,
}

/// Fold a slice of gain records into counts, the chained Amdahl projection and
/// the latest-anchor ETA conversion. An empty slice yields an all-zero compact
/// summary with `None` aggregates.
#[must_use]
pub fn summarize_ab_gains(records: &[AbGainRecord]) -> AbGainsSummary {
    let mut improved = 0usize;
    let mut neutral_plateau = 0usize;
    let mut regressed = 0usize;
    let mut chain = Some(1.0f64);
    let mut chain_present = false;
    let mut latest_anchor: Option<&AbGainRecord> = None;

    for record in records {
        match record.verdict {
            AbBenchVerdict::Improved { .. } => improved += 1,
            AbBenchVerdict::NeutralPlateau { .. } => neutral_plateau += 1,
            AbBenchVerdict::Regressed { .. } => regressed += 1,
        }
        if record.amdahl_e2e_speedup.is_finite() && record.amdahl_e2e_speedup > 0.0 {
            chain = chain.and_then(|current| {
                let next = current * record.amdahl_e2e_speedup;
                next.is_finite().then_some(next)
            });
            chain_present = true;
        }
        if record.anchor_ref.is_some() {
            latest_anchor = Some(record);
        }
    }

    let chained = if chain_present {
        chain.and_then(round4)
    } else {
        None
    };
    let latest_anchor_e2e_speedup = latest_anchor
        .filter(|r| r.amdahl_e2e_speedup.is_finite() && r.amdahl_e2e_speedup > 0.0)
        .and_then(|r| round4(r.amdahl_e2e_speedup));
    let eta_conversion = latest_anchor
        .filter(|r| {
            r.speedup.is_finite()
                && r.speedup > 0.0
                && r.amdahl_e2e_speedup.is_finite()
                && r.amdahl_e2e_speedup > 0.0
        })
        .and_then(|r| round4(r.speedup / r.amdahl_e2e_speedup));

    AbGainsSummary {
        samples: records.len(),
        improved,
        neutral_plateau,
        regressed,
        chained_amdahl_e2e_speedup: chained,
        latest_anchor_e2e_speedup,
        eta_conversion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn deny_bogus<T: Serialize + DeserializeOwned>(value: T) {
        let mut v = serde_json::to_value(value).unwrap();
        v.as_object_mut().unwrap().insert("bogus".into(), json!(1));
        assert!(serde_json::from_value::<T>(v).is_err());
    }

    #[test]
    fn stages_roundtrip_snake_ranks_and_deny_unknown() {
        let cases = [
            (GateStage::ContractHygiene {}, "contract_hygiene", 10),
            (GateStage::StaticAudit {}, "static_audit", 20),
            (GateStage::Build {}, "build", 30),
            (GateStage::TestList {}, "test_list", 40),
            (GateStage::TaskScenario {}, "task_scenario", 50),
            (GateStage::FullRegression {}, "full_regression", 60),
            (GateStage::Accepted {}, "accepted", 100),
        ];
        let mut prev = 0;
        for (stage, wire, rank) in cases {
            assert_eq!(
                serde_json::to_value(stage).unwrap(),
                json!({ "stage": wire })
            );
            assert_eq!(
                serde_json::from_value::<GateStage>(json!({ "stage": wire })).unwrap(),
                stage
            );
            assert_eq!(stage.rank(), rank);
            assert!(rank > prev);
            prev = rank;
            deny_bogus(stage);
        }
        let accepted = GateStageProgress::accepted();
        assert_eq!(
            serde_json::to_value(accepted).unwrap(),
            json!({ "reached": { "stage": "accepted" }, "failed_checks": 0 })
        );
        assert_eq!(
            serde_json::from_value::<GateStageProgress>(
                json!({ "reached": { "stage": "accepted" }, "failed_checks": 0 })
            )
            .unwrap(),
            accepted
        );
        deny_bogus(accepted);
    }

    #[test]
    fn deltas_and_verdicts_deny_unknown() {
        for d in [
            ProgressDelta::Advanced {},
            ProgressDelta::Stalled {},
            ProgressDelta::Regressed {},
        ] {
            deny_bogus(d);
        }
        for v in [
            AbBenchVerdict::Improved { speedup_bps: 10500 },
            AbBenchVerdict::NeutralPlateau { speedup_bps: 10000 },
            AbBenchVerdict::Regressed { speedup_bps: 9400 },
        ] {
            deny_bogus(v);
        }
    }

    #[test]
    fn compare_covers_every_cell() {
        let p = |stage: GateStage, n: usize| GateStageProgress {
            reached: stage,
            failed_checks: n,
        };
        let (ch, build, acc) = (
            GateStage::ContractHygiene {},
            GateStage::Build {},
            GateStage::Accepted {},
        );
        for (this, prev, want) in [
            (p(ch, 2), p(ch, 1), ProgressDelta::Regressed {}),
            (p(ch, 1), p(ch, 2), ProgressDelta::Advanced {}),
            (p(ch, 1), p(ch, 1), ProgressDelta::Stalled {}),
            (p(build, 9), p(ch, 0), ProgressDelta::Advanced {}),
            (p(ch, 0), p(build, 0), ProgressDelta::Regressed {}),
            (p(acc, 0), p(build, 3), ProgressDelta::Advanced {}),
            (p(build, 3), p(acc, 0), ProgressDelta::Regressed {}),
            (p(acc, 0), p(acc, 0), ProgressDelta::Stalled {}),
        ] {
            assert_eq!(this.compare(prev), want);
        }
    }

    #[test]
    fn classify_boundaries_and_invalid() {
        use AbBenchVerdict::{Improved, NeutralPlateau, Regressed};
        assert_eq!(
            AbBenchVerdict::classify(105.0, 100.0),
            Some(Improved { speedup_bps: 10500 })
        );
        assert_eq!(
            AbBenchVerdict::classify(100.0, 100.0),
            Some(NeutralPlateau { speedup_bps: 10000 })
        );
        assert_eq!(
            AbBenchVerdict::classify(95.0, 100.0),
            Some(NeutralPlateau { speedup_bps: 9500 })
        );
        assert_eq!(
            AbBenchVerdict::classify(94.0, 100.0),
            Some(Regressed { speedup_bps: 9400 })
        );
        for (base, cand) in [
            (f64::NAN, 1.0),
            (1.0, f64::INFINITY),
            (0.0, 1.0),
            (1.0, 0.0),
            (-1.0, 1.0),
            (1.0, -2.0),
        ] {
            assert_eq!(AbBenchVerdict::classify(base, cand), None);
        }
    }

    #[test]
    fn ab_policy_serde_and_deny() {
        use AbPolicy::*;
        use AbReason::*;
        for (r, w) in [
            (MetaVerificationSurface {}, "meta_verification_surface"),
            (RecurringMetricObjective {}, "recurring_metric_objective"),
            (PerformanceOrTuningClaim {}, "performance_or_tuning_claim"),
            (PolicyOrHotPathRefactor {}, "policy_or_hot_path_refactor"),
            (ManualOverride {}, "manual_override"),
        ] {
            let v = json!({"reason": w});
            assert_eq!(serde_json::to_value(r).unwrap(), v);
            assert_eq!(serde_json::from_value::<AbReason>(v).unwrap(), r);
            deny_bogus(r);
        }
        let cases = [
            (DirectVerify {}, json!({"policy":"direct_verify"})),
            (
                PairedAbRequired {
                    reason: PerformanceOrTuningClaim {},
                },
                json!({"policy":"paired_ab_required","reason":{"reason":"performance_or_tuning_claim"}}),
            ),
            (
                MetaAbLocked {
                    reason: MetaVerificationSurface {},
                },
                json!({"policy":"meta_ab_locked","reason":{"reason":"meta_verification_surface"}}),
            ),
        ];
        for (p, w) in cases {
            assert_eq!(serde_json::to_value(p).unwrap(), w);
            assert_eq!(serde_json::from_value::<AbPolicy>(w).unwrap(), p);
            deny_bogus(p);
        }
    }

    #[test]
    fn classify_objective_policy_is_objective_only() {
        use AbPolicy::*;
        use AbReason::*;
        let perf = PairedAbRequired {
            reason: PerformanceOrTuningClaim {},
        };
        // Recurring objective always pairs.
        assert_eq!(
            classify_objective_policy(true, "anything"),
            PairedAbRequired {
                reason: RecurringMetricObjective {}
            }
        );
        // Perf claims; fix(/docs( scopes exempt.
        for s in ["perf:x", "tune", "bench", "latency", "speedup", "a/b"] {
            assert_eq!(classify_objective_policy(false, s), perf);
        }
        assert_eq!(
            classify_objective_policy(false, "fix(perf):x"),
            DirectVerify {}
        );
        assert_eq!(
            classify_objective_policy(false, "docs(perf):x"),
            DirectVerify {}
        );
        // Plain feature/cleanup objectives are direct, independent of paths.
        assert_eq!(classify_objective_policy(false, "feat:w"), DirectVerify {});
        assert_eq!(
            classify_objective_policy(false, "rework hot path"),
            DirectVerify {}
        );
    }

    fn record(
        stage: &str,
        speedup: f64,
        weight: f64,
        verdict: AbBenchVerdict,
        anchor: Option<&str>,
    ) -> AbGainRecord {
        let amdahl = amdahl_e2e_speedup(weight, speedup).expect("valid");
        AbGainRecord {
            stage_id: stage.to_string(),
            base_median_ms: 100.0,
            cand_median_ms: 100.0 / speedup,
            speedup,
            e2e_weight: weight,
            amdahl_e2e_speedup: amdahl,
            verdict,
            anchor_ref: anchor.map(str::to_string),
        }
    }

    #[test]
    fn summarize_empty_gains_is_zeroed_and_null_aggregates() {
        let s = summarize_ab_gains(&[]);
        assert_eq!(
            s,
            AbGainsSummary {
                samples: 0,
                improved: 0,
                neutral_plateau: 0,
                regressed: 0,
                chained_amdahl_e2e_speedup: None,
                latest_anchor_e2e_speedup: None,
                eta_conversion: None,
            }
        );
        let json = serde_json::to_value(s).unwrap();
        assert_eq!(
            json,
            json!({
                "samples": 0,
                "improved": 0,
                "neutral_plateau": 0,
                "regressed": 0,
                "chained_amdahl_e2e_speedup": null,
                "latest_anchor_e2e_speedup": null,
                "eta_conversion": null,
            })
        );
    }

    #[test]
    fn summarize_gains_counts_chains_amdahl_and_eta() {
        // Two anchored stages mirroring the cumulative static-audit chain:
        // health w=0.88 s=2.916 and feature-coverage w=0.12 s=38.02.
        let health = record(
            "code_health_ab",
            2.916,
            0.88,
            AbBenchVerdict::Improved { speedup_bps: 29160 },
            Some("c521df74"),
        );
        let coverage = record(
            "feature_coverage",
            38.02,
            0.12,
            AbBenchVerdict::Improved {
                speedup_bps: 380_200,
            },
            Some("c521df74"),
        );
        let neutral = record(
            "other",
            1.0,
            0.5,
            AbBenchVerdict::NeutralPlateau { speedup_bps: 10000 },
            None,
        );
        let summary = summarize_ab_gains(&[health.clone(), coverage.clone(), neutral]);
        assert_eq!(summary.samples, 3);
        assert_eq!(summary.improved, 2);
        assert_eq!(summary.neutral_plateau, 1);
        assert_eq!(summary.regressed, 0);

        let h = amdahl_e2e_speedup(0.88, 2.916).unwrap();
        let c = amdahl_e2e_speedup(0.12, 38.02).unwrap();
        let expected_chain = round4(h * c).unwrap();
        assert_eq!(summary.chained_amdahl_e2e_speedup, Some(expected_chain));
        // Latest anchored record is coverage.
        assert_eq!(summary.latest_anchor_e2e_speedup, Some(round4(c).unwrap()));
        assert_eq!(
            summary.eta_conversion,
            Some(round4(coverage.speedup / coverage.amdahl_e2e_speedup).unwrap())
        );
        // Wire shape uses the closed tagged verdict and the exact JSON keys.
        let v = serde_json::to_value(&health).unwrap();
        assert_eq!(
            v["verdict"],
            json!({"verdict":"improved","speedup_bps":29160})
        );
        assert_eq!(v["anchor_ref"], json!("c521df74"));
        assert!(serde_json::from_value::<AbGainRecord>(v).is_ok());
    }

    #[test]
    fn gain_record_rejects_unknown_wire_fields() {
        let mut v = serde_json::to_value(record(
            "s",
            1.5,
            0.5,
            AbBenchVerdict::Improved { speedup_bps: 15000 },
            None,
        ))
        .unwrap();
        v.as_object_mut().unwrap().insert("bogus".into(), json!(1));
        assert!(serde_json::from_value::<AbGainRecord>(v).is_err());
    }

    #[test]
    fn summarize_gains_guards_nonfinite_chain_overflow() {
        let rec = |amdahl: f64| AbGainRecord {
            stage_id: "s".to_string(),
            base_median_ms: 100.0,
            cand_median_ms: 100.0,
            speedup: 1.0,
            e2e_weight: 0.5,
            amdahl_e2e_speedup: amdahl,
            verdict: AbBenchVerdict::NeutralPlateau {
                speedup_bps: 10_000,
            },
            anchor_ref: None,
        };
        assert_eq!(
            summarize_ab_gains(&[rec(1e305)]).chained_amdahl_e2e_speedup,
            None
        );
        assert_eq!(
            summarize_ab_gains(&[rec(1e200), rec(1e200)]).chained_amdahl_e2e_speedup,
            None
        );
    }
}
