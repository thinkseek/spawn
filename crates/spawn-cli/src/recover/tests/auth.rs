#![cfg(test)]

use super::super::config::Config;
use super::super::credentials::Credentials;
use super::super::plan::{
    AuthRetry, PlannedCommand, RevivalEnv, RevivalPlan, auth_retry_action, plan_auth_retry,
    plan_handoff,
};
use super::super::prompts::resume_text_for;
use super::super::records::{Interrupted, RecordedSchedule, RecoverySchedule, Sent, SentOutcome};
use super::super::revive::resume_prompt;
use super::super::schedule::{auth_retry_due, resume_due};
use super::super::{Cause, RESUME_ATTEMPTS};
use serde_json::Value;
use spawn_core::command::CommandAction;
use spawn_core::event::ENGINE;

/// An expired login's periodic retry types only into a live execution;
/// native-session and failed-resume bounds apply only once it has ended.
#[test]
fn a_live_model_auth_retry_is_an_input() {
    for native_bound in [false, true] {
        for failed_resumes in [0, RESUME_ATTEMPTS] {
            assert_eq!(
                auth_retry_action(true, native_bound, failed_resumes),
                AuthRetry::Input
            );
        }
    }
}

/// A stopped execution with a native session is resumed, rather than
/// sent input that its supervisor must reject, until the resumes are spent.
#[test]
fn a_stopped_resumable_model_auth_retry_is_a_resume() {
    for failed_resumes in 0..RESUME_ATTEMPTS {
        assert_eq!(
            auth_retry_action(false, true, failed_resumes),
            AuthRetry::Resume,
            "{failed_resumes} failed resumes"
        );
    }
}

/// With no native session to resume, or after the usual resume bound, an
/// expired login's stopped execution follows the handoff path instead.
#[test]
fn a_stopped_non_resumable_model_auth_retry_hands_off() {
    for failed_resumes in 0..=RESUME_ATTEMPTS {
        assert_eq!(
            auth_retry_action(false, false, failed_resumes),
            AuthRetry::Handoff,
            "no native session, {failed_resumes} failed resumes"
        );
    }
    assert_eq!(
        auth_retry_action(false, true, RESUME_ATTEMPTS),
        AuthRetry::Handoff
    );
}

fn assert_start_action(
    planned: PlannedCommand,
    expected_key: &str,
    expected_prompt: &str,
    expected_charter: Option<&str>,
) {
    assert_start_action_for(
        planned,
        expected_key,
        ENGINE,
        None,
        expected_prompt,
        expected_charter,
    );
}

fn assert_start_action_for(
    planned: PlannedCommand,
    expected_key: &str,
    expected_engine: &str,
    expected_model_label: Option<&str>,
    expected_prompt: &str,
    expected_charter: Option<&str>,
) {
    assert_eq!(planned.key, expected_key);
    match planned.action {
        CommandAction::Start {
            engine,
            prompt,
            parent_session_id,
            from,
            model,
            charter,
            model_label,
        } => {
            assert_eq!(engine, expected_engine);
            assert_eq!(model_label.as_deref(), expected_model_label);
            assert_eq!(prompt, expected_prompt);
            assert_eq!(parent_session_id, None);
            assert_eq!(from, None);
            assert_eq!(model, None);
            assert_eq!(charter.as_deref(), expected_charter);
        }
        other => panic!("expected CommandAction::Start for {expected_key}, got {other:?}"),
    }
}

fn auth_wait_interrupted() -> Interrupted {
    Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause: Cause::ModelAuth,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms: 1_801_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: Value::Null,
    }
}

/// An expired login's resume of the supervisor ends with the cluster's
/// capacity, as its other resumes do; a worker's reads no ledger.
#[test]
fn an_expired_logins_resume_of_the_supervisor_carries_the_cluster_capacity() {
    let config = Config::default();
    let last = auth_wait_interrupted();
    let env = RevivalEnv {
        execution_id: "exec_7",
        engine: None,
        model_label: None,
        commands: &[],
        config: &config,
        now_ms: auth_retry_due(&config, last.at_ms, None),
        live: false,
    };
    let section = "\n\nCLUSTER CAPACITY (from the nodes' last beats):\nnodes 1: active 1, \
draining 0, stale 0, offline 0\n";
    let resume = |session: &str| {
        let plan = plan_auth_retry(
            &env,
            &last,
            true,
            0,
            || resume_prompt(session, "exec_7", &last, || section.to_string()),
            || panic!("a resumable login retry never hands off"),
        );
        match plan {
            RevivalPlan::Submit(planned) => match planned.action {
                CommandAction::Resume {
                    prompt: Some(prompt),
                    model: None,
                } => prompt,
                other => panic!("expected a resume, got {other:?}"),
            },
            other => panic!("the retry is due, got {other:?}"),
        }
    };
    let supervisor = resume(crate::supervise::SUPERVISOR_SESSION);
    assert_eq!(
        supervisor,
        format!("{}{section}", resume_text_for("exec_7", &last))
    );
    let worker = resume("session_worker_a_7");
    assert_eq!(worker, resume_text_for("exec_7", &last));
}

/// A failed `Start` from `AuthRetry::Handoff` with no native session must
/// wait its resume backoff and then retry under `-r1` as `CommandAction::Start`
/// (preserving the handoff prompt and charter), never `CommandAction::Resume`.
#[test]
fn a_failed_model_auth_handoff_without_native_session_retries_as_start() {
    let config = Config::default();
    let last = auth_wait_interrupted();
    let commands = vec![Sent {
        key: "recover-exec_7-1".to_string(),
        created_at_ms: 1_801_000,
        outcome: SentOutcome::Failed {
            finished_at_ms: 1_802_000,
        },
    }];
    let expected_due = resume_due(config.resume_backoff, 1, Some(1_802_000), 1_810_000);

    let early_env = RevivalEnv {
        execution_id: "exec_7",
        engine: None,
        model_label: None,
        commands: &commands,
        config: &config,
        now_ms: expected_due - 1,
        live: false,
    };
    assert!(matches!(
        plan_auth_retry(&early_env, &last, false, 0, || "unused resume".to_string(), || {
            ("handoff prompt".to_string(), Some("charter-1".to_string()))
        }),
        RevivalPlan::HoldUntil(due) if due == expected_due
    ));

    let due_env = RevivalEnv {
        execution_id: "exec_7",
        engine: None,
        model_label: None,
        commands: &commands,
        config: &config,
        now_ms: expected_due,
        live: false,
    };
    match plan_auth_retry(
        &due_env,
        &last,
        false,
        0,
        || "unused resume".to_string(),
        || ("handoff prompt".to_string(), Some("charter-1".to_string())),
    ) {
        RevivalPlan::Submit(planned) => assert_start_action(
            *planned,
            "recover-exec_7-1-r1",
            "handoff prompt",
            Some("charter-1"),
        ),
        other => panic!("failed handoff start should emit -r1 once due, got {other:?}"),
    }
}

/// A failed `Start` from `AuthRetry::Handoff` after resumes were already spent
/// must also retry as `CommandAction::Start`, never returning to the unrecoverable
/// native session with `CommandAction::Resume`.
#[test]
fn a_failed_model_auth_handoff_after_spent_resumes_retries_as_start() {
    let config = Config::default();
    let last = auth_wait_interrupted();
    let commands = vec![Sent {
        key: "recover-exec_7-1".to_string(),
        created_at_ms: 1_801_000,
        outcome: SentOutcome::Failed {
            finished_at_ms: 1_802_000,
        },
    }];
    let expected_due = resume_due(config.resume_backoff, 1, Some(1_802_000), 1_802_000);
    let env = RevivalEnv {
        execution_id: "exec_7",
        engine: None,
        model_label: None,
        commands: &commands,
        config: &config,
        now_ms: expected_due,
        live: false,
    };
    match plan_auth_retry(
        &env,
        &last,
        true,
        RESUME_ATTEMPTS,
        || "unused resume".to_string(),
        || {
            (
                "spent-resumes handoff".to_string(),
                Some("charter-2".to_string()),
            )
        },
    ) {
        RevivalPlan::Submit(planned) => assert_start_action(
            *planned,
            "recover-exec_7-1-r1",
            "spent-resumes handoff",
            Some("charter-2"),
        ),
        other => panic!("spent-resumes failed handoff start should emit -r1, got {other:?}"),
    }
}

fn auth_env_for<'a>(
    engine: Option<&'a str>,
    model_label: Option<&'a str>,
    commands: &'a [Sent],
    config: &'a Config,
    now_ms: i64,
) -> RevivalEnv<'a> {
    RevivalEnv {
        execution_id: "exec_7",
        engine,
        model_label,
        commands,
        config,
        now_ms,
        live: false,
    }
}

/// While `-r1` is still in flight or already succeeded, no `-r2` is emitted;
/// once `-r1` also fails, `-r2` backs off from `-r1` and emits `Start`.
#[test]
fn a_pending_or_succeeded_handoff_retry_emits_nothing_and_a_failed_r1_schedules_r2_as_start() {
    let config = Config::default();
    let last = auth_wait_interrupted();
    let base_failed = Sent {
        key: "recover-exec_7-1".to_string(),
        created_at_ms: 1_801_000,
        outcome: SentOutcome::Failed {
            finished_at_ms: 1_802_000,
        },
    };
    for outcome in [
        SentOutcome::Pending,
        SentOutcome::Cancelled {
            finished_at_ms: 1_825_000,
        },
        SentOutcome::Succeeded {
            finished_at_ms: 1_825_000,
        },
    ] {
        let commands = vec![
            base_failed.clone(),
            Sent {
                key: "recover-exec_7-1-r1".to_string(),
                created_at_ms: 1_822_000,
                outcome,
            },
        ];
        let env = auth_env_for(None, None, &commands, &config, 2_000_000);
        assert!(
            matches!(
                plan_auth_retry(
                    &env,
                    &last,
                    false,
                    0,
                    || "unused resume".to_string(),
                    || { ("unused".to_string(), None) }
                ),
                RevivalPlan::Idle
            ),
            "retry outcome {outcome:?} must not emit -r2"
        );
    }

    let failed_r1 = vec![
        base_failed,
        Sent {
            key: "recover-exec_7-1-r1".to_string(),
            created_at_ms: 1_822_000,
            outcome: SentOutcome::Failed {
                finished_at_ms: 1_825_000,
            },
        },
    ];
    let due_r2 = resume_due(config.resume_backoff, 2, Some(1_825_000), 1_825_000);
    let early_env = auth_env_for(None, None, &failed_r1, &config, due_r2 - 1);
    assert!(matches!(
        plan_auth_retry(&early_env, &last, false, 0, || "unused resume".to_string(), || {
            ("second retry".to_string(), Some("charter-3".to_string()))
        }),
        RevivalPlan::HoldUntil(due) if due == due_r2
    ));

    let due_env = auth_env_for(None, None, &failed_r1, &config, due_r2);
    match plan_auth_retry(
        &due_env,
        &last,
        false,
        0,
        || "unused resume".to_string(),
        || ("second retry".to_string(), Some("charter-3".to_string())),
    ) {
        RevivalPlan::Submit(planned) => assert_start_action(
            *planned,
            "recover-exec_7-1-r2",
            "second retry",
            Some("charter-3"),
        ),
        other => panic!("failed -r1 should schedule -r2, got {other:?}"),
    }
}

/// An expired login is retried only on its slow schedule — never while
/// the credentials file is unchanged — and a changed file is the clear.
#[test]
fn a_login_waits_for_the_credentials_to_change_or_the_slow_retry() {
    let config = Config::default();
    // The first retry waits the slow interval from the interruption, and
    // each later one the same interval from the last attempt.
    assert_eq!(
        auth_retry_due(&config, 1_000, None),
        1_000 + config.auth_retry
    );
    assert_eq!(
        auth_retry_due(&config, 1_000, Some(9_000)),
        9_000 + config.auth_retry
    );
    assert!(auth_retry_due(&config, 1_000, Some(9_000)) > 9_000);
    // The credentials file as the loop read it: unchanged is no
    // observation, a renewed one is.
    let path = std::env::temp_dir().join(format!(
        "spawn-recover-credentials-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos())
    ));
    let text = path.to_string_lossy().into_owned();
    std::fs::write(&path, b"{}").expect("write the credentials");
    let before = Credentials::read(&text).expect("read them");
    assert_eq!(
        Credentials::read(&text).as_ref(),
        Some(&before),
        "an unchanged credentials file is no observation"
    );
    std::fs::write(&path, b"{\"claudeAiOauth\":{\"accessToken\":\"new\"}}").expect("renew them");
    let renewed = Credentials::read(&text).expect("read the new one");
    assert_ne!(before, renewed, "a renewed file clears the wait");
    assert_eq!(renewed.path, text);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn plan_handoff_and_retry_preserve_engine_and_model_label() {
    let config = Config::default();
    let handoff_record = Interrupted {
        event_id: 2,
        at_ms: 1_000,
        cause: Cause::ContextExhausted,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: Value::Null,
    };

    let initial_env = auth_env_for(
        Some("agy"),
        Some("gemini-pro-orchestrator-neon"),
        &[],
        &config,
        1_000,
    );
    match plan_handoff(&initial_env, &handoff_record, || {
        ("initial handoff".to_string(), Some("charter-a".to_string()))
    }) {
        RevivalPlan::Submit(planned) => assert_start_action_for(
            *planned,
            "recover-exec_7-1",
            "agy",
            Some("gemini-pro-orchestrator-neon"),
            "initial handoff",
            Some("charter-a"),
        ),
        other => panic!("expected initial handoff Start, got {other:?}"),
    }

    let failed = vec![Sent {
        key: "recover-exec_7-1".to_string(),
        created_at_ms: 1_000,
        outcome: SentOutcome::Failed {
            finished_at_ms: 2_000,
        },
    }];
    let due_r1 = resume_due(config.resume_backoff, 1, Some(2_000), 2_000);
    let retry_env = auth_env_for(
        Some("agy"),
        Some("gemini-pro-orchestrator-neon"),
        &failed,
        &config,
        due_r1,
    );
    match plan_handoff(&retry_env, &handoff_record, || {
        ("retry handoff".to_string(), Some("charter-b".to_string()))
    }) {
        RevivalPlan::Submit(planned) => assert_start_action_for(
            *planned,
            "recover-exec_7-1-r1",
            "agy",
            Some("gemini-pro-orchestrator-neon"),
            "retry handoff",
            Some("charter-b"),
        ),
        other => panic!("expected -r1 handoff Start, got {other:?}"),
    }
}

#[test]
fn plan_auth_handoff_preserves_engine_and_defaults_to_claude() {
    let config = Config::default();
    let auth_last = auth_wait_interrupted();
    let auth_due = auth_retry_due(&config, auth_last.at_ms, None);
    let agy_auth_env = auth_env_for(
        Some("agy"),
        Some("gemini-pro-orchestrator-neon"),
        &[],
        &config,
        auth_due,
    );
    match plan_auth_retry(
        &agy_auth_env,
        &auth_last,
        false,
        0,
        || "unused resume".to_string(),
        || ("auth handoff".to_string(), None),
    ) {
        RevivalPlan::Submit(planned) => assert_start_action_for(
            *planned,
            "recover-exec_7-1",
            "agy",
            Some("gemini-pro-orchestrator-neon"),
            "auth handoff",
            None,
        ),
        other => panic!("expected auth handoff Start for agy, got {other:?}"),
    }

    let default_auth_env = auth_env_for(None, Some("ignored"), &[], &config, auth_due);
    match plan_auth_retry(
        &default_auth_env,
        &auth_last,
        false,
        0,
        || "unused resume".to_string(),
        || ("default handoff".to_string(), None),
    ) {
        RevivalPlan::Submit(planned) => assert_start_action_for(
            *planned,
            "recover-exec_7-1",
            ENGINE,
            None,
            "default handoff",
            None,
        ),
        other => panic!("expected auth handoff Start defaulting to claude, got {other:?}"),
    }
}
