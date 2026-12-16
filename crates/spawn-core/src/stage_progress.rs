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
}
