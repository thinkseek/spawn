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
        let mut set = named
            .iter()
            .filter_map(|(field, pred)| pred.map(|p| (field, p)));
        match (set.next(), set.next()) {
            (None, _) => Ok(None),
            (Some((_, pred)), None) => Ok(Some(pred)),
            (Some((first, _)), Some((second, _))) => Err(invariant_err(
                EPISODE_KIND,
                format!("`{first}` and `{second}` name two predecessors"),
            )),
        }
    }

    /// Read the episode's targeted objective and optional scenario.
    pub fn objective_target(&self) -> Result<Option<EpisodeObjective<'_>>, ControlRecordError> {
        match (self.objective, self.scenario.as_deref()) {
            (Some(index), scenario) => Ok(Some(EpisodeObjective { index, scenario })),
            (None, None) => Ok(None),
            (None, Some(_)) => Err(invariant_err(
                EPISODE_KIND,
                "`scenario` without `objective`",
            )),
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
            (None, None, 1..) => Err(invariant_err(
                EPISODE_KIND,
                "`reroutes` without a routed `preset_id`",
            )),
            (Some(current), Some(first), reroutes) => Ok(EpisodeRouting::Routed {
                current,
                first,
                reroutes,
            }),
            (Some(_), None, _) => Err(invariant_err(
                EPISODE_KIND,
                "`preset_id` without `first_preset_id`",
            )),
            (None, Some(_), _) => Err(invariant_err(
                EPISODE_KIND,
                "`first_preset_id` without `preset_id`",
            )),
        }
    }

    /// Read the episode's closed-set lifecycle state and terminal attribution.
    pub fn lifecycle(&self) -> Result<EpisodeLifecycle<'_>, ControlRecordError> {
        if self.outcome == EpisodeOutcome::InFlight {
            let Some(in_flight) = InFlightState::from_task_state(self.state) else {
                return Err(invariant_err(
                    EPISODE_KIND,
                    format!(
                        "in-flight outcome cannot carry terminal state `{}`",
                        self.state.as_str()
                    ),
                ));
            };
            if self.closed_seq.is_some() || self.closed_at_ms.is_some() {
                return Err(invariant_err(
                    EPISODE_KIND,
                    "in-flight episode cannot carry `closed_seq` or `closed_at_ms`",
                ));
            }
            if self.terminal_by.is_some() || self.terminal_reason.is_some() {
                return Err(invariant_err(
                    EPISODE_KIND,
                    "in-flight episode cannot carry `terminal_by` or `terminal_reason`",
                ));
            }
            return Ok(EpisodeLifecycle::InFlight(in_flight));
        }

        let closed_at = match (self.closed_seq, self.closed_at_ms) {
            (Some(seq), Some(at_ms)) => EpisodeClosedAt { seq, at_ms },
            (Some(_), None) => {
                return Err(invariant_err(
                    EPISODE_KIND,
                    "`closed_seq` without `closed_at_ms`",
                ));
            }
            (None, Some(_)) => {
                return Err(invariant_err(
                    EPISODE_KIND,
                    "`closed_at_ms` without `closed_seq`",
                ));
            }
            (None, None) => {
                return Err(invariant_err(
                    EPISODE_KIND,
                    format!(
                        "closed outcome `{:?}` requires `closed_seq` and `closed_at_ms`",
                        self.outcome
                    ),
                ));
            }
        };

        let closure = self.closure()?;
        Ok(EpisodeLifecycle::Closed { closed_at, closure })
    }

    fn closure(&self) -> Result<EpisodeClosure<'_>, ControlRecordError> {
        let by = self.terminal_by.as_deref();
        let reason = self.terminal_reason.as_deref();
        match (self.outcome, self.state) {
            (EpisodeOutcome::Landed, TaskState::Landed) => {
                if by.is_some() || reason.is_some() {
                    return Err(invariant_err(
                        EPISODE_KIND,
                        "`landed` episode cannot carry `terminal_by` or `terminal_reason`",
                    ));
                }
                Ok(EpisodeClosure::Landed)
            }
            (EpisodeOutcome::Accepted, TaskState::Accepted) => {
                if by.is_some() || reason.is_some() {
                    return Err(invariant_err(
                        EPISODE_KIND,
                        "`accepted` episode cannot carry `terminal_by` or `terminal_reason`",
                    ));
                }
                Ok(EpisodeClosure::Accepted)
            }
            (EpisodeOutcome::Rejected, TaskState::Cancelled) => {
                Ok(EpisodeClosure::Rejected { by, reason })
            }
            (EpisodeOutcome::Aborted, TaskState::Cancelled) => {
                if by.is_some() {
                    return Err(invariant_err(
                        EPISODE_KIND,
                        "`aborted` episode cannot carry `terminal_by`",
                    ));
                }
                Ok(EpisodeClosure::Aborted { reason })
            }
            (EpisodeOutcome::OverBudget, TaskState::Cancelled) => {
                if by.is_some() {
                    return Err(invariant_err(
                        EPISODE_KIND,
                        "`over_budget` episode cannot carry `terminal_by`",
                    ));
                }
                let Some(reason) = reason else {
                    return Err(invariant_err(
                        EPISODE_KIND,
                        "`over_budget` episode requires `terminal_reason`",
                    ));
                };
                Ok(EpisodeClosure::OverBudget { reason })
            }
            (EpisodeOutcome::Cancelled, TaskState::Cancelled) => {
                Ok(EpisodeClosure::Cancelled { by, reason })
            }
            _ => Err(invariant_err(
                EPISODE_KIND,
                format!(
                    "outcome `{:?}` disagrees with state `{}`",
                    self.outcome,
                    self.state.as_str()
                ),
            )),
        }
    }

    /// Read the episode's delivery state.
    pub fn delivery(&self) -> Result<EpisodeDelivery, ControlRecordError> {
        match (self.deliveries, self.last_command_id, self.delivered_at_ms) {
            (0, None, None) => Ok(EpisodeDelivery::Pending),
            (0, Some(command_id), None) => Ok(EpisodeDelivery::LegacyCommandOnly { command_id }),
            (0, _, Some(_)) => Err(invariant_err(
                EPISODE_KIND,
                "`delivered_at_ms` with zero `deliveries`",
            )),
            (1.., _, None) => Err(invariant_err(
                EPISODE_KIND,
                "`deliveries` without `delivered_at_ms`",
            )),
            // A delivery to a node names its job instead of a command.
            (count @ 1.., None, Some(_))
                if self.last_remote_job.is_none()
                    && (count > 1
                        || self
                            .stages
                            .iter()
                            .any(|s| s.kind == ControlRecordKind::TaskDelivered)) =>
            {
                Err(invariant_err(
                    EPISODE_KIND,
                    "`task.delivered` without `last_command_id` or `last_remote_job`",
                ))
            }
            (_, Some(_), _) if self.last_remote_job.is_some() => Err(invariant_err(
                EPISODE_KIND,
                "`last_command_id` and `last_remote_job` both set",
            )),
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
            (0, Some(_), _) => Err(invariant_err(
                EPISODE_KIND,
                "`last_report` with zero `reports`",
            )),
            (0, None, Some(_)) => Err(invariant_err(
                EPISODE_KIND,
                "`last_report_commit` without `last_report`",
            )),
            (count @ 1.., Some(text), commit) => Ok(EpisodeReport::Submitted {
                text,
                commit,
                count,
            }),
            (1.., None, _) => Err(invariant_err(
                EPISODE_KIND,
                "`reports` without `last_report`",
            )),
        }
    }

    /// Read the episode's gate verdict and artifact state.
    pub fn gate(&self) -> Result<EpisodeGate<'_>, ControlRecordError> {
        let base = self.base.as_deref();
        let candidate = self.candidate.as_deref();
        let metric = self.metric.as_deref();
        match (self.gate_verdicts.last(), self.last_gate_verdict) {
            (None, Some(_)) => Err(invariant_err(
                EPISODE_KIND,
                "`last_gate_verdict` without `gate_verdicts`",
            )),
            (Some(_), None) => Err(invariant_err(
                EPISODE_KIND,
                "`gate_verdicts` without `last_gate_verdict`",
            )),
            (Some(last), Some(verdict)) if last.verdict != verdict => Err(invariant_err(
                EPISODE_KIND,
                format!(
                    "`last_gate_verdict` (`{}`) disagrees with last gate checkpoint (`{}`)",
                    verdict.as_str(),
                    last.verdict.as_str()
                ),
            )),
            (Some(last), Some(_)) => Ok(EpisodeGate::Judged {
                last,
                base,
                candidate,
                metric,
                count: self.gate_verdicts.len(),
            }),
            (None, None) => {
                if base.is_none() && candidate.is_none() && metric.is_none() {
                    Ok(EpisodeGate::Ungated)
                } else {
                    Ok(EpisodeGate::LegacySnapshot {
                        base,
                        candidate,
                        metric,
                    })
                }
            }
        }
    }

    /// Validate and read all coupled optional groups of the episode as one
    /// closed-set [`TaskEpisodeView`].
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
