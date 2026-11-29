#![cfg(test)]

use crate::mission::TaskState;

use super::{
    ControlRecordKind, EpisodeClosedAt, EpisodeClosure, EpisodeLifecycle, EpisodeOutcome,
    EpisodeStage, GateSyncPoint, GateVerdict, GateVerdictClass, InFlightState, TaskEpisode,
    assert_episode_err, base_episode,
};

fn closed_episode(outcome: EpisodeOutcome, state: TaskState) -> TaskEpisode {
    let mut ep = base_episode();
    ep.outcome = outcome;
    ep.state = state;
    ep.closed_seq = Some(2);
    ep.closed_at_ms = Some(200);
    ep
}

fn assert_in_flight_lifecycle_invariants() {
    for state in TaskState::ALL {
        let mut ep = base_episode();
        ep.state = state;
        if let Some(in_flight) = InFlightState::from_task_state(state) {
            assert_eq!(ep.lifecycle(), Ok(EpisodeLifecycle::InFlight(in_flight)));
            assert_eq!(EpisodeLifecycle::InFlight(in_flight).task_state(), state);
            assert_eq!(
                EpisodeLifecycle::InFlight(in_flight).outcome(),
                EpisodeOutcome::InFlight
            );
            assert_eq!(EpisodeLifecycle::InFlight(in_flight).closed_at(), None);
        } else {
            assert_episode_err(ep.lifecycle(), "cannot carry terminal state");
        }
    }
    for mutate in [
        (|e: &mut TaskEpisode| e.closed_seq = Some(9)) as fn(&mut TaskEpisode),
        |e| e.closed_at_ms = Some(99),
    ] {
        let mut ep = base_episode();
        mutate(&mut ep);
        assert_episode_err(
            ep.lifecycle(),
            "cannot carry `closed_seq` or `closed_at_ms`",
        );
    }
    for mutate in [
        (|e: &mut TaskEpisode| e.terminal_by = Some("human".to_string())) as fn(&mut TaskEpisode),
        |e| e.terminal_reason = Some("r".to_string()),
    ] {
        let mut ep = base_episode();
        mutate(&mut ep);
        assert_episode_err(
            ep.lifecycle(),
            "cannot carry `terminal_by` or `terminal_reason`",
        );
    }
}

#[test]
fn episode_lifecycle_refuses_impossible_state_outcome_and_closure_combinations() {
    assert_in_flight_lifecycle_invariants();

    let mut unclosed = base_episode();
    unclosed.outcome = EpisodeOutcome::Landed;
    unclosed.state = TaskState::Landed;
    assert_episode_err(
        unclosed.lifecycle(),
        "requires `closed_seq` and `closed_at_ms`",
    );
    unclosed.closed_seq = Some(2);
    assert_episode_err(unclosed.lifecycle(), "`closed_seq` without `closed_at_ms`");
    unclosed.closed_seq = None;
    unclosed.closed_at_ms = Some(200);
    assert_episode_err(unclosed.lifecycle(), "`closed_at_ms` without `closed_seq`");

    for (outcome, bad_state) in [
        (EpisodeOutcome::Landed, TaskState::Accepted),
        (EpisodeOutcome::Accepted, TaskState::Landed),
        (EpisodeOutcome::Rejected, TaskState::Assigned),
        (EpisodeOutcome::Aborted, TaskState::Landing),
        (EpisodeOutcome::OverBudget, TaskState::Delivered),
        (EpisodeOutcome::Cancelled, TaskState::Reported),
    ] {
        assert_episode_err(
            closed_episode(outcome, bad_state).lifecycle(),
            "disagrees with state",
        );
    }

    for (outcome, state) in [
        (EpisodeOutcome::Landed, TaskState::Landed),
        (EpisodeOutcome::Accepted, TaskState::Accepted),
    ] {
        let mut ep = closed_episode(outcome, state);
        ep.terminal_by = Some("human".to_string());
        assert_episode_err(
            ep.lifecycle(),
            "cannot carry `terminal_by` or `terminal_reason`",
        );
        let mut ep = closed_episode(outcome, state);
        ep.terminal_reason = Some("why".to_string());
        assert_episode_err(
            ep.lifecycle(),
            "cannot carry `terminal_by` or `terminal_reason`",
        );
    }

    let mut aborted_by = closed_episode(EpisodeOutcome::Aborted, TaskState::Cancelled);
    aborted_by.terminal_by = Some("human".to_string());
    assert_episode_err(
        aborted_by.lifecycle(),
        "`aborted` episode cannot carry `terminal_by`",
    );

    let over_no_reason = closed_episode(EpisodeOutcome::OverBudget, TaskState::Cancelled);
    assert_episode_err(
        over_no_reason.lifecycle(),
        "`over_budget` episode requires `terminal_reason`",
    );
    let mut over_with_by = closed_episode(EpisodeOutcome::OverBudget, TaskState::Cancelled);
    over_with_by.terminal_by = Some("human".to_string());
    over_with_by.terminal_reason = Some("cap".to_string());
    assert_episode_err(
        over_with_by.lifecycle(),
        "`over_budget` episode cannot carry `terminal_by`",
    );

    let closure = EpisodeClosure::OverBudget { reason: "cap" };
    let lc = EpisodeLifecycle::Closed {
        closed_at: EpisodeClosedAt { seq: 5, at_ms: 500 },
        closure,
    };
    assert_eq!(closure.by(), None);
    assert_eq!(closure.reason(), Some("cap"));
    assert_eq!(lc.closed_at(), Some(EpisodeClosedAt { seq: 5, at_ms: 500 }));
    assert_eq!(lc.outcome(), EpisodeOutcome::OverBudget);
    assert_eq!(lc.task_state(), TaskState::Cancelled);
}

#[test]
fn episode_routing_delivery_report_and_gate_refuse_impossible_combinations() {
    let ep = base_episode();
    assert_eq!(ep.routing().expect("unrouted").current(), None);
    assert_eq!(ep.routing().expect("unrouted").first(), None);
    assert_eq!(ep.routing().expect("unrouted").reroutes(), 0);

    let mut routed = base_episode();
    routed.preset_id = Some("neon".to_string());
    routed.first_preset_id = Some("cheap".to_string());
    routed.reroutes = 1;
    let rv = routed.routing().expect("routed");
    assert_eq!(rv.current(), Some("neon"));
    assert_eq!(rv.first(), Some("cheap"));
    assert_eq!(rv.reroutes(), 1);

    let mut bad_route = base_episode();
    bad_route.reroutes = 1;
    assert_episode_err(
        bad_route.routing(),
        "`reroutes` without a routed `preset_id`",
    );
    bad_route.reroutes = 0;
    bad_route.preset_id = Some("p".to_string());
    assert_episode_err(bad_route.routing(), "`preset_id` without `first_preset_id`");
    bad_route.preset_id = None;
    bad_route.first_preset_id = Some("p".to_string());
    assert_episode_err(bad_route.routing(), "`first_preset_id` without `preset_id`");

    let mut bad_del = base_episode();
    bad_del.delivered_at_ms = Some(100);
    assert_episode_err(
        bad_del.delivery(),
        "`delivered_at_ms` with zero `deliveries`",
    );
    bad_del.delivered_at_ms = None;
    bad_del.deliveries = 1;
    bad_del.last_command_id = Some(9);
    assert_episode_err(bad_del.delivery(), "`deliveries` without `delivered_at_ms`");
    bad_del.delivered_at_ms = Some(100);
    bad_del.last_command_id = None;
    bad_del.deliveries = 2;
    assert_episode_err(
        bad_del.delivery(),
        "`task.delivered` without `last_command_id`",
    );
    bad_del.deliveries = 1;
    bad_del.stages.push(EpisodeStage {
        event_seq: 2,
        at_ms: 100,
        kind: ControlRecordKind::TaskDelivered,
    });
    assert_episode_err(
        bad_del.delivery(),
        "`task.delivered` without `last_command_id`",
    );

    let mut bad_rep = base_episode();
    assert_eq!(bad_rep.report().expect("none").text(), None);
    assert_eq!(bad_rep.report().expect("none").commit(), None);
    assert_eq!(bad_rep.report().expect("none").count(), 0);
    bad_rep.last_report = Some("hi".to_string());
    assert_episode_err(bad_rep.report(), "`last_report` with zero `reports`");
    bad_rep.last_report = None;
    bad_rep.last_report_commit = Some("abc".to_string());
    assert_episode_err(
        bad_rep.report(),
        "`last_report_commit` without `last_report`",
    );
    bad_rep.reports = 1;
    bad_rep.last_report_commit = None;
    assert_episode_err(bad_rep.report(), "`reports` without `last_report`");
    bad_rep.last_report = Some("ok".to_string());
    let rep = bad_rep.report().expect("submitted");
    assert_eq!(rep.text(), Some("ok"));
    assert_eq!(rep.commit(), None);
    assert_eq!(rep.count(), 1);

    let mut bad_gate = base_episode();
    bad_gate.last_gate_verdict = Some(GateVerdict::Accepted);
    assert_episode_err(
        bad_gate.gate(),
        "`last_gate_verdict` without `gate_verdicts`",
    );
    bad_gate.last_gate_verdict = None;
    bad_gate.gate_verdicts.push(GateSyncPoint {
        event_seq: 3,
        at_ms: 120,
        revision: 0,
        verdict: GateVerdict::Rejected,
        class: Some(GateVerdictClass::Code),
        base: None,
        candidate: None,
        note: Some("no".to_string()),
    });
    assert_episode_err(
        bad_gate.gate(),
        "`gate_verdicts` without `last_gate_verdict`",
    );
    bad_gate.last_gate_verdict = Some(GateVerdict::Accepted);
    assert_episode_err(bad_gate.gate(), "disagrees with last gate checkpoint");
}
