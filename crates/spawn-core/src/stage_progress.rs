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

/// Verification/gate/health/preflight paths that lock Meta-A/B.
const META_SURFACE_PATHS: &[&str] = &[
    "scripts/ab-pr-gate.py",
    "scripts/check-code-health.py",
    "scripts/meta-ab-eval.py",
    "evals/ab-gate-calibration",
    "crates/spawn-cli/src/coord_cli/preflight.rs",
    "crates/spawn-cli/src/gate",
    "crates/spawn-core/src/stage_progress.rs",
];

/// Policy/routing/scheduling/hot-path modules requiring paired evidence.
const POLICY_HOTPATH_PATHS: &[&str] = &[
    "crates/spawn-cli/src/dispatch",
    "crates/spawn-cli/src/grading",
    "crates/spawn-core/src/grading",
    "crates/spawn-core/src/coord/fission.rs",
    "crates/spawn-core/src/feature_coverage.rs",
    "crates/spawn-cli/src/supervise",
];

/// True when `path` is `needle`, inside `needle/`, or the `needle.rs` file.
fn path_touches(path: &str, needle: &str) -> bool {
    path == needle
        || path.starts_with(&format!("{needle}/"))
        || path.starts_with(&format!("{needle}.rs"))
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

/// Classify with strict precedence: meta surface > recurring > perf > policy > direct.
/// Explicit `fix(`/`docs(` scopes opt out of the claim/policy branches.
pub fn classify_ab_policy(is_recurring: bool, summary: &str, changed_paths: &[&str]) -> AbPolicy {
    if changed_paths
        .iter()
        .any(|p| META_SURFACE_PATHS.iter().any(|n| path_touches(p, n)))
    {
        return AbPolicy::MetaAbLocked {
            reason: AbReason::MetaVerificationSurface {},
        };
    }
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
    if !exempt
        && changed_paths
            .iter()
            .any(|p| POLICY_HOTPATH_PATHS.iter().any(|n| path_touches(p, n)))
    {
        return AbPolicy::PairedAbRequired {
            reason: AbReason::PolicyOrHotPathRefactor {},
        };
    }
    AbPolicy::DirectVerify {}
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
    fn classify_ab_policy_all_branches() {
        use AbPolicy::*;
        use AbReason::*;
        let meta = MetaAbLocked {
            reason: MetaVerificationSurface {},
        };
        let perf = PairedAbRequired {
            reason: PerformanceOrTuningClaim {},
        };
        let hot = PairedAbRequired {
            reason: PolicyOrHotPathRefactor {},
        };
        // 1. meta surface wins even over fix(; exact file + dir prefix + eval dir.
        for p in [
            "scripts/ab-pr-gate.py",
            "crates/spawn-cli/src/gate/x.rs",
            "evals/ab-gate-calibration/c.json",
        ] {
            assert_eq!(classify_ab_policy(false, "fix(x)", &[p]), meta);
        }
        // 2. recurring objective.
        assert_eq!(
            classify_ab_policy(true, "x", &[]),
            PairedAbRequired {
                reason: RecurringMetricObjective {}
            }
        );
        // 3. perf claims; fix(/docs( scopes exempt.
        for s in ["perf:x", "tune", "bench", "latency", "speedup", "a/b"] {
            assert_eq!(classify_ab_policy(false, s, &[]), perf);
        }
        assert_eq!(
            classify_ab_policy(false, "fix(perf):x", &[]),
            DirectVerify {}
        );
        assert_eq!(
            classify_ab_policy(false, "docs(perf):x", &[]),
            DirectVerify {}
        );
        // 4. hot-path modules; fix( overrides to direct.
        for p in [
            "crates/spawn-cli/src/dispatch.rs",
            "crates/spawn-core/src/coord/fission.rs",
        ] {
            assert_eq!(classify_ab_policy(false, "rework", &[p]), hot);
            assert_eq!(
                classify_ab_policy(false, "fix(dispatch):x", &[p]),
                DirectVerify {}
            );
        }
        // 5. otherwise direct.
        assert_eq!(
            classify_ab_policy(false, "feat:w", &["crates/x.rs"]),
            DirectVerify {}
        );
    }
}
