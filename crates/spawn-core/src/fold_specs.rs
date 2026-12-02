//! Live Rust reducers compiled directly from `specs/folds/*.fold` (`#387`).
//!
//! Zero handwritten shadow copies: any change to `specs/folds/*.fold` must be
//! recompiled via `spawn-dsl fold compile` and verified by
//! `rsi/scenarios/check-dsl-drift.sh`.

/// Generated state machine and reducer for `specs/folds/session_lifecycle.fold`.
pub mod session_lifecycle {
    include!("../../../specs/generated/folds/session_lifecycle.rs");
}

/// Generated state machine and reducer for `specs/folds/task_landing.fold`.
pub mod task_landing {
    include!("../../../specs/generated/folds/task_landing.rs");
}

#[cfg(test)]
mod tests {
    use super::session_lifecycle::{SessionLifecycleEvent, SessionPhase, SessionView, StopOutcome};
    use super::task_landing::{LandingView, TaskLandingEvent, Verdict};

    #[test]
    fn session_lifecycle_fold_enforces_phase_and_stop_outcome_guards() {
        let mut view = SessionView::default();
        assert_eq!(view.phase, SessionPhase::Idle);

        // TurnCompleted ignored while Idle.
        view.apply(&SessionLifecycleEvent::TurnCompleted {
            session_id: "s1".to_string(),
            turn: 1,
            at_ms: 100,
        });
        assert_eq!(view.phase, SessionPhase::Idle);
        assert_eq!(view.updated_at_ms, 0);

        view.apply(&SessionLifecycleEvent::TurnStarted {
            session_id: "s1".to_string(),
            turn: 2,
            at_ms: 200,
        });
        assert_eq!(view.phase, SessionPhase::Working);
        assert_eq!(view.active_turn, 2);

        view.apply(&SessionLifecycleEvent::StopRequested {
            session_id: "s1".to_string(),
            command_id: "cmd-1".to_string(),
            at_ms: 300,
        });
        assert_eq!(view.phase, SessionPhase::Stopping);
        assert_eq!(view.last_stop_command_id.as_deref(), Some("cmd-1"));

        // Failed StopConfirmed does not enter Stopped.
        view.apply(&SessionLifecycleEvent::StopConfirmed {
            session_id: "s1".to_string(),
            command_id: "cmd-1".to_string(),
            outcome: StopOutcome::Failed,
            at_ms: 400,
        });
        assert_eq!(view.phase, SessionPhase::Stopping);

        view.apply(&SessionLifecycleEvent::StopConfirmed {
            session_id: "s1".to_string(),
            command_id: "cmd-1".to_string(),
            outcome: StopOutcome::Succeeded,
            at_ms: 500,
        });
        assert_eq!(view.phase, SessionPhase::Stopped);
        assert_eq!(view.last_stop_outcome, Some(StopOutcome::Succeeded));
        assert_eq!(view.updated_at_ms, 500);
    }

    #[test]
    fn task_landing_fold_requires_accepted_verdict_and_is_idempotent() {
        let mut view = LandingView::default();
        assert!(!view.landed);
        assert_eq!(view.last_verdict, Verdict::Pending);

        view.apply(&TaskLandingEvent::CheckpointRecorded {
            task_id: 7,
            checkpoint_seq: 3,
            at_ms: 100,
        });
        assert_eq!(view.latest_checkpoint_seq, 3);

        // Rejected verdict blocks landing.
        view.apply(&TaskLandingEvent::TaskGated {
            task_id: 7,
            revision: 1,
            checkpoint_seq: 3,
            verdict: Verdict::Rejected,
            at_ms: 200,
        });
        view.apply(&TaskLandingEvent::TaskLanded {
            task_id: 7,
            revision: 1,
            main_commit: "abc123".to_string(),
            at_ms: 250,
        });
        assert!(!view.landed);
        assert_eq!(view.main_commit, None);

        // Accepted verdict enables landing once; subsequent TaskLanded cannot overwrite main_commit.
        view.apply(&TaskLandingEvent::TaskGated {
            task_id: 7,
            revision: 2,
            checkpoint_seq: 3,
            verdict: Verdict::Accepted,
            at_ms: 300,
        });
        view.apply(&TaskLandingEvent::TaskLanded {
            task_id: 7,
            revision: 2,
            main_commit: "def456".to_string(),
            at_ms: 400,
        });
        assert!(view.landed);
        assert_eq!(view.main_commit.as_deref(), Some("def456"));

        view.apply(&TaskLandingEvent::TaskLanded {
            task_id: 7,
            revision: 3,
            main_commit: "hij789".to_string(),
            at_ms: 500,
        });
        assert_eq!(view.main_commit.as_deref(), Some("def456"));
        assert_eq!(view.updated_at_ms, 400);
    }
}
