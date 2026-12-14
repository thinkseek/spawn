//! Zero-stuck / Idle-is-Healthy watchdog evaluation.

use std::fmt;

pub(crate) const DEFAULT_RECOVERY_LIMIT: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StalledLease {
    pub lease_id: String,
    pub attempts: u32,
}

#[cfg(test)]
impl StalledLease {
    pub(crate) fn new(lease_id: impl Into<String>, attempts: u32) -> Self {
        Self {
            lease_id: lease_id.into(),
            attempts,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StalledTask {
    pub task_id: i64,
    pub attempts: u32,
}

#[cfg(test)]
impl StalledTask {
    pub(crate) fn new(task_id: i64, attempts: u32) -> Self {
        Self { task_id, attempts }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchdogSnapshot {
    pub runnable: usize,
    pub active: usize,
    pub stalled_leases: Vec<StalledLease>,
    pub stalled_tasks: Vec<StalledTask>,
    pub recovery_limit: u32,
}

impl WatchdogSnapshot {
    pub(crate) fn new(runnable: usize, active: usize) -> Self {
        Self {
            runnable,
            active,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_recovery_limit(mut self, limit: u32) -> Self {
        self.recovery_limit = limit;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_stalled_lease(mut self, lease: StalledLease) -> Self {
        self.stalled_leases.push(lease);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_stalled_task(mut self, task: StalledTask) -> Self {
        self.stalled_tasks.push(task);
        self
    }

    pub(crate) fn is_zero_work(&self) -> bool {
        self.runnable == 0 && self.active == 0
    }

    pub(crate) fn verdict(&self) -> WatchdogVerdict {
        evaluate(self)
    }
}

impl Default for WatchdogSnapshot {
    fn default() -> Self {
        Self {
            runnable: 0,
            active: 0,
            stalled_leases: Vec::new(),
            stalled_tasks: Vec::new(),
            recovery_limit: DEFAULT_RECOVERY_LIMIT,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    ReclaimLease { lease_id: String, attempt: u32 },
    RestartTask { task_id: i64, attempt: u32 },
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogVerdict {
    HealthyIdle,
    ActiveProgress,
    RecoverableStall { action: RecoveryAction },
    DeadLetterAlert { reason: String },
}

#[cfg(test)]
impl WatchdogVerdict {
    pub(crate) fn is_dead_letter(&self) -> bool {
        matches!(self, Self::DeadLetterAlert { .. })
    }
}

pub(crate) fn evaluate(snapshot: &WatchdogSnapshot) -> WatchdogVerdict {
    if snapshot.is_zero_work() {
        return WatchdogVerdict::HealthyIdle;
    }
    let limit = snapshot.recovery_limit;
    let mut leases: Vec<_> = snapshot.stalled_leases.iter().collect();
    leases.sort_by(|l, r| l.lease_id.cmp(&r.lease_id));
    let mut tasks: Vec<_> = snapshot.stalled_tasks.iter().collect();
    tasks.sort_by_key(|t| t.task_id);

    let recover_lease = |l: &StalledLease| {
        recover_item(
            l.attempts,
            limit,
            || format!("lease {}", l.lease_id),
            |attempt| RecoveryAction::ReclaimLease {
                lease_id: l.lease_id.clone(),
                attempt,
            },
        )
    };
    let recover_task = |t: &StalledTask| {
        recover_item(
            t.attempts,
            limit,
            || format!("task {}", t.task_id),
            |attempt| RecoveryAction::RestartTask {
                task_id: t.task_id,
                attempt,
            },
        )
    };
    if let Some(l) = leases.iter().copied().find(|l| l.attempts < limit) {
        return recover_lease(l);
    }
    if let Some(t) = tasks.iter().copied().find(|t| t.attempts < limit) {
        return recover_task(t);
    }
    if let Some(l) = leases.first() {
        return recover_lease(l);
    }
    if let Some(t) = tasks.first() {
        return recover_task(t);
    }
    WatchdogVerdict::ActiveProgress
}

fn recover_item(
    attempts: u32,
    limit: u32,
    label: impl FnOnce() -> String,
    action: impl FnOnce(u32) -> RecoveryAction,
) -> WatchdogVerdict {
    if attempts >= limit {
        WatchdogVerdict::DeadLetterAlert {
            reason: format!("stalled {} exhausted {limit} recovery attempt(s)", label()),
        }
    } else {
        WatchdogVerdict::RecoverableStall {
            action: action(attempts.saturating_add(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
