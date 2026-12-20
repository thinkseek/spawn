#![cfg(test)]
//! Recovery state machine contract matrix: classification & stops, pending facts,
//! auth/handoff/retry planning & scheduling, config/credentials, JSON boundaries, and pass rows.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::command::CommandAction;
use spawn_core::event::{ENGINE, EndCause};
use spawn_core::port::{ServerSeen, TerminalServer};

use super::classify::{classify, retry_at, server_gone, stop_fact};
use super::config::{Config, model_retries};
use super::credentials::{Credentials, resolve_credentials_path};
use super::facts::{
    End, ExecutionState, Facts, Outage, RecordedEndCause, Stop, StopAction, StopFact, StopKind,
    ToolFailure, Turn,
};
use super::names::CauseExt;
use super::one::One;
use super::pending::{Fact, pending, refused};
use super::plan::{
    AuthRetry, PlannedCommand, RevivalEnv, RevivalPlan, auth_retry_action, plan_auth_retry,
    plan_handoff,
};
use super::prompts::{CANCELLED_REVIVAL, handoff_interruption, resume_text_for};
use super::records::{
    Interrupted, Recorded, RecordedSchedule, RecoverySchedule, Sent, SentOutcome,
};
use super::revive::resume_prompt;
use super::rows::{Executed, Execution, FactsRow};
use super::schedule::{
    auth_retry_due, counts_as_failure, disk_cleared, effective_floor_bytes, key, model_due,
    model_resumes, resume_due, resume_failed, stopped_path, way,
};
use super::state::{LoopStart, Recovery};
use super::step::{kept, reassigned_away, visit_pass_rows};
use super::{Cause, Path, RESUME_ATTEMPTS};

fn mk_end(cause: EndCause, exit_code: Option<i32>, signal: Option<i32>) -> End {
    End {
        event_id: 90,
        ended_at_ms: 2_000,
        cause: cause.into(),
        exit_code,
        signal,
        evidence: None,
    }
}
fn mk_turn(status: Option<i64>, kind: Option<&str>, text: &str) -> Turn {
    Turn {
        event_id: 50,
        at_ms: 1_000_000,
        status,
        error_kind: kind.map(str::to_string),
        text: text.into(),
    }
}
fn mk_stop(principal: &str, key: &str, command_id: i64) -> Stop {
    Stop {
        command_id,
        principal: principal.into(),
        key: key.into(),
        action: StopAction::Stop,
        created_at_ms: 0,
        succeeded: Some(true),
        error: None,
    }
}
fn facts_of(end: Option<&End>) -> Facts<'_> {
    Facts {
        end,
        ..Facts::default()
    }
}

fn moved_work() -> crate::deliver::Work {
    let row = |id: i64, sess: &str, st: &str| -> crate::deliver::TaskRow {
        serde_json::from_value(json!({"id":id,"mission_id":1,"kind":"ephemeral","agent_id":sess.replace("session_","agent_"),"session_id":sess,"brief":"b","state":st})).unwrap()
    };
    let mut r = row(7, "session_worker_a_7", "delivered");
    r.restart = Some(crate::deliver::Restart {
        n: 1,
        execution_id: Some("exec_a".into()),
        by: Some("human".into()),
        reason: None,
    });
    let mut old = row(8, "session_worker_b_8", "cancelled");
    (old.reassigned_as, old.reassigned_to_session) = (Some(9), Some("session_worker_b_9".into()));
    crate::deliver::Work {
        tasks: vec![r, old, row(9, "session_worker_b_9", "assigned")],
        ..Default::default()
    }
}

#[test]
fn classify_stops_prompts_and_pending_facts_matrix() {
    // 1. Terminal server identity (server_gone) + classify precedence + model turn causes + retry_at + model_error.
    let (bef, aft) = (
        TerminalServer {
            pid: 812,
            started_at_ms: 1_000_000,
        },
        TerminalServer {
            pid: 812,
            started_at_ms: 9_000_000,
        },
    );
    assert!(
        server_gone(Some(&bef), 5_000_000, ServerSeen::Gone)
            && server_gone(Some(&bef), 5_000_000, ServerSeen::Answers(Some(aft)))
    );
    assert!(server_gone(
        Some(&bef),
        5_000_000,
        ServerSeen::Answers(Some(TerminalServer { pid: 813, ..bef }))
    ));
    assert!(
        !server_gone(Some(&bef), 5_000_000, ServerSeen::Answers(Some(bef)))
            && !server_gone(
                Some(&aft),
                aft.started_at_ms - 3_500,
                ServerSeen::Answers(Some(aft))
            )
    );
    assert!(
        server_gone(None, 5_000_000, ServerSeen::Answers(Some(aft)))
            && !server_gone(None, 5_000_000, ServerSeen::Answers(Some(bef)))
            && !server_gone(Some(&bef), 5_000_000, ServerSeen::Answers(None))
    );
}

#[test]
fn classify_cause_precedence_contract() {
    let (nz, clean, lost) = (
        mk_end(EndCause::Exited, Some(1), None),
        mk_end(EndCause::Exited, Some(0), None),
        mk_end(EndCause::Lost, None, None),
    );
    assert_eq!(
        (
            classify(&facts_of(Some(&mk_end(EndCause::Exited, None, Some(9))))),
            classify(&facts_of(Some(&nz))),
            classify(&facts_of(Some(&clean))),
            classify(&facts_of(Some(&lost))),
            classify(&facts_of(Some(&mk_end(EndCause::Stopped, None, None))))
        ),
        (
            Cause::Crashed,
            Cause::Crashed,
            Cause::Exited,
            Cause::Crashed,
            Cause::Stopped
        )
    );
    let rd = crate::disk::Reading {
        place: crate::disk::Place {
            label: "workspace",
            path: "/ws".into(),
        },
        free: 100 * 1024 * 1024,
    };
    let full = Facts {
        disk: Some(&rd),
        ..facts_of(Some(&nz))
    };
    let (ov, mem, out) = (
        json!({"event_id":12,"record":{"budget":{"tool_calls":150}}}),
        json!({"scope":"a","memory_max":4096,"oom_kills":1}),
        Outage {
            from_ms: 10,
            to_ms: 20,
            failed_passes: 3,
            error: "closed".into(),
        },
    );
    let pst = mk_stop("bb-person", "bb-stop-1", 7);
    assert_eq!(classify(&full), Cause::DiskFull);
    assert_eq!(
        classify(&Facts {
            terminal_server_gone: true,
            ..full
        }),
        Cause::HostRestart
    );
    assert_eq!(
        classify(&Facts {
            stop: Some(StopFact {
                stop: &pst,
                kind: StopKind::Other
            }),
            terminal_server_gone: true,
            ..facts_of(Some(&nz))
        }),
        Cause::Stopped
    );
    assert_eq!(
        classify(&Facts {
            over_budget: Some(&ov),
            ..facts_of(Some(&nz))
        }),
        Cause::Budget
    );
    assert_eq!(
        classify(&Facts {
            memory: Some(&mem),
            terminal_server_gone: true,
            ..facts_of(Some(&nz))
        }),
        Cause::MemoryLimit
    );
    assert_eq!(
        classify(&Facts {
            outage: Some(&out),
            ..facts_of(Some(&nz))
        }),
        Cause::DatabaseUnavailable
    );
}

#[test]
fn model_turn_cause_and_error_contract() {
    let clean = mk_end(EndCause::Exited, Some(0), None);
    for (t, want) in [
        (
            mk_turn(Some(529), Some("overloaded"), "API Error: 529"),
            Some(Cause::ModelUnavailable),
        ),
        (
            mk_turn(Some(429), Some("rate_limit"), "429"),
            Some(Cause::ModelUnavailable),
        ),
        (
            mk_turn(
                None,
                Some("unknown"),
                "API Error: Connection lost mid-response",
            ),
            Some(Cause::ModelUnavailable),
        ),
        (
            mk_turn(Some(401), Some("authentication_failed"), "401"),
            Some(Cause::ModelAuth),
        ),
        (
            mk_turn(None, None, "Not logged in · Please run /login"),
            Some(Cause::ModelAuth),
        ),
        (
            mk_turn(Some(400), Some("invalid_request"), "Prompt is too long"),
            Some(Cause::ContextExhausted),
        ),
        (
            mk_turn(None, None, "API Error: 529 {\"type\":\"error\"}"),
            Some(Cause::ModelUnavailable),
        ),
        (
            mk_turn(
                Some(400),
                Some("invalid_request"),
                "max_tokens is too large",
            ),
            None,
        ),
    ] {
        assert_eq!(t.cause(), want);
    }
    assert_eq!(
        (
            retry_at("available again at 22:00 UTC", 20 * 3_600_000),
            retry_at("available again at 09:30 UTC", 20 * 3_600_000),
            retry_at("available again at 99:00 UTC", 20 * 3_600_000)
        ),
        (
            Some(22 * 3_600_000),
            Some(86_400_000 + 9 * 3_600_000 + 30 * 60_000),
            None
        )
    );

    let inv = mk_turn(
        Some(400),
        Some("invalid_request"),
        "API Error: 400 unexpected tool_use_id",
    );
    assert!(
        inv.model_error()
            && mk_turn(Some(404), None, "404").model_error()
            && !mk_turn(Some(529), Some("overloaded"), "529").model_error()
    );
    assert_eq!(
        (
            Cause::ModelError.name(),
            Cause::ModelError.path(),
            refused(std::slice::from_ref(&inv), 0, 0, Some(90)),
            refused(std::slice::from_ref(&inv), 60, 0, None)
        ),
        ("model_error", Path::Final, Some(&inv), None)
    );
    assert_eq!(
        classify(&Facts {
            model_error: Some(&inv),
            ..facts_of(Some(&clean))
        }),
        Cause::ModelError
    );
}

#[test]
fn stops_prompts_and_reassigned_away_contract() {
    let disp = crate::dispatch::DISPATCHER;
    let cstop = mk_stop(disp, "cancel-stop-63-exec_482", 1);
    assert!(
        cstop.cancelled_task()
            && !mk_stop(disp, "restart-18-1-stop", 1).cancelled_task()
            && !mk_stop("bb-person", "cancel-stop-63-exec_482", 1).cancelled_task()
    );
    assert_eq!(
        (
            stopped_path(Cause::Stopped, true, true, 0).0,
            stopped_path(Cause::Stopped, true, false, 0).0,
            stopped_path(Cause::Stopped, true, true, RESUME_ATTEMPTS).0,
            stopped_path(Cause::Stopped, false, true, 0).0
        ),
        (Path::Resume, Path::Handoff, Path::Handoff, Path::Final)
    );
    let failed_c = Stop {
        succeeded: Some(false),
        error: Some("err".into()),
        ..cstop.clone()
    };
    let retry_c = mk_stop(disp, "stop-exec_482-retry-1", 2);
    assert_eq!(
        stop_fact(
            &[failed_c, retry_c.clone()],
            "s",
            &crate::deliver::Work::default(),
        ),
        Some(StopFact {
            stop: &retry_c,
            kind: StopKind::CancelledTask
        })
    );

    let mut work = moved_work();
    let rs = mk_stop(disp, "restart-7-1-stop", 40);
    let ra = mk_stop(disp, "reassign-8-stop", 41);
    assert_eq!(
        classify(&Facts {
            stop: stop_fact(std::slice::from_ref(&rs), "session_worker_a_7", &work),
            ..facts_of(Some(&mk_end(EndCause::Stopped, None, None)))
        }),
        Cause::Restarted
    );
    assert_eq!(
        classify(&Facts {
            stop: stop_fact(std::slice::from_ref(&ra), "session_worker_b_8", &work),
            ..facts_of(Some(&mk_end(EndCause::Stopped, None, None)))
        }),
        Cause::Reassigned
    );
    assert_eq!(
        stop_fact(
            std::slice::from_ref(&mk_stop("bb-person", "restart-7-1-stop", 43)),
            "session_worker_a_7",
            &work
        )
        .unwrap()
        .kind,
        StopKind::Other
    );
    assert!(
        kept(
            "agent_worker_b_8",
            "session_worker_b_8",
            &work,
            &BTreeMap::new()
        ) && reassigned_away("session_worker_b_8", &work)
            && !kept(
                "agent_worker_b_9",
                "session_worker_b_9",
                &work,
                &BTreeMap::new()
            )
    );
    for t in &mut work.tasks {
        t.remote_job = Some(format!("agent-0123456789ab-k{}", t.id));
    }
    assert!(
        !kept(
            "agent_worker_a_7",
            "session_worker_a_7",
            &work,
            &BTreeMap::new()
        ) && !reassigned_away("session_worker_b_8", &work)
    );
}

#[test]
fn interrupted_and_resume_prompts_contract() {
    let mk_int = |cause, ev: Value| Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Resume { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: ev,
    };
    let ci = mk_int(
        Cause::Stopped,
        json!({"principal":"spawn-dispatch","task_cancelled":true}),
    );
    assert!(
        ci.is_cancelled_stop()
            && One::input_text(&ci) == CANCELLED_REVIVAL
            && handoff_interruption(&ci, "").contains("Do not continue that task")
    );
    let cr = mk_int(Cause::Crashed, json!({"exit_code":1}));
    assert!(
        resume_prompt(crate::supervise::SUPERVISOR_SESSION, "exec_7", &cr, || {
            "\nCAP".into()
        })
        .ends_with("\nCAP")
    );
    assert_eq!(
        resume_prompt("session_worker_a_7", "exec_7", &cr, || panic!("no ledger")),
        resume_text_for("exec_7", &cr)
    );
}

#[test]
fn pending_facts_and_enospc_contract() {
    let clean = mk_end(EndCause::Exited, Some(0), None);
    let pst = mk_stop("bb-person", "bb-stop-1", 7);
    let ex = Execution {
        id: "exec_7".into(),
        engine: None,
        model_label: None,
        started_at_ms: 1_000,
        workspace: None,
        terminal_server: None,
        state: ExecutionState::Ended(clean),
    };
    let ts = vec![
        Turn {
            event_id: 50,
            ..mk_turn(Some(529), Some("overloaded"), "529")
        },
        Turn {
            event_id: 60,
            at_ms: 1_500,
            ..mk_turn(Some(529), Some("overloaded"), "529")
        },
    ];
    assert!(
        matches!(pending(&[], &ts, &[], &ex, &[], &[]), Some(Fact::Turn { turn, .. }) if turn.event_id == 50)
    );
    let r1 = Recorded::Interrupted(Interrupted {
        event_id: 10,
        at_ms: 1_000,
        cause: Cause::Crashed,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 50,
        evidence: Value::Null,
    });
    let r2 = Recorded::Interrupted(Interrupted {
        event_id: 11,
        at_ms: 1_000,
        cause: Cause::Crashed,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms: 1_000 }),
        attempt: 2,
        fact_event_id: 60,
        evidence: Value::Null,
    });
    let cl = Recorded::Cleared {
        event_id: 12,
        at_ms: 1_400,
    };
    assert!(
        matches!(pending(std::slice::from_ref(&r1), &ts, &[], &ex, &[], &[]), Some(Fact::Turn { turn, .. }) if turn.event_id == 60)
    );
    assert!(pending(&[r1.clone(), r2.clone()], &ts, &[], &ex, &[], &[]).is_none());
    assert!(
        matches!(pending(&[r1.clone(), r2.clone(), cl], &ts, &[], &ex, &[], &[]), Some(Fact::End(e)) if e.event_id == 90)
    );
    assert!(matches!(
        pending(std::slice::from_ref(&r1), &[], &[], &ex, &[pst], &[]),
        Some(Fact::End(_))
    ));
    let ho = Recorded::Interrupted(Interrupted {
        event_id: 10,
        at_ms: 1_000,
        cause: Cause::Crashed,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 50,
        evidence: Value::Null,
    });
    let ho_stop = Sent {
        key: "recover-exec_7-1-stop".into(),
        created_at_ms: 1,
        outcome: SentOutcome::Succeeded { finished_at_ms: 2 },
    };
    assert!(pending(&[ho], &[], &[], &ex, &[], &[ho_stop]).is_none());
    let tf = ToolFailure {
        event_id: 55,
        at_ms: 1_000,
        text: "Disk full: ENOSPC".into(),
    };
    assert_eq!(
        (
            tf.cause(),
            ToolFailure {
                event_id: 56,
                at_ms: 1_100,
                text: "exit 1".into()
            }
            .cause()
        ),
        (Some(Cause::DiskFull), None)
    );
    assert!(matches!(
        pending(&[], &ts[1..], std::slice::from_ref(&tf), &ex, &[], &[]),
        Some(Fact::Tool {
            cause: Cause::DiskFull,
            ..
        })
    ));
}

#[test]
fn auth_handoff_schedule_and_settings_contract_matrix() {
    let cfg = Config::default();
    assert_eq!(
        (
            cfg.resume_backoff,
            cfg.model_backoff,
            cfg.auth_retry,
            cfg.probe,
            cfg.model_retries
        ),
        (10_000, 60_000, 1_800_000, 10_000, 3)
    );
    assert_eq!(
        (model_retries(None), model_retries(Some(" 20 "))),
        (Ok(3), Ok(20))
    );
    for bad in ["0", "21", "-1", "two", ""] {
        assert!(
            model_retries(Some(bad))
                .unwrap_err()
                .contains("SPAWN_RECOVER_MODEL_RETRIES")
        );
    }

    let lu = |ps: &'static [(&'static str, &'static str)]| {
        move |n: &str| {
            ps.iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_string())
        }
    };
    assert_eq!(
        resolve_credentials_path(lu(&[
            ("HOME", "/h"),
            ("CLAUDE_CONFIG_DIR", "/c"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "/f/")
        ]))
        .as_deref(),
        Some("/f/.credentials.json")
    );
    assert_eq!(
        resolve_credentials_path(lu(&[
            ("HOME", "/h"),
            ("CLAUDE_CONFIG_DIR", "/c"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "")
        ]))
        .as_deref(),
        Some("/c/.credentials.json")
    );
    assert_eq!(
        resolve_credentials_path(lu(&[("HOME", "/h")])).as_deref(),
        Some("/h/.local/state/spawn/claude-config/.credentials.json")
    );
    assert_eq!(
        resolve_credentials_path(lu(&[
            ("HOME", "/h"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "inherit")
        ]))
        .as_deref(),
        Some("/h/.claude/.credentials.json")
    );
    assert_eq!(resolve_credentials_path(lu(&[])), None);
}

#[test]
fn auth_retry_and_handoff_plan_contract() {
    let cfg = Config::default();
    assert_eq!(
        (
            auth_retry_action(true, false, RESUME_ATTEMPTS),
            auth_retry_action(false, true, 0),
            auth_retry_action(false, false, 0),
            auth_retry_action(false, true, RESUME_ATTEMPTS)
        ),
        (
            AuthRetry::Input,
            AuthRetry::Resume,
            AuthRetry::Handoff,
            AuthRetry::Handoff
        )
    );
    let auth_last = Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause: Cause::ModelAuth,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms: 1_801_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: Value::Null,
    };
    let chk_start = |p: PlannedCommand,
                     k: &str,
                     eng: &str,
                     ml: Option<&str>,
                     pr: &str,
                     ch: Option<&str>| {
        assert_eq!(p.key, k);
        assert!(
            matches!(p.action, CommandAction::Start { ref engine, ref prompt, ref charter, ref model_label, .. } if engine == eng && prompt == pr && charter.as_deref() == ch && model_label.as_deref() == ml)
        );
    };
    let due1 = auth_retry_due(&cfg, auth_last.at_ms, None);
    let agy_env = RevivalEnv {
        execution_id: "exec_7",
        engine: Some("agy"),
        model_label: Some("neon"),
        commands: &[],
        config: &cfg,
        now_ms: due1,
        live: false,
    };
    let RevivalPlan::Submit(p) = plan_auth_retry(
        &agy_env,
        &auth_last,
        false,
        0,
        || "r".into(),
        || ("ah".into(), Some("c1".into())),
    ) else {
        panic!("submit")
    };
    chk_start(
        *p,
        "recover-exec_7-1",
        "agy",
        Some("neon"),
        "ah",
        Some("c1"),
    );
    let def_env = RevivalEnv {
        engine: None,
        model_label: Some("ignored"),
        ..agy_env
    };
    let RevivalPlan::Submit(p) = plan_auth_retry(
        &def_env,
        &auth_last,
        false,
        0,
        || "r".into(),
        || ("dh".into(), None),
    ) else {
        panic!("def")
    };
    chk_start(*p, "recover-exec_7-1", ENGINE, None, "dh", None);
}

fn assert_planned_start(
    p: &PlannedCommand,
    k: &str,
    eng: &str,
    ml: Option<&str>,
    pr: &str,
    ch: Option<&str>,
) {
    assert_eq!(p.key, k);
    assert!(
        matches!(p.action, CommandAction::Start { ref engine, ref prompt, ref charter, ref model_label, .. } if engine == eng && prompt == pr && charter.as_deref() == ch && model_label.as_deref() == ml)
    );
}

#[test]
fn auth_retry_backoff_and_credentials_contract() {
    let cfg = Config::default();
    let auth_last = Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause: Cause::ModelAuth,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms: 1_801_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: Value::Null,
    };
    let due1 = auth_retry_due(&cfg, auth_last.at_ms, None);
    let def_env = RevivalEnv {
        execution_id: "exec_7",
        engine: None,
        model_label: Some("ignored"),
        commands: &[],
        config: &cfg,
        now_ms: due1,
        live: false,
    };

    let failed1 = vec![Sent {
        key: "recover-exec_7-1".into(),
        created_at_ms: 1_801_000,
        outcome: SentOutcome::Failed {
            finished_at_ms: 1_802_000,
        },
    }];
    let r1_due = resume_due(cfg.resume_backoff, 1, Some(1_802_000), 1_802_000);
    let e_r1 = RevivalEnv {
        commands: &failed1,
        now_ms: r1_due,
        ..def_env
    };
    let RevivalPlan::Submit(p) = plan_auth_retry(
        &e_r1,
        &auth_last,
        true,
        RESUME_ATTEMPTS,
        || "r".into(),
        || ("r1".into(), Some("c2".into())),
    ) else {
        panic!("r1")
    };
    assert_planned_start(&p, "recover-exec_7-1-r1", ENGINE, None, "r1", Some("c2"));
    let pend_r1 = vec![
        failed1[0].clone(),
        Sent {
            key: "recover-exec_7-1-r1".into(),
            created_at_ms: 1_822_000,
            outcome: SentOutcome::Pending,
        },
    ];
    assert!(matches!(
        plan_auth_retry(
            &RevivalEnv {
                commands: &pend_r1,
                now_ms: 2_000_000,
                ..def_env
            },
            &auth_last,
            false,
            0,
            || "r".into(),
            || ("x".into(), None)
        ),
        RevivalPlan::Idle
    ));
    let fail_r1 = vec![
        failed1[0].clone(),
        Sent {
            key: "recover-exec_7-1-r1".into(),
            created_at_ms: 1_822_000,
            outcome: SentOutcome::Failed {
                finished_at_ms: 1_825_000,
            },
        },
    ];
    let r2_due = resume_due(cfg.resume_backoff, 2, Some(1_825_000), 1_825_000);
    let RevivalPlan::Submit(p) = plan_auth_retry(
        &RevivalEnv {
            commands: &fail_r1,
            now_ms: r2_due,
            ..def_env
        },
        &auth_last,
        false,
        0,
        || "r".into(),
        || ("r2".into(), None),
    ) else {
        panic!("r2")
    };
    assert_planned_start(&p, "recover-exec_7-1-r2", ENGINE, None, "r2", None);
}

#[test]
fn handoff_plan_and_credentials_read_contract() {
    let cfg = Config::default();
    let agy_env = RevivalEnv {
        execution_id: "exec_7",
        engine: Some("agy"),
        model_label: Some("neon"),
        commands: &[],
        config: &cfg,
        now_ms: 1_000,
        live: false,
    };
    let ho_rec = Interrupted {
        event_id: 2,
        at_ms: 1_000,
        cause: Cause::ContextExhausted,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: Value::Null,
    };
    let RevivalPlan::Submit(p) =
        plan_handoff(&agy_env, &ho_rec, || ("ih".into(), Some("ca".into())))
    else {
        panic!("ih")
    };
    assert_eq!(p.key, "recover-exec_7-1");
    assert!(matches!(
        p.action,
        CommandAction::Start {
            ref engine,
            ref prompt,
            ref charter,
            ref model_label,
            ..
        } if engine == "agy"
            && prompt == "ih"
            && charter.as_deref() == Some("ca")
            && model_label.as_deref() == Some("neon")
    ));

    let cred_p = std::env::temp_dir().join(format!("spawn-rec-cred-{}", std::process::id()));
    let cs = cred_p.to_string_lossy().into_owned();
    std::fs::write(&cred_p, b"{}").unwrap();
    let c0 = Credentials::read(&cs).unwrap();
    assert_eq!(Credentials::read(&cs).as_ref(), Some(&c0));
    std::fs::write(&cred_p, b"{\"new\":1}").unwrap();
    assert_ne!(Credentials::read(&cs).unwrap(), c0);
    let _ = std::fs::remove_file(&cred_p);
}

#[test]
fn schedule_math_and_floor_contract() {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    assert_eq!(
        (
            resume_due(10_000, 0, None, 5_000),
            resume_due(10_000, 1, Some(1_000), 0),
            resume_due(10_000, 500, Some(0), 0)
        ),
        (5_000, 21_000, 640_000)
    );
    assert_eq!(
        (
            model_due(60_000, 1, 0, None),
            model_due(60_000, 9, 0, None),
            model_due(60_000, 1, 0, Some(900_000))
        ),
        (60_000, 240_000, 900_000)
    );
    assert!(
        resume_failed(Some(3_000), false)
            && !resume_failed(Some(3_000), true)
            && !resume_failed(Some(90_000), false)
            && !resume_failed(None, false)
    );
    assert_eq!(
        (
            way(Cause::Crashed, true, 0).0,
            way(Cause::Crashed, true, 3).0,
            way(Cause::Crashed, false, 0).0,
            way(Cause::ModelUnavailable, true, 0).0,
            way(Cause::Stopped, true, 0).0
        ),
        (
            Path::Resume,
            Path::Handoff,
            Path::Handoff,
            Path::Wait,
            Path::Final
        )
    );
    assert!(
        !disk_cleared(99, 100)
            && disk_cleared(100, 100)
            && key("exec_7", 1) == "recover-exec_7-1"
            && key("exec_7", 1) != key("exec_77", 1)
    );
    assert!(
        !counts_as_failure(&[format!("{}: closed", spawn_core::port::UNREACHABLE)])
            && counts_as_failure(&["storage backend failure: err".into()])
    );
    let mk_ex = |id: &str, k: &str, pr: bool, c: Option<Cause>| Executed {
        id: id.into(),
        started_at_ms: 0,
        ended_at_ms: Some(5_000),
        progress: pr,
        key: k.into(),
        last_cause: c,
    };
    let chain = [
        mk_ex("e1", "dispatch-7", false, Some(Cause::ModelUnavailable)),
        mk_ex("e2", "recover-e1-1", false, Some(Cause::ModelUnavailable)),
        mk_ex(
            "e3",
            "recover-e2-1-r1",
            false,
            Some(Cause::ModelUnavailable),
        ),
    ];
    assert_eq!(
        (
            model_resumes(&chain, "e1"),
            model_resumes(&chain, "e3"),
            model_resumes(
                &[
                    mk_ex("e1", "d", false, Some(Cause::ModelUnavailable)),
                    mk_ex("e2", "recover-e1-1", true, Some(Cause::ModelUnavailable)),
                    mk_ex("e3", "recover-e2-1", false, Some(Cause::ModelUnavailable))
                ],
                "e3"
            )
        ),
        (0, 2, 1)
    );
    let th = crate::disk::Thresholds {
        warn: 20 * GIB,
        floor: 2 * GIB,
    };
    assert_eq!(
        (
            effective_floor_bytes(th, Some(480 * MIB)),
            effective_floor_bytes(th, Some(100 * MIB)),
            effective_floor_bytes(th, Some(32 * MIB)),
            effective_floor_bytes(th, Some(500 * GIB)),
            effective_floor_bytes(th, None)
        ),
        (48 * MIB, 16 * MIB, 8 * MIB, 2 * GIB, 2 * GIB)
    );
}

#[test]
fn boundaries_legacy_shapes_and_pass_rows_contract_matrix() {
    // 1. Execution / FactsRow / Recorded / Sent / Executed / StopAction / LoopStart boundary validation.
    let live: Execution = serde_json::from_value(
        json!({"id":"e7","started_at_ms":1000,"terminal_server":{"pid":812,"started_at_ms":2000}}),
    )
    .unwrap();
    assert!(
        live.is_live()
            && live.terminal_server
                == Some(TerminalServer {
                    pid: 812,
                    started_at_ms: 2000
                })
    );
    for bad in [
        json!({"id":"e1","started_at_ms":1,"cause":"exited"}),
        json!({"id":"e1","started_at_ms":1,"ended_at_ms":2,"cause":"bogus","end_event_id":9}),
        json!({"id":"e1","started_at_ms":1,"ended_at_ms":2,"cause":"exited","end_event_id":0}),
    ] {
        assert!(serde_json::from_value::<Execution>(bad).is_err());
    }
    assert!(
        serde_json::from_value::<FactsRow>(
            json!({"session_id":"s","agent_id":"a","execution":null})
        )
        .unwrap()
        .execution
        .is_none()
    );
    assert!(serde_json::from_value::<FactsRow>(json!({"session_id":"s","agent_id":"a","execution":{"id":"e1","started_at_ms":1,"ended_at_ms":2}})).is_err());

    let cleared: Recorded = serde_json::from_value(json!({"event_id":11,"at_ms":600,"record":{"type":"execution.cleared","cause":"disk_full","waited_ms":100}})).unwrap();
    assert_eq!(
        cleared,
        Recorded::Cleared {
            event_id: 11,
            at_ms: 600
        }
    );
    for bad_rec in [
        json!({"type":"execution.interrupted","cause":"stopped","path":"final","attempt":1,"due_ms":1000}),
        json!({"type":"execution.interrupted","cause":"crashed","path":"resume","attempt":0,"due_ms":1000}),
        json!({"type":"execution.interrupted","cause":"bogus","path":"final","attempt":1}),
        json!({"type":"host.disk"}),
    ] {
        assert!(
            serde_json::from_value::<Recorded>(json!({"event_id":1,"at_ms":1000,"record":bad_rec}))
                .is_err()
        );
    }
    assert_eq!(
        serde_json::from_value::<Sent>(
            json!({"key":"k","created_at_ms":1,"finished_at_ms":2,"succeeded":null})
        )
        .unwrap()
        .outcome,
        SentOutcome::Cancelled { finished_at_ms: 2 }
    );
    assert!(
        serde_json::from_value::<Sent>(
            json!({"key":"k","created_at_ms":1,"finished_at_ms":null,"succeeded":true})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<Executed>(
            json!({"id":"e1","started_at_ms":1,"ended_at_ms":null,"duration_ms":400})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<Stop>(
            json!({"command_id":1,"principal":"h","key":"k","action":"input"})
        )
        .is_err()
    );

    // 2. Historical 2026-11-08 memory_limit & legacy non-final due_ms: null decode cleanly.
    let leg: Execution = serde_json::from_value(json!({"id":"e1436","started_at_ms":1,"ended_at_ms":2,"cause":"memory_limit","signal":9,"end_event_id":77})).unwrap();
    assert_eq!(
        (leg.end().unwrap().cause, classify(&facts_of(leg.end()))),
        (RecordedEndCause::MemoryLimit, Cause::Crashed)
    );
    let leg_rec: Recorded = serde_json::from_value(json!({"event_id":88,"at_ms":2,"record":{"type":"execution.interrupted","cause":"memory_limit","path":"handoff","attempt":1,"due_ms":null}})).unwrap();
    assert!(
        matches!(leg_rec, Recorded::Interrupted(i) if i.effective_path() == Path::Handoff && i.due_ms().is_none())
    );
}

#[test]
fn recovery_schedule_and_pass_rows_contract() {
    let mut st = Recovery::new();
    assert_eq!(
        (st.next_due(10_000, 1_000), st.earlier_boot_id()),
        (None, None)
    );
    st.open_waits = true;
    assert_eq!(st.next_due(2_000, 1_000_000), Some(1_002_000));
    st.open_waits = false;
    st.pending_due = Some(4_000);
    assert_eq!(st.next_due(10_000, 2_000), Some(4_000));
    st.pending_due = None;
    st.failed(1_000, "db down");
    assert!(st.outage_pending() && st.next_due(10_000, 2_000) == Some(2_000));
    st.start = LoopStart::Recorded {
        earlier_boot_id: Some("boot-1".into()),
    };
    assert_eq!(st.earlier_boot_id(), Some("boot-1"));

    let (mut lines, mut visited) = (Vec::new(), Vec::new());
    let ok = visit_pass_rows(
        vec![
            (
                "h1".into(),
                Ok(
                    json!({"session_id":"h1","agent_id":"a1","execution":{"id":"e1","started_at_ms":1}}),
                ),
            ),
            (
                "bad".into(),
                Ok(
                    json!({"session_id":"bad","agent_id":"ab","execution":{"id":"eb","started_at_ms":1,"ended_at_ms":2,"cause":"sk-live-secret","end_event_id":5}}),
                ),
            ),
            (
                "h2".into(),
                Ok(
                    json!({"session_id":"h2","agent_id":"a2","execution":{"id":"e2","started_at_ms":1}}),
                ),
            ),
        ],
        &mut lines,
        |r| {
            visited.push(r.session_id.clone());
            Ok(vec![r.session_id.clone()])
        },
    );
    assert_eq!((ok, visited), (Ok(()), vec!["h1".into(), "h2".into()]));
    assert!(lines[1].contains("bad") && !lines[1].contains("sk-live-secret"));
    assert_eq!(
        visit_pass_rows(
            vec![("s1".into(), Err("conn refused".into()))],
            &mut Vec::new(),
            |_| Ok(vec![])
        ),
        Err("conn refused".into())
    );
}

#[test]
fn pending_deduplicates_repeated_context_overflow_turns_while_handoff_stop_in_flight() {
    for (kind, text) in [
        (
            "invalid_request",
            "API Error: 400 This model's maximum context length is 1048576 tokens. However, you requested 1065591 tokens (937591 in the messages, 128000 in the completion)",
        ),
        ("context_length_exceeded", "request rejected"),
        (
            "invalid_request",
            "request exceeds the context window limit",
        ),
    ] {
        let t = Turn {
            event_id: 1,
            at_ms: 1_000,
            status: Some(400),
            error_kind: Some(kind.into()),
            text: text.into(),
        };
        assert_eq!(t.cause(), Some(Cause::ContextExhausted));
    }
    let records = vec![Recorded::Interrupted(Interrupted {
        event_id: 10,
        at_ms: 1_000,
        cause: Cause::ContextExhausted,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 50,
        evidence: Value::Null,
    })];
    let turns = vec![
        Turn {
            event_id: 50,
            at_ms: 1_000,
            status: Some(400),
            error_kind: Some("invalid_request".into()),
            text: "maximum context length is 1048576 tokens".into(),
        },
        Turn {
            event_id: 51,
            at_ms: 1_500,
            status: Some(400),
            error_kind: Some("invalid_request".into()),
            text: "maximum context length is 1048576 tokens".into(),
        },
    ];
    let exec = Execution {
        id: "exec_9".into(),
        engine: None,
        model_label: None,
        started_at_ms: 100,
        workspace: None,
        terminal_server: None,
        state: ExecutionState::Running,
    };
    let cmds = vec![Sent {
        key: "recover-exec_9-1-stop".into(),
        created_at_ms: 1_100,
        outcome: SentOutcome::Pending,
    }];
    assert!(pending(&records, &turns, &[], &exec, &[], &cmds).is_none());
}
