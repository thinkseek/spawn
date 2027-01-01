//! Bounded structured experiment ledger (`hypothesis -> candidate -> verdict -> failure_reason`)
//! projected from replayed [`TaskEpisode`] history for injection into `ContextPack`.

use serde::{Deserialize, Serialize};

use super::episode::TaskEpisode;
use super::episode_parts::EpisodeOutcome;
use super::vocab::GateVerdict;

/// Schema identifier emitted on serialized `experiment-ledger.json` records.
pub const EXPERIMENT_LEDGER_SCHEMA: &str = "spawn.experiment-ledger.v1";

/// Maximum entries retained in a single projected ledger before byte-cap trimming.
pub const MAX_LEDGER_ENTRIES: usize = 8;

const MAX_HYPOTHESIS_CHARS: usize = 120;
const MAX_REASON_CHARS: usize = 140;
const MAX_METRIC_CHARS: usize = 80;

/// Closed outcome classification for a prior attempt in the experiment ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExperimentVerdict {
    /// Attempt landed or was accepted.
    Keep {},
    /// Attempt was rejected, aborted, cancelled, or failed quality/gate checks.
    Discard {
        /// Concise failure or discard reason for the coding agent.
        reason: String,
    },
    /// Attempt ended over budget or without a decisive code verdict.
    Inconclusive {
        /// Optional context for why the run did not settle conclusively.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// One structured historical trial projected from a closed [`TaskEpisode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentEntry {
    /// Originating task identifier.
    pub task_id: i64,
    /// Objective number when the task belonged to an objective backlog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<i32>,
    /// Concise first-line hypothesis/goal summary.
    pub hypothesis: String,
    /// Short candidate commit prefix, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    /// Latest gate verdict string, when the gate evaluated a candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_verdict: Option<GateVerdict>,
    /// Compact gate metric string, when emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    /// Number of quality rejections recorded on this attempt.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub quality_rejections: u32,
    /// Closed keep/discard/inconclusive verdict with structured failure reason.
    pub outcome: ExperimentVerdict,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Bounded structured replay ledger serialized as `experiment-ledger.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentLedger {
    /// Schema tag (`spawn.experiment-ledger.v1`).
    pub schema: String,
    /// Mission identifier whose episodes were projected.
    pub mission_id: i64,
    /// Optional objective focus used to prioritize same-objective prior attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_objective: Option<i32>,
    /// Most relevant prior attempts (same-objective failures first, then recent mission trials).
    pub entries: Vec<ExperimentEntry>,
}

fn compact_text(raw: &str, max_chars: usize) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut out: String = line.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn short_commit(sha: Option<&str>) -> Option<String> {
    let s = sha?.trim();
    if s.is_empty() {
        return None;
    }
    Some(s.chars().take(12).collect())
}

fn failure_reason(ep: &TaskEpisode) -> String {
    let raw = ep
        .gate_verdicts
        .iter()
        .rev()
        .find_map(|g| g.note.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| ep.review_note.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            ep.terminal_reason
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or(match ep.outcome {
            EpisodeOutcome::Rejected => "rejected",
            EpisodeOutcome::Aborted => "aborted",
            EpisodeOutcome::OverBudget => "over_budget",
            EpisodeOutcome::Cancelled => "cancelled",
            EpisodeOutcome::Landed => "landed",
            EpisodeOutcome::Accepted => "accepted",
            EpisodeOutcome::InFlight => "in_flight",
        });
    compact_text(raw, MAX_REASON_CHARS)
}

fn project_entry(ep: &TaskEpisode) -> ExperimentEntry {
    let outcome = match ep.outcome {
        EpisodeOutcome::Landed | EpisodeOutcome::Accepted => ExperimentVerdict::Keep {},
        EpisodeOutcome::OverBudget => ExperimentVerdict::Inconclusive {
            reason: Some(failure_reason(ep)),
        },
        EpisodeOutcome::Rejected | EpisodeOutcome::Aborted | EpisodeOutcome::Cancelled => {
            ExperimentVerdict::Discard {
                reason: failure_reason(ep),
            }
        }
        EpisodeOutcome::InFlight => ExperimentVerdict::Inconclusive { reason: None },
    };
    let candidate = short_commit(ep.candidate.as_deref().or(ep.last_report_commit.as_deref()));
    let metric = ep
        .metric
        .as_deref()
        .map(|m| compact_text(m, MAX_METRIC_CHARS))
        .filter(|m| !m.is_empty());
    ExperimentEntry {
        task_id: ep.task_id,
        objective: ep.objective,
        hypothesis: compact_text(&ep.brief, MAX_HYPOTHESIS_CHARS),
        candidate,
        gate_verdict: ep.last_gate_verdict,
        metric,
        quality_rejections: ep.quality_rejections,
        outcome,
    }
}

impl ExperimentLedger {
    /// Project a bounded `ExperimentLedger` for `mission_id` from replayed episodes,
    /// excluding `exclude_task_id` and in-flight tasks, and fitting strictly within `cap_bytes`.
    /// Returns `None` when no closed prior attempts fit or exist.
    #[must_use]
    pub fn from_episodes(
        mission_id: i64,
        focus_objective: Option<i32>,
        exclude_task_id: i64,
        episodes: &[TaskEpisode],
        cap_bytes: usize,
    ) -> Option<Self> {
        let mut ranked: Vec<(u8, i64, &TaskEpisode)> = episodes
            .iter()
            .filter(|ep| {
                ep.mission_id == mission_id
                    && ep.task_id != exclude_task_id
                    && ep.outcome != EpisodeOutcome::InFlight
            })
            .map(|ep| {
                let same_obj = focus_objective.is_some() && ep.objective == focus_objective;
                let is_fail = !matches!(
                    ep.outcome,
                    EpisodeOutcome::Landed | EpisodeOutcome::Accepted
                ) || ep.quality_rejections > 0;
                // Priority tier: 0 = same-objective failure, 1 = same-objective keep,
                // 2 = mission-wide failure/rework, 3 = recent mission keep.
                let tier = match (same_obj, is_fail) {
                    (true, true) => 0,
                    (true, false) => 1,
                    (false, true) => 2,
                    (false, false) => 3,
                };
                (tier, ep.updated_at_ms.max(ep.task_id), ep)
            })
            .collect();

        // Sort by priority tier ascending, then most recent first (deterministic tie-break by task_id).
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.task_id.cmp(&a.2.task_id))
        });

        let mut ledger = Self {
            schema: EXPERIMENT_LEDGER_SCHEMA.to_string(),
            mission_id,
            focus_objective,
            entries: Vec::new(),
        };

        for (_, _, ep) in ranked.into_iter().take(MAX_LEDGER_ENTRIES) {
            let entry = project_entry(ep);
            ledger.entries.push(entry);
            let encoded = serde_json::to_vec(&ledger).ok()?;
            if encoded.len() > cap_bytes {
                ledger.entries.pop();
                break;
            }
        }

        if ledger.entries.is_empty() {
            None
        } else {
            Some(ledger)
        }
    }

    /// Encode this ledger as canonical JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::RECORD_CAP;
    use serde_json::json;

    fn mk_ep(
        task_id: i64,
        mission_id: i64,
        objective: Option<i32>,
        outcome: &str,
        brief: &str,
        reason: Option<&str>,
    ) -> TaskEpisode {
        serde_json::from_value(json!({
            "task_id": task_id,
            "mission_id": mission_id,
            "kind": "ephemeral",
            "agent_id": "w1",
            "session_id": format!("s{task_id}"),
            "brief": brief,
            "objective": objective,
            "model": "default",
            "difficulty": "l2",
            "pinned": false,
            "state": if outcome == "landed" { "landed" } else { "cancelled" },
            "outcome": outcome,
            "rework": 0,
            "quality_rejections": i32::from(outcome == "rejected"),
            "reroutes": 0,
            "restarts": 0,
            "steals": 0,
            "deliveries": 1,
            "reports": 1,
            "candidate": "abcdef0123456789",
            "terminal_reason": reason,
            "review_sync_points": [],
            "gate_verdicts": [],
            "assigned_seq": task_id,
            "assigned_at_ms": task_id * 1000,
            "updated_at_ms": task_id * 2000,
            "stages": []
        }))
        .expect("episode fixture")
    }

    #[test]
    fn prioritizes_same_objective_failures_and_respects_record_cap() {
        let eps = vec![
            mk_ep(1, 7, Some(10), "landed", "Objective 10 landed", None),
            mk_ep(
                2,
                7,
                Some(12),
                "rejected",
                "Objective 12 attempt 1 failed gate",
                Some("clippy warning in parser.rs"),
            ),
            mk_ep(
                3,
                7,
                Some(99),
                "cancelled",
                "Objective 99 cancelled",
                Some("timeout on cargo test"),
            ),
            mk_ep(4, 7, Some(12), "in_flight", "Current task", None),
            mk_ep(5, 8, Some(12), "rejected", "Other mission", Some("ignore")),
        ];
        let ledger =
            ExperimentLedger::from_episodes(7, Some(12), 4, &eps, RECORD_CAP).expect("ledger");
        let ids: Vec<i64> = ledger.entries.iter().map(|e| e.task_id).collect();
        assert_eq!(ids, vec![2, 3, 1]);
        assert!(matches!(
            &ledger.entries[0].outcome,
            ExperimentVerdict::Discard { reason } if reason.contains("clippy warning")
        ));
        assert!(matches!(
            ledger.entries[2].outcome,
            ExperimentVerdict::Keep {}
        ));
        let bytes = ledger.to_json_bytes().unwrap();
        assert!(bytes.len() <= RECORD_CAP);
        // Round-trip serde verify (empty struct variants serialize cleanly with tag).
        let decoded: ExperimentLedger = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, ledger);
    }

    #[test]
    fn enforces_tight_byte_cap_gracefully() {
        let eps: Vec<_> = (1..=12)
            .map(|i| {
                mk_ep(
                    i,
                    1,
                    Some(5),
                    "aborted",
                    &format!("Attempt {i}: {}", "x".repeat(200)),
                    Some(&"reason ".repeat(40)),
                )
            })
            .collect();
        let ledger = ExperimentLedger::from_episodes(1, Some(5), 99, &eps, 600).expect("fits");
        let bytes = ledger.to_json_bytes().unwrap();
        assert!(bytes.len() <= 600);
        assert!(!ledger.entries.is_empty());
        assert!(ledger.entries.len() < 12);
        assert!(ExperimentLedger::from_episodes(1, Some(5), 99, &eps, 10).is_none());
    }
}
