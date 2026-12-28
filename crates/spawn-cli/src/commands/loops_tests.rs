#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::*;

#[test]
fn disabled_step_defers_due_so_schedule_never_pins_zero_delay() {
    let mut step = Step::new();
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    let mut laps = Laps::start();
    run_step(
        &mut step,
        false,
        (10, 5_000),
        "residents",
        (&mut lines, &mut errors, &mut laps),
        || -> Result<(Vec<String>, Option<i64>), String> { panic!("disabled step must not run") },
    );
    assert_eq!(step.mark(), Some(10));
    assert_eq!(step.due, Some(5_000 + DISABLED_STEP_RETRY_MS));
    assert!(!step.runs(10, 5_000 + DISABLED_STEP_RETRY_MS - 1));
    assert!(step.runs(10, 5_000 + DISABLED_STEP_RETRY_MS));
    assert!(errors.is_empty() && lines.is_empty());

    let mut schedule = Schedule::new();
    for other in [
        &mut schedule.bridge,
        &mut schedule.observer,
        &mut schedule.recovery,
        &mut schedule.dispatch,
        &mut schedule.automations,
        &mut schedule.alive,
    ] {
        other.ran(10, None);
    }
    schedule.residents = step;
    assert_eq!(schedule.earliest(), Some(5_000 + DISABLED_STEP_RETRY_MS));
    assert!(!schedule.due(5_000 + DISABLED_STEP_RETRY_MS - 1));
    assert!(schedule.due(5_000 + DISABLED_STEP_RETRY_MS));
}

#[test]
fn recovery_signal_error_keeps_watermark_for_retry() {
    let mut step = Step::new();
    let mut errors = Vec::new();
    let got = Fleet::recovery_signal(&mut step, 10, 1_000, false, &mut errors, |_| {
        Err("connection refused".to_string())
    });
    assert_eq!(got, None);
    assert_eq!(step.mark(), None);
    assert!(step.runs(10, 1_000), "must retry on the next pass");
    assert_eq!(errors, vec!["connection refused".to_string()]);

    let mut step = Step::new();
    let mut errors = Vec::new();
    let got = Fleet::recovery_signal(&mut step, 10, 1_000, false, &mut errors, |_| Ok(false));
    assert_eq!(got, Some(false));
    assert_eq!(step.mark(), Some(10));
    assert!(errors.is_empty());

    let mut step = Step::new();
    let mut errors = Vec::new();
    let got = Fleet::recovery_signal(&mut step, 10, 1_000, true, &mut errors, |_| {
        panic!("forced must not read")
    });
    assert_eq!(got, Some(true));
}

#[test]
fn budget_reconcile_error_is_returned_and_retried_after_backoff() {
    let mut step = Step::new();
    let err = budget_reconcile_step(&mut step, 10, 1_000, || Err::<(), _>("db down".to_string()))
        .unwrap_err();
    assert_eq!(err, "db down");
    assert_eq!(step.mark(), Some(10));
    assert_eq!(step.due, Some(1_000 + COST_RETRY_MS));
    assert!(
        !budget_reconcile_step(
            &mut step,
            10,
            1_000 + COST_RETRY_MS - 1,
            || -> Result<(), ()> { panic!("early") }
        )
        .unwrap()
    );
    assert!(
        budget_reconcile_step(&mut step, 10, 1_000 + COST_RETRY_MS, || {
            Ok::<(), String>(())
        })
        .unwrap()
    );
    assert_eq!(
        step.due,
        Some(1_000 + COST_RETRY_MS + BUDGET_RECONCILE_EVERY_MS)
    );
}
