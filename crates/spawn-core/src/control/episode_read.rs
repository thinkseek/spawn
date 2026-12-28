//! Reading a [`TaskEpisode`](super::TaskEpisode) through its closed views.

use crate::mission::TaskState;

use super::episode::{TaskEpisode, TaskEpisodeView};
use super::episode_parts::{
    EPISODE_KIND, EpisodeObjective, EpisodeOutcome, EpisodePredecessor, EpisodeRouting,
    InFlightState,
};
use super::episode_views::{
    EpisodeClosedAt, EpisodeClosure, EpisodeDelivery, EpisodeGate, EpisodeLifecycle, EpisodeReport,
};
use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;

fn ep_err(msg: impl Into<String>) -> ControlRecordError {
    invariant_err(EPISODE_KIND, msg)
}

impl TaskEpisode {
    /// Alias for [`Self::rework`] matching SQL `mission_tasks.revisions`.
    #[must_use]
    pub const fn revisions(&self) -> u32 {
        self.rework
    }

    /// Read the episode's mutually exclusive predecessor lineage.
    pub fn predecessor(&self) -> Result<Option<EpisodePredecessor>, ControlRecordError> {
        let named = [
            (
                "reissue_of",
                self.reissue_of.map(|of| EpisodePredecessor::Reissue { of }),
            ),
            (
                "reassign_of",
                self.reassign_of
                    .map(|of| EpisodePredecessor::Reassign { of }),
            ),
            (
                "continues",
                self.continues
                    .map(|of| EpisodePredecessor::Continuation { of }),
            ),
        ];
        let mut set = named.iter().filter_map(|(f, p)| p.map(|p| (f, p)));
        match (set.next(), set.next()) {
            (None, _) => Ok(None),
            (Some((_, pred)), None) => Ok(Some(pred)),
            (Some((first, _)), Some((second, _))) => Err(ep_err(format!(
                "`{first}` and `{second}` name two predecessors"
            ))),
        }
    }

    /// Read the episode's targeted objective and optional scenario.
    pub fn objective_target(&self) -> Result<Option<EpisodeObjective<'_>>, ControlRecordError> {
        match (self.objective, self.scenario.as_deref()) {
            (Some(index), scenario) => Ok(Some(EpisodeObjective { index, scenario })),
            (None, None) => Ok(None),
            (None, Some(_)) => Err(ep_err("`scenario` without `objective`")),
        }
    }

    /// Read the episode's grading preset routing attribution.
    pub fn routing(&self) -> Result<EpisodeRouting<'_>, ControlRecordError> {
        match (
            self.preset_id.as_deref(),
            self.first_preset_id.as_deref(),
            self.reroutes,
        ) {
            (None, None, 0) => Ok(EpisodeRouting::Unrouted),
            (None, None, 1..) => Err(ep_err("`reroutes` without a routed `preset_id`")),
            (Some(current), Some(first), reroutes) => Ok(EpisodeRouting::Routed {
                current,
                first,
                reroutes,
            }),
            (Some(_), None, _) => Err(ep_err("`preset_id` without `first_preset_id`")),
            (None, Some(_), _) => Err(ep_err("`first_preset_id` without `preset_id`")),
        }
    }

    /// Read the episode's closed-set lifecycle state and terminal attribution.
    pub fn lifecycle(&self) -> Result<EpisodeLifecycle<'_>, ControlRecordError> {
        if self.outcome == EpisodeOutcome::InFlight {
            let Some(in_flight) = InFlightState::from_task_state(self.state) else {
                return Err(ep_err(format!(
                    "in-flight outcome cannot carry terminal state `{}`",
                    self.state.as_str()
                )));
            };
            if self.closed_seq.is_some() || self.closed_at_ms.is_some() {
                return Err(ep_err(
                    "in-flight episode cannot carry `closed_seq` or `closed_at_ms`",
                ));
            }
            if self.terminal_by.is_some() || self.terminal_reason.is_some() {
                return Err(ep_err(
                    "in-flight episode cannot carry `terminal_by` or `terminal_reason`",
                ));
            }
            return Ok(EpisodeLifecycle::InFlight(in_flight));
        }

        let closed_at = match (self.closed_seq, self.closed_at_ms) {
            (Some(seq), Some(at_ms)) => EpisodeClosedAt { seq, at_ms },
            (Some(_), None) => return Err(ep_err("`closed_seq` without `closed_at_ms`")),
            (None, Some(_)) => return Err(ep_err("`closed_at_ms` without `closed_seq`")),
            (None, None) => {
                return Err(ep_err(format!(
                    "closed outcome `{:?}` requires `closed_seq` and `closed_at_ms`",
                    self.outcome
                )));
            }
        };
        Ok(EpisodeLifecycle::Closed {
            closed_at,
            closure: self.closure()?,
        })
    }

    fn closure(&self) -> Result<EpisodeClosure<'_>, ControlRecordError> {
        let by = self.terminal_by.as_deref();
        let reason = self.terminal_reason.as_deref();
        match (self.outcome, self.state) {
            (EpisodeOutcome::Landed, TaskState::Landed) if by.is_none() && reason.is_none() => {
                Ok(EpisodeClosure::Landed)
            }
            (EpisodeOutcome::Landed, TaskState::Landed) => Err(ep_err(
                "`landed` episode cannot carry `terminal_by` or `terminal_reason`",
            )),
            (EpisodeOutcome::Accepted, TaskState::Accepted) if by.is_none() && reason.is_none() => {
                Ok(EpisodeClosure::Accepted)
            }
            (EpisodeOutcome::Accepted, TaskState::Accepted) => Err(ep_err(
                "`accepted` episode cannot carry `terminal_by` or `terminal_reason`",
            )),
            (EpisodeOutcome::Rejected, TaskState::Cancelled) => {
                Ok(EpisodeClosure::Rejected { by, reason })
            }
            (EpisodeOutcome::Aborted, TaskState::Cancelled) if by.is_none() => {
                Ok(EpisodeClosure::Aborted { reason })
            }
            (EpisodeOutcome::Aborted, TaskState::Cancelled) => {
                Err(ep_err("`aborted` episode cannot carry `terminal_by`"))
            }
            (EpisodeOutcome::OverBudget, TaskState::Cancelled) if by.is_some() => {
                Err(ep_err("`over_budget` episode cannot carry `terminal_by`"))
            }
            (EpisodeOutcome::OverBudget, TaskState::Cancelled) => reason
                .map(|reason| EpisodeClosure::OverBudget { reason })
                .ok_or_else(|| ep_err("`over_budget` episode requires `terminal_reason`")),
            (EpisodeOutcome::Cancelled, TaskState::Cancelled) => {
                Ok(EpisodeClosure::Cancelled { by, reason })
            }
            _ => Err(ep_err(format!(
                "outcome `{:?}` disagrees with state `{}`",
                self.outcome,
                self.state.as_str()
            ))),
        }
    }

    /// First delivery timestamp in Unix epoch milliseconds, falling back to
    /// the earliest `TaskDelivered` stage or `delivered_at_ms` (e.g. legacy rows
    /// or checkpoints serialized before `first_delivered_at_ms` existed).
    #[must_use]
    pub fn first_delivered_at_ms(&self) -> Option<i64> {
        self.first_delivered_at_ms
            .or_else(|| {
                self.stages
                    .iter()
                    .find(|s| s.kind == ControlRecordKind::TaskDelivered)
                    .map(|s| s.at_ms)
            })
            .or(self.delivered_at_ms)
    }

    /// Read the episode's delivery state.
    pub fn delivery(&self) -> Result<EpisodeDelivery, ControlRecordError> {
        match (self.deliveries, self.last_command_id, self.delivered_at_ms) {
            (0, None, None) => Ok(EpisodeDelivery::Pending),
            (0, Some(command_id), None) => Ok(EpisodeDelivery::LegacyCommandOnly { command_id }),
            (0, _, Some(_)) => Err(ep_err("`delivered_at_ms` with zero `deliveries`")),
            (1.., _, None) => Err(ep_err("`deliveries` without `delivered_at_ms`")),
            (count @ 1.., None, Some(_))
                if self.last_remote_job.is_none()
                    && (count > 1
                        || self
                            .stages
                            .iter()
                            .any(|s| s.kind == ControlRecordKind::TaskDelivered)) =>
            {
                Err(ep_err(
                    "`task.delivered` without `last_command_id` or `last_remote_job`",
                ))
            }
            (_, Some(_), _) if self.last_remote_job.is_some() => {
                Err(ep_err("`last_command_id` and `last_remote_job` both set"))
            }
            (count @ 1.., command_id, Some(at_ms)) => Ok(EpisodeDelivery::Delivered {
                command_id,
                at_ms,
                count,
            }),
        }
    }

    /// Read the episode's completion report submission state.
    pub fn report(&self) -> Result<EpisodeReport<'_>, ControlRecordError> {
        match (
            self.reports,
            self.last_report.as_deref(),
            self.last_report_commit.as_deref(),
        ) {
            (0, None, None) => Ok(EpisodeReport::None),
            (0, Some(_), _) => Err(ep_err("`last_report` with zero `reports`")),
            (0, None, Some(_)) => Err(ep_err("`last_report_commit` without `last_report`")),
            (count @ 1.., Some(text), commit) => Ok(EpisodeReport::Submitted {
                text,
                commit,
                count,
            }),
            (1.., None, _) => Err(ep_err("`reports` without `last_report`")),
        }
    }

    /// Read the episode's gate verdict and artifact state.
    pub fn gate(&self) -> Result<EpisodeGate<'_>, ControlRecordError> {
        let base = self.base.as_deref();
        let candidate = self.candidate.as_deref();
        let metric = self.metric.as_deref();
        match (self.gate_verdicts.last(), self.last_gate_verdict) {
            (None, Some(_)) => Err(ep_err("`last_gate_verdict` without `gate_verdicts`")),
            (Some(_), None) => Err(ep_err("`gate_verdicts` without `last_gate_verdict`")),
            (Some(last), Some(verdict)) if last.verdict != verdict => Err(ep_err(format!(
                "`last_gate_verdict` (`{}`) disagrees with last gate checkpoint (`{}`)",
                verdict.as_str(),
                last.verdict.as_str()
            ))),
            (Some(last), Some(_)) => Ok(EpisodeGate::Judged {
                last,
                base,
                candidate,
                metric,
                count: self.gate_verdicts.len(),
            }),
            (None, None) if base.is_none() && candidate.is_none() && metric.is_none() => {
                Ok(EpisodeGate::Ungated)
            }
            (None, None) => Ok(EpisodeGate::LegacySnapshot {
                base,
                candidate,
                metric,
            }),
        }
    }

    /// Validate and read all coupled optional groups of the episode as one view.
    pub fn view(&self) -> Result<TaskEpisodeView<'_>, ControlRecordError> {
        Ok(TaskEpisodeView {
            predecessor: self.predecessor()?,
            objective: self.objective_target()?,
            routing: self.routing()?,
            lifecycle: self.lifecycle()?,
            delivery: self.delivery()?,
            report: self.report()?,
            gate: self.gate()?,
        })
    }
}
