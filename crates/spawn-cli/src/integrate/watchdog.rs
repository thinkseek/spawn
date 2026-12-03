//! Zero-stuck / Idle-is-Healthy watchdog invariants.
//!
//! An empty controller is healthy, not stuck. Consequently the idle guard is
//! evaluated *before* progress, lease or recovery bookkeeping: a snapshot
//! with no runnable and no active work is [`WatchdogVerdict::HealthyIdle`],
//! even if stale rows or old attempt counters are still present.
//!
//! Actual stalled leases and tasks are acted on in a fixed order (leases by
//! id, then tasks by numeric id), with a per-item recovery cap. Only an item
//! that has used its final allowed recovery becomes a dead-letter alert.

use std::fmt;

/// Default number of automatic recovery attempts for one stalled item.
pub(crate) const DEFAULT_RECOVERY_LIMIT: u32 = 3;

/// One expired lease that may be recoverable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StalledLease {
    /// Stable lease identifier, used for deterministic ordering.
    pub lease_id: String,
    /// Automatic recovery attempts already performed.
    pub attempts: u32,
}

impl StalledLease {
    /// Create a stalled-lease observation.
    pub(crate) fn new(lease_id: impl Into<String>, attempts: u32) -> Self {
        Self {
            lease_id: lease_id.into(),
            attempts,
        }
    }
}

/// One task whose execution has stalled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StalledTask {
    /// The task id.
    pub task_id: i64,
    /// Automatic recovery attempts already performed.
    pub attempts: u32,
}

impl StalledTask {
    /// Create a stalled-task observation.
    pub(crate) fn new(task_id: i64, attempts: u32) -> Self {
        Self { task_id, attempts }
    }
}

/// The controller state one watchdog pass evaluates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchdogSnapshot {
    /// Tasks waiting to be dispatched.
    pub runnable: usize,
    /// Tasks currently assigned, running or otherwise active (including a
    /// task that is also reported in [`Self::stalled_tasks`]).
    pub active: usize,
    /// Whether observed work made progress during the latest interval.
    pub recent_progress: bool,
    /// Leases past their expiry/heartbeat bound.
    pub stalled_leases: Vec<StalledLease>,
    /// Tasks whose execution has exceeded the stall threshold.
    pub stalled_tasks: Vec<StalledTask>,
    /// Maximum automatic recovery attempts for each stalled item.
    pub recovery_limit: u32,
}

impl WatchdogSnapshot {
    /// A snapshot with only the runnable/active counts set.
    pub(crate) fn new(runnable: usize, active: usize) -> Self {
        Self {
            runnable,
            active,
            ..Self::default()
        }
    }

    /// The canonical empty snapshot: no work and no stale stall observations.
    #[allow(dead_code)] // Explicit Phase 3A construction site for an idle tick.
    pub(crate) fn idle() -> Self {
        Self::default()
    }

    /// Record recent progress.
    pub(crate) fn with_progress(mut self, recent_progress: bool) -> Self {
        self.recent_progress = recent_progress;
        self
    }

    /// Set the per-item recovery cap.
    pub(crate) fn with_recovery_limit(mut self, limit: u32) -> Self {
        self.recovery_limit = limit;
        self
    }

    /// Add one stalled lease.
    pub(crate) fn with_stalled_lease(mut self, lease: StalledLease) -> Self {
        self.stalled_leases.push(lease);
        self
    }

    /// Add one stalled task.
    pub(crate) fn with_stalled_task(mut self, task: StalledTask) -> Self {
        self.stalled_tasks.push(task);
        self
    }

    /// Whether there is no runnable and no active work. This predicate alone
    /// controls the idle-is-healthy short circuit.
    pub(crate) fn is_zero_work(&self) -> bool {
        self.runnable == 0 && self.active == 0
    }

    /// Evaluate this snapshot.
    pub(crate) fn verdict(&self) -> WatchdogVerdict {
        evaluate(self)
    }
}

impl Default for WatchdogSnapshot {
    fn default() -> Self {
        Self {
            runnable: 0,
            active: 0,
            recent_progress: false,
            stalled_leases: Vec::new(),
            stalled_tasks: Vec::new(),
            recovery_limit: DEFAULT_RECOVERY_LIMIT,
        }
    }
}

/// The bounded next action for a recoverable stall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// Reclaim/requeue an expired lease before restarting its work.
    ReclaimLease {
        /// The lease to reclaim.
        lease_id: String,
        /// The 1-based attempt this action performs.
        attempt: u32,
    },
    /// Restart a stalled task's delivered execution.
    RestartTask {
        /// The task to restart.
        task_id: i64,
        /// The 1-based attempt this action performs.
        attempt: u32,
    },
}

impl fmt::Display for RecoveryAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReclaimLease { lease_id, attempt } => {
                write!(formatter, "reclaim lease {lease_id} (attempt {attempt})")
            }
            Self::RestartTask { task_id, attempt } => {
                write!(formatter, "restart task {task_id} (attempt {attempt})")
            }
        }
    }
}

/// The watchdog's closed set of outcomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogVerdict {
    /// No runnable or active work exists; no stuck alert or recovery is due.
    HealthyIdle,
    /// Work exists and no stalled item requires recovery. Recent progress is
    /// recorded for observability, but absence of a stall report inside the
    /// grace period is not itself a stuck condition.
    ActiveProgress,
    /// One stalled item still has recovery attempts left.
    RecoverableStall {
        /// The deterministic next recovery action.
        action: RecoveryAction,
    },
    /// A stalled item exhausted its bounded automatic recovery.
    DeadLetterAlert {
        /// Human-readable dead-letter reason, including the bounded counts.
        reason: String,
    },
}

impl WatchdogVerdict {
    /// Whether this verdict must clear rather than fire a stuck alert.
    pub(crate) fn is_healthy_or_progressing(&self) -> bool {
        matches!(self, Self::HealthyIdle | Self::ActiveProgress)
    }

    /// Whether this is the dead-letter escalation state.
    pub(crate) fn is_dead_letter(&self) -> bool {
        matches!(self, Self::DeadLetterAlert { .. })
    }
}

/// Evaluate a watchdog snapshot with idle precedence and deterministic stall
/// ordering. This free function is the pure seam used by alerts and Phase 3A.
pub(crate) fn evaluate(snapshot: &WatchdogSnapshot) -> WatchdogVerdict {
    // Issue: zero-stuck. Do this before inspecting progress, stale leases or
    // attempts so none of them can turn an empty controller into an alert.
    if snapshot.is_zero_work() {
        return WatchdogVerdict::HealthyIdle;
    }

    let mut leases = snapshot.stalled_leases.iter().collect::<Vec<_>>();
    leases.sort_by(|left, right| left.lease_id.cmp(&right.lease_id));
    if let Some(lease) = leases
        .iter()
        .copied()
        .find(|lease| lease.attempts < snapshot.recovery_limit)
    {
        return recover_lease(lease, snapshot.recovery_limit);
    }

    let mut tasks = snapshot.stalled_tasks.iter().collect::<Vec<_>>();
    tasks.sort_by_key(|task| task.task_id);
    if let Some(task) = tasks
        .iter()
        .copied()
        .find(|task| task.attempts < snapshot.recovery_limit)
    {
        return recover_task(task, snapshot.recovery_limit);
    }

    if let Some(lease) = leases.first() {
        return recover_lease(lease, snapshot.recovery_limit);
    }

    if let Some(task) = tasks.first() {
        return recover_task(task, snapshot.recovery_limit);
    }

    WatchdogVerdict::ActiveProgress
}

fn recover_lease(lease: &StalledLease, limit: u32) -> WatchdogVerdict {
    if lease.attempts >= limit {
        return WatchdogVerdict::DeadLetterAlert {
            reason: format!(
                "stalled lease {} exhausted {limit} recovery attempt(s)",
                lease.lease_id
            ),
        };
    }
    WatchdogVerdict::RecoverableStall {
        action: RecoveryAction::ReclaimLease {
            lease_id: lease.lease_id.clone(),
            attempt: lease.attempts.saturating_add(1),
        },
    }
}

fn recover_task(task: &StalledTask, limit: u32) -> WatchdogVerdict {
    if task.attempts >= limit {
        return WatchdogVerdict::DeadLetterAlert {
            reason: format!(
                "stalled task {} exhausted {limit} recovery attempt(s)",
                task.task_id
            ),
        };
    }
    WatchdogVerdict::RecoverableStall {
        action: RecoveryAction::RestartTask {
            task_id: task.task_id,
            attempt: task.attempts.saturating_add(1),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_work_is_healthy_idle_even_with_stale_stall_bookkeeping() {
        let snapshot = WatchdogSnapshot::default()
            .with_progress(false)
            .with_recovery_limit(0)
            .with_stalled_lease(StalledLease::new("stale-lease", 99))
            .with_stalled_task(StalledTask::new(42, 99));
        assert_eq!(snapshot.verdict(), WatchdogVerdict::HealthyIdle);
        assert!(!snapshot.verdict().is_dead_letter());

        // One count alone is enough to mean there is work; only both zero
        // enters the idle short circuit.
        assert_eq!(
            WatchdogSnapshot::new(1, 0).verdict(),
            WatchdogVerdict::ActiveProgress
        );
        assert_ne!(
            WatchdogSnapshot::new(0, 1).verdict(),
            WatchdogVerdict::HealthyIdle
        );
    }

    #[test]
    fn active_work_without_a_stall_report_is_progress() {
        let verdict = WatchdogSnapshot::new(0, 2).with_progress(true).verdict();
        assert_eq!(verdict, WatchdogVerdict::ActiveProgress);
        assert!(verdict.is_healthy_or_progressing());
    }

    #[test]
    fn leases_are_reclaimed_in_stable_id_order_with_bounded_attempts() {
        let snapshot = WatchdogSnapshot::new(0, 1)
            .with_stalled_lease(StalledLease::new("lease-b", 0))
            .with_stalled_lease(StalledLease::new("lease-a", 1));
        assert_eq!(
            snapshot.verdict(),
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::ReclaimLease {
                    lease_id: "lease-a".to_string(),
                    attempt: 2,
                }
            }
        );

        let final_attempt = snapshot.with_recovery_limit(2).verdict();
        assert_eq!(
            final_attempt,
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::ReclaimLease {
                    lease_id: "lease-a".to_string(),
                    attempt: 2,
                }
            }
        );
    }

    #[test]
    fn tasks_are_restarted_in_task_id_order_and_lease_comes_first() {
        let snapshot = WatchdogSnapshot::new(2, 1)
            .with_stalled_task(StalledTask::new(10, 0))
            .with_stalled_task(StalledTask::new(3, 0));
        assert_eq!(
            snapshot.verdict(),
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::RestartTask {
                    task_id: 3,
                    attempt: 1,
                }
            }
        );

        let with_lease = snapshot.with_stalled_lease(StalledLease::new("l", 0));
        assert!(matches!(
            with_lease.verdict(),
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::ReclaimLease { .. }
            }
        ));
    }

    #[test]
    fn exhausted_recovery_becomes_dead_letter_with_a_reason() {
        let lease = WatchdogSnapshot::new(0, 1)
            .with_recovery_limit(2)
            .with_stalled_lease(StalledLease::new("lease-x", 2))
            .verdict();
        match lease {
            WatchdogVerdict::DeadLetterAlert { reason } => {
                assert!(reason.contains("lease-x"), "{reason}");
                assert!(reason.contains("2 recovery"), "{reason}");
            }
            other => panic!("expected lease dead letter, got {other:?}"),
        }

        let task = WatchdogSnapshot::new(1, 1)
            .with_recovery_limit(0)
            .with_stalled_task(StalledTask::new(77, 0))
            .verdict();
        match task {
            WatchdogVerdict::DeadLetterAlert { reason } => {
                assert!(reason.contains("77"), "{reason}");
                assert!(reason.contains("0 recovery"), "{reason}");
            }
            other => panic!("expected task dead letter, got {other:?}"),
        }
    }

    #[test]
    fn recovery_action_text_is_stable_and_actionable() {
        let action = RecoveryAction::RestartTask {
            task_id: 9,
            attempt: 2,
        };
        assert_eq!(action.to_string(), "restart task 9 (attempt 2)");
    }

    #[test]
    fn exhausted_lease_does_not_starve_later_recoverable_lease_or_task() {
        let with_recoverable_lease = WatchdogSnapshot::new(1, 1)
            .with_recovery_limit(2)
            .with_stalled_lease(StalledLease::new("lease-a", 2))
            .with_stalled_lease(StalledLease::new("lease-b", 0))
            .with_stalled_task(StalledTask::new(10, 0));
        assert_eq!(
            with_recoverable_lease.verdict(),
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::ReclaimLease {
                    lease_id: "lease-b".to_string(),
                    attempt: 1,
                }
            }
        );

        let with_recoverable_task = WatchdogSnapshot::new(1, 1)
            .with_recovery_limit(2)
            .with_stalled_lease(StalledLease::new("lease-a", 2))
            .with_stalled_task(StalledTask::new(10, 1));
        assert_eq!(
            with_recoverable_task.verdict(),
            WatchdogVerdict::RecoverableStall {
                action: RecoveryAction::RestartTask {
                    task_id: 10,
                    attempt: 2,
                }
            }
        );

        let only_exhausted = WatchdogSnapshot::new(1, 1)
            .with_recovery_limit(2)
            .with_stalled_lease(StalledLease::new("lease-a", 2));
        assert!(only_exhausted.verdict().is_dead_letter());
    }
}
