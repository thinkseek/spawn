#![cfg(test)]

//! Contract matrices for worker start/resume, start hooks, revivals, engines, restart/reassign, pause/unpause, not-ready streaks, and prompt hygiene.

use std::collections::BTreeSet;

use serde_json::json;
use spawn_core::command::{Claimed, CommandAction, Submission};
use spawn_core::coord::{Canonical, FileLockLease, LeaseMode, LeasePath, RepoPath, Text};
use spawn_core::event::ModelProfile;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::{CommandQueue, StartWorkspaceHook};
use spawn_postgres::HeldContract;

use super::super::REPORT;
use super::super::attempts::delivered;
use super::super::before_send::text_of;
use super::super::binding::{Launched, delivered_task, launched, under_held_contract};
use super::super::cancel::cancel_notice;
use super::super::context_files::referenced;
use super::super::engines::{EngineReady, Engines, Runs, delivery_runs};
use super::super::news::{News, news_items};
use super::super::orders::next_up;
use super::super::pause::{PausedMission, PausedWorker};
use super::super::prompts::{
    CREDENTIALS_LINE, PROCESSES_LINE, report_contract, restart_prompt, task_prompt, typed,
};
use super::super::rows::{Restart, TaskRow};
use super::super::start_hook::context_start_hook;
use super::super::status::delivery_status;
use super::super::stub::{CONTRACT_FILE, HANDOFF, STUB_CAP, binding, claimed_binding, record_file};
use super::super::waits::{
    DELIVERY_RETRIES, NOT_READY_RETRY_MS, Waits, not_ready_streak_diagnostic, parse_not_ready_ms,
};
use super::super::work::{Work, duplicate_in_flight};
use super::{
    Db, Scratch, cancelled, cas_store, contract_in, contracted, failed_switch, held, orders, pass,
    sent, start_action, stored, task, with, work, worker,
};
use crate::coord_store::cas::ContextCas;
use crate::dispatch::{DISPATCHER, Facts, Sent, Why};
use crate::recover::RECOVERER;

const REPO: &str = "/tmp/spawn-hook-repo";
const TRUSTED: &[&str] = &[DISPATCHER, RECOVERER];

#[test]
fn start_resume_profile_wave_leasing_and_prompt_hygiene_contract() {
    // 1. Resident resume vs ephemeral start, model profile switching, one-in-flight, revision priority, remote skip, gated retention
    assert!(matches!(
        orders(
            &work(vec![task(4, TaskState::Assigned, "resident")]),
            &[worker(false, false)]
        )[0]
        .action,
        CommandAction::Resume {
            model: Some(ModelProfile::Default),
            ..
        }
    ));
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    };
    assert!(matches!(
        orders(&work(vec![cheap.clone()]), &[])[0].action,
        CommandAction::Start {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
    assert!(orders(&work(vec![cheap.clone()]), &[worker(true, false)]).is_empty());
    assert_eq!(
        orders(&work(vec![cheap.clone()]), &[worker(true, true)])[0].key,
        "switch-model-4-0"
    );
    assert!(matches!(
        orders(
            &work(vec![cheap]),
            &[Facts {
                model: ModelProfile::Cheap,
                ..worker(true, true)
            }]
        )[0]
        .action,
        CommandAction::Input { .. }
    ));

    assert!(
        orders(
            &work(vec![
                task(3, TaskState::Delivered, "resident"),
                task(4, TaskState::Assigned, "resident")
            ]),
            &[worker(true, true)]
        )
        .is_empty()
    );
    assert_eq!(
        orders(
            &work(vec![
                task(4, TaskState::Assigned, "resident"),
                task(5, TaskState::Assigned, "resident")
            ]),
            &[worker(true, true)]
        )[0]
        .task,
        Some(4)
    );
    assert!(
        orders(
            &work(vec![
                task(3, TaskState::Reported, "resident"),
                task(4, TaskState::Assigned, "resident")
            ]),
            &[worker(true, true)]
        )
        .is_empty()
    );

    let mut rev = task(3, TaskState::Revise, "resident");
    rev.revisions = 1;
    let rev_ord = orders(
        &work(vec![rev.clone(), task(4, TaskState::Assigned, "resident")]),
        &[worker(true, true)],
    );
    assert_eq!(
        (rev_ord[0].task, rev_ord[0].key.as_str()),
        (Some(3), "deliver-3-1")
    );
    assert!(
        matches!(&rev_ord[0].action, CommandAction::Input { text, .. } if text.starts_with("[Review of your report on task #3") && text.contains("tests fail"))
    );
    rev.remote_job = Some("agent-0123456789ab-k3x9q2ma".into());
    assert!(orders(&work(vec![rev]), &[worker(true, true)]).is_empty());
}

#[test]
fn ephemeral_retirement_and_gated_retention_contract() {
    let mut eph = task(4, TaskState::Accepted, "ephemeral");
    eph.resident = None;
    assert_eq!(
        orders(&work(vec![eph.clone()]), &[worker(true, true)])[0].action,
        CommandAction::Stop {}
    );
    assert!(
        orders(
            &work(vec![task(5, TaskState::Accepted, "resident")]),
            &[worker(true, true)]
        )
        .is_empty()
    );
    eph.gated = true;
    assert!(
        orders(
            &work(vec![eph.clone(), task(6, TaskState::Assigned, "ephemeral")]),
            &[worker(true, true)]
        )
        .is_empty()
    );
    eph.state = TaskState::Landed;
    assert_eq!(
        orders(&work(vec![eph]), &[worker(true, true)])[0].action,
        CommandAction::Stop {}
    );
}

#[test]
fn digest_news_and_wave_lease_fencing_contract() {
    // 2. Digest items & wave-0 lease conflict fencing (exclusive collides, shared runs parallel)
    let news: News = serde_json::from_value(json!({
        "missions": [{"id": 2, "text": "Ship", "origin": "human"}],
        "reports": [{"id": 7, "mission_id": 2, "kind": "ephemeral", "revisions": 1, "session_id": "s7", "report": "## Outcome\ndone"}],
        "approved": [{"name": "core"}],
        "human": [{"command_id": 40, "session_id": "s7", "text": "use eu"}],
    })).unwrap();
    let items = news_items(
        &Work {
            news,
            ..Work::default()
        },
        &[],
    );
    assert_eq!(
        items.iter().map(|i| i.why).collect::<Vec<_>>(),
        [Why::Mission, Why::Report, Why::Approved, Why::Human]
    );
    assert_eq!(items[1].tag(), "s7 report-7-1");

    let leased = |id: i64, state: TaskState, path: &str, mode: LeaseMode| -> TaskRow {
        let mut h = held(id, None);
        h.contract.leases = [FileLockLease {
            path: LeasePath::Dir(RepoPath::new(path).unwrap()),
            mode,
        }]
        .into();
        h.digest = h.contract.digest().unwrap();
        let mut r = task(id, state, "ephemeral");
        r.session_id = format!("s{id}");
        r.agent_id = format!("a{id}");
        r.contract = Some(h);
        r
    };
    let f0 = next_up(&work(vec![
        leased(
            10,
            TaskState::Assigned,
            "crates/shared",
            LeaseMode::Exclusive,
        ),
        leased(
            11,
            TaskState::Assigned,
            "crates/shared/sub",
            LeaseMode::Exclusive,
        ),
        leased(
            12,
            TaskState::Assigned,
            "crates/disjoint",
            LeaseMode::Exclusive,
        ),
    ]));
    assert!(f0.contains(&10) && !f0.contains(&11) && f0.contains(&12));
    let f1 = next_up(&work(vec![
        leased(
            10,
            TaskState::Delivered,
            "crates/shared",
            LeaseMode::Exclusive,
        ),
        leased(
            11,
            TaskState::Assigned,
            "crates/shared/sub",
            LeaseMode::Exclusive,
        ),
        leased(
            12,
            TaskState::Assigned,
            "crates/disjoint",
            LeaseMode::Exclusive,
        ),
    ]));
    assert!(!f1.contains(&11) && f1.contains(&12));
    let fs = next_up(&work(vec![
        leased(20, TaskState::Assigned, "docs/spec", LeaseMode::Shared),
        leased(21, TaskState::Assigned, "docs/spec", LeaseMode::Shared),
    ]));
    assert!(fs.contains(&20) && fs.contains(&21));
}

#[test]
fn prompt_contract_and_destructive_literal_hygiene_contract() {
    // 3. Prompt contracts (report contract, credentials/processes ordering, ephemeral no-charter, zero destructive literals across static prompt sources)
    let rc = report_contract();
    assert!(
        rc.contains("draft anywhere else")
            && rc.contains("an Outcome that says draft or in progress is not taken")
    );
    let res_t = task(9, TaskState::Assigned, "resident");
    let mut eph_t = task(10, TaskState::Assigned, "ephemeral");
    eph_t.resident = None;
    eph_t.charter = None;
    for p in [task_prompt(&res_t), task_prompt(&eph_t), typed(&res_t)] {
        let c_idx = p.find(CREDENTIALS_LINE).unwrap();
        assert!(
            p.contains(PROCESSES_LINE)
                && p.find("brief ").unwrap() < c_idx
                && c_idx < p.find(&rc).unwrap()
        );
    }
    assert!(
        !typed(&task(9, TaskState::Revise, "resident")).contains(CREDENTIALS_LINE)
            && task_prompt(&eph_t).contains("started for one task")
    );
    for (name, src) in [
        ("deliver/prompts.rs", include_str!("../prompts.rs")),
        (
            "recover/prompts.rs",
            include_str!("../../recover/prompts.rs"),
        ),
        (
            "bridge/prompting.rs",
            include_str!("../../../../spawn-core/src/bridge/prompting.rs"),
        ),
        (
            "objectives/frontier.rs",
            include_str!("../../objectives/frontier.rs"),
        ),
        ("agent_jobs.rs", include_str!("../../agent_jobs.rs")),
    ] {
        let low = src.to_lowercase();
        for bad in [
            "rm -rf",
            "git reset --hard",
            "git push --force",
            "git push -f",
            "drop table",
        ] {
            assert!(!low.contains(bad), "{name} contains {bad:?}");
        }
        assert!(
            !low.lines().any(|l| l
                .split(|c: char| c.is_whitespace() || "|;&".contains(c))
                .any(|w| w == "curl" || w == "wget")
                && l.rsplit('|')
                    .next()
                    .and_then(|t| t.split_whitespace().next())
                    .is_some_and(|w| matches!(w, "sh" | "bash" | "sudo" | "dash" | "zsh"))),
            "{name} pipes download to shell"
        );
    }
}

fn agy_task(id: i64, kind: &str, label: &str) -> TaskRow {
    TaskRow {
        preset_id: Some("agy-flash".into()),
        preset_engine: Some("agy".into()),
        preset_model_label: Some(label.into()),
        ..task(id, TaskState::Assigned, kind)
    }
}

fn agy_ready(known: &[&str]) -> Engines {
    let mut e = Engines {
        probed: true,
        ..Engines::default()
    };
    e.ready.insert(
        "agy".into(),
        EngineReady {
            known: Some(known.iter().map(|s| (*s).into()).collect()),
            default_label: None,
        },
    );
    e
}

#[test]
fn engines_restart_pause_and_not_ready_duplicate_brief_contract() {
    // 1. Engine selection, unavailable escalation, ephemeral engine/label switch, resident sticky, model switch lifecycle
    let w_agy = Work {
        engines: agy_ready(&["gemini-3.8-flash-low"]),
        ..work(vec![agy_task(4, "ephemeral", "gemini-3.8-flash-low")])
    };
    assert!(
        matches!(&orders(&w_agy, &[])[0].action, CommandAction::Start { engine, model_label: Some(l), .. } if engine == "agy" && l == "gemini-3.8-flash-low")
    );
    let mut def_agy = agy_ready(&["gemini-3.8-flash-low"]);
    def_agy.default_engine = Some("agy".into());
    def_agy.default_model_label = Some("gemini-3.8-flash-low".into());
    assert_eq!(
        serde_json::to_value(
            &orders(
                &Work {
                    engines: def_agy,
                    ..work(vec![task(6, TaskState::Assigned, "ephemeral")])
                },
                &[]
            )[0]
            .action
        )
        .unwrap()["engine"],
        "agy"
    );

    for (eng, expect_esc) in [
        (Engines::default(), false),
        (
            Engines {
                probed: true,
                ..Engines::default()
            },
            true,
        ),
        (agy_ready(&["gemini-3.8-pro"]), true),
    ] {
        let w = Work {
            engines: eng,
            ..work(vec![agy_task(4, "ephemeral", "gemini-3.8-flash-low")])
        };
        assert!(orders(&w, &[]).is_empty());
        assert_eq!(
            news_items(&w, &[])
                .iter()
                .any(|i| i.why == Why::EngineUnavailable),
            expect_esc
        );
    }
    assert_eq!(
        orders(&w_agy, &[worker(true, true)])[0].key,
        "switch-engine-4-0"
    );
    assert!(
        matches!(&orders(&w_agy, &[worker(false, false)])[0].action, CommandAction::Start { engine, .. } if engine == "agy")
    );
    let on_agy = Facts {
        engine: Some("agy".into()),
        model_label: Some("gemini-3.8-flash-low".into()),
        ..worker(false, false)
    };
    assert!(matches!(
        orders(&w_agy, &[on_agy])[0].action,
        CommandAction::Resume { .. }
    ));
    assert!(matches!(
        orders(
            &Work {
                engines: agy_ready(&["gemini-3.8-flash-low"]),
                ..work(vec![agy_task(4, "resident", "gemini-3.8-flash-low")])
            },
            &[worker(true, true)]
        )[0]
        .action,
        CommandAction::Input { .. }
    ));
}

#[test]
fn local_claude_preset_preserves_model_label_and_switches_ephemeral_worker() {
    let claude_kimi = TaskRow {
        preset_id: Some("kimi-k3-flash".into()),
        preset_engine: Some("claude".into()),
        preset_model_label: Some("passthrough/kimi-k3-2-flash-261221".into()),
        ..task(5, TaskState::Assigned, "ephemeral")
    };
    let w_kimi = work(vec![claude_kimi]);
    assert!(matches!(
        &orders(&w_kimi, &[])[0].action,
        CommandAction::Start {
            engine,
            model_label: Some(l),
            ..
        } if engine == "claude" && l == "passthrough/kimi-k3-2-flash-261221"
    ));
    let on_other_claude = Facts {
        engine: Some("claude".into()),
        model_label: Some("passthrough/deepseek-v4-1-flash-261214".into()),
        ..worker(true, true)
    };
    assert_eq!(
        orders(&w_kimi, &[on_other_claude])[0].key,
        "switch-engine-5-0"
    );
    let on_same_claude = Facts {
        engine: Some("claude".into()),
        model_label: Some("passthrough/kimi-k3-2-flash-261221".into()),
        ..worker(false, false)
    };
    assert!(matches!(
        orders(&w_kimi, &[on_same_claude])[0].action,
        CommandAction::Resume { .. }
    ));
}

#[test]
fn engine_revision_delivery_and_cheap_profile_resumed_contract() {
    let mut rev_e = agy_ready(&["gemini-3.8-pro"]);
    rev_e.ready.get_mut("agy").unwrap().default_label = Some("gemini-3.8-flash-low".into());
    let rev_t = TaskRow {
        state: TaskState::Revise,
        revisions: 1,
        ..agy_task(4, "ephemeral", "gemini-3.8-pro")
    };
    assert_eq!(
        delivery_runs(
            &rev_t,
            Some(&Facts {
                engine: Some("agy".into()),
                model_label: Some("gemini-3.8-pro".into()),
                ..worker(false, false)
            }),
            &rev_e
        ),
        Runs::On("agy".into(), Some("gemini-3.8-pro".into()))
    );

    let mut resumed_m = worker(true, false);
    resumed_m
        .dispatched
        .push(sent(11, "deliver-4-0", 200, None));
    assert_eq!(
        delivered(
            &work(vec![TaskRow {
                model: ModelProfile::Cheap,
                ..task(4, TaskState::Assigned, "resident")
            }]),
            &[resumed_m]
        ),
        vec![(4, 11)]
    );
}

#[test]
fn restart_reassign_and_backoff_contract() {
    // 2. Restart stop -> wait recovery -> resume once; remote task ignored; reassign waits unless stop spent; backoff caps at 60s
    let restarted = |ex: Option<&str>| TaskRow {
        restart: Some(Restart {
            n: 1,
            execution_id: ex.map(str::to_string),
            by: Some("human".into()),
            reason: Some("hung".into()),
        }),
        ..task(7, TaskState::Delivered, "ephemeral")
    };
    let rw = work(vec![restarted(Some("exec_3"))]);
    assert_eq!(
        orders(&rw, &[worker(true, false)])[0].key,
        "restart-7-1-stop"
    );
    let mut ended = Facts {
        end_cause: Some("stopped".into()),
        ..worker(false, false)
    };
    assert!(orders(&rw, &[ended.clone()]).is_empty());
    ended.recovered = Some(55);
    assert!(
        matches!(&orders(&rw, &[ended.clone()])[0].action, CommandAction::Resume { prompt: Some(p), .. } if p.contains("Task #7 restarted") && p.contains("hung"))
    );
    ended
        .dispatched
        .push(sent(60, "restart-7-1", 100, Some("err")));
    assert!(orders(&rw, &[ended]).is_empty());
    assert!(
        orders(
            &work(vec![TaskRow {
                remote_job: Some("agent-0123456789ab-k3x9q2ma".into()),
                ..restarted(Some("exec_3"))
            }]),
            &[worker(true, false)]
        )
        .is_empty()
    );
    assert_eq!(
        orders(&work(vec![restarted(None)]), &[worker(false, false)])[0].key,
        "restart-7-1"
    );

    let mut old_r = task(7, TaskState::Cancelled, "ephemeral");
    old_r.agent_id = "a7".into();
    old_r.session_id = "s7".into();
    old_r.reassigned_as = Some(8);
    old_r.reassigned_to_session = Some("s8".into());
    let mut new_r = task(8, TaskState::Assigned, "ephemeral");
    new_r.agent_id = "a8".into();
    new_r.session_id = "s8".into();
    new_r.resident = None;
    new_r.charter = None;
    new_r.reassign_of = Some(7);
    new_r.reassign_from_session = Some("s7".into());
    let mut rf = worker(true, false);
    rf.agent_id = "a7".into();
    rf.session_id = "s7".into();
    let re_w = work(vec![old_r, new_r]);
    assert_eq!(orders(&re_w, &[rf.clone()])[0].key, "reassign-7-stop");
    rf.stops = (0..=DELIVERY_RETRIES)
        .map(|_| failed_switch("reassign-7-stop", 1_000))
        .collect();
    assert_eq!(orders(&re_w, &[rf])[0].key, "deliver-8-0");
    let mut mov = cancelled(false);
    mov.reassigned_as = Some(8);
    mov.reassigned_to_session = Some("s8".into());
    assert!(cancel_notice(&mov).contains("reassigned to a fresh worker as task #8"));
    let dw = Waits::default();
    assert_eq!(
        (1..=6).map(|n| dw.not_ready_wait_ms(n)).collect::<Vec<_>>(),
        [5_000, 10_000, 20_000, 40_000, 60_000, 60_000]
    );
}

#[test]
fn pause_unpause_and_retirement_pursuit_contract() {
    // 3. Pause / unpause / remote exclusion / retirement stop pursuit
    let mk_pause = |p: Option<i64>, u: Option<(i64, i64)>, ended_final: bool, resumed: bool| Work {
        tasks: vec![
            task(4, TaskState::Delivered, "resident"),
            TaskRow {
                agent_id: "a6".into(),
                session_id: "s6".into(),
                ..task(6, TaskState::Assigned, "ephemeral")
            },
        ],
        pauses: vec![PausedMission {
            id: 1,
            pause_event: p,
            unpause_event: u.map(|x| x.0),
            unpause_at_ms: u.map(|x| x.1),
            sessions: vec![PausedWorker {
                agent_id: "agent_resident_core".into(),
                session_id: "session_resident_core".into(),
                started_at_ms: Some(1_000),
                ended_final,
                resumed,
            }],
        }],
        ..Work::default()
    };
    let pw = mk_pause(Some(50), None, false, false);
    assert!(pw.paused(1) && !pw.paused(2) && next_up(&pw).is_empty());
    assert_eq!(
        crate::deliver::orders(&pw, &[worker(true, true)], 5_000)[0].key,
        "pause-1-50-exec_3"
    );
    let mut rem_pw = pw;
    rem_pw.tasks[0].remote_job = Some("agent-0123456789ab-k3x9q2ma".into());
    assert!(crate::deliver::orders(&rem_pw, &[worker(true, true)], 5_000).is_empty());
    let uw = mk_pause(None, Some((60, 2_000)), true, false);
    assert_eq!(next_up(&uw), BTreeSet::from([6]));
    assert!(
        crate::deliver::orders(&uw, &[worker(false, false)], 8_000)
            .iter()
            .any(|o| o.key == "unpause-1-60-session_resident_core")
    );
    assert!(
        crate::deliver::orders(
            &mk_pause(None, Some((60, 2_000)), true, true),
            &[worker(false, false)],
            8_000
        )
        .iter()
        .all(|o| o.session_id != "session_resident_core")
    );
    let mut fail_ret = worker(true, true);
    fail_ret.stops.push(failed_switch("retire-task-4", 1_000));
    let mut done_e = task(4, TaskState::Cancelled, "ephemeral");
    done_e.resident = None;
    assert_eq!(
        pass(&work(vec![done_e]), &fail_ret, 61_000).orders[0].key,
        "stop-exec_3-retry-1"
    );
}

#[test]
fn not_ready_streak_and_duplicate_brief_fencing_contract() {
    // 4. Not-ready streak diagnostic & duplicate-in-flight brief fencing
    assert_eq!(
        (
            parse_not_ready_ms(None),
            parse_not_ready_ms(Some(" 500 ")),
            parse_not_ready_ms(Some("5")).0
        ),
        ((NOT_READY_RETRY_MS, None), (500, None), NOT_READY_RETRY_MS)
    );
    let r_err =
        "pane state Ready does not accept input: the input typed last has not been answered yet";
    let five: Vec<Sent> = (0..5)
        .map(|i| {
            sent(
                i + 1,
                &if i == 0 {
                    "deliver-9-0".into()
                } else {
                    format!("deliver-9-0-retry-{i}")
                },
                1_000 + i,
                Some(r_err),
            )
        })
        .collect();
    assert!(not_ready_streak_diagnostic("s", &five[..4].iter().collect::<Vec<_>>()).is_none());
    let diag = not_ready_streak_diagnostic("s", &five.iter().collect::<Vec<_>>()).unwrap();
    assert!(
        diag.contains("warning=pane_not_ready_streak") && diag.contains("ready_pane_stall=true")
    );
    let busy_five: Vec<Sent> = (0..5)
        .map(|i| {
            sent(
                i + 1,
                &format!("k{i}"),
                1_000 + i,
                Some("pane state Busy does not accept input"),
            )
        })
        .collect();
    assert!(
        not_ready_streak_diagnostic("s", &busy_five.iter().collect::<Vec<_>>())
            .unwrap()
            .contains("ready_pane_stall=false")
    );

    let mut a10 = task(10, TaskState::Delivered, "ephemeral");
    a10.agent_id = "a10".into();
    a10.session_id = "s10".into();
    a10.resident = None;
    a10.charter = None;
    a10.brief = "Audit arxiv\n  corpus".into();
    let mut a11 = task(11, TaskState::Assigned, "ephemeral");
    a11.agent_id = "a11".into();
    a11.session_id = "s11".into();
    a11.resident = None;
    a11.charter = None;
    a11.brief = "  Audit   arxiv corpus  ".into();
    let mut a12 = task(12, TaskState::Assigned, "ephemeral");
    a12.agent_id = "a12".into();
    a12.session_id = "s12".into();
    a12.resident = None;
    a12.charter = None;
    a12.brief = "Other".into();
    let dw2 = with(vec![a10, a11.clone(), a12], None);
    let dispatched: Vec<i64> = orders(&dw2, &[])
        .into_iter()
        .filter_map(|o| o.task)
        .collect();
    assert!(!dispatched.contains(&11) && dispatched.contains(&12));
    assert!(
        delivery_status(&dw2, &a11, None, 1_000).given_up
            && news_items(&dw2, &[])
                .iter()
                .any(|i| i.id == "duplicate-brief-11-10")
    );
    a11.reassign_of = Some(10);
    assert!(duplicate_in_flight(&dw2, &a11).is_none());
}

#[test]
fn start_hook_binding_revivals_and_input_fencing_contract() {
    // 1. Key parsing & contracted restart prompt
    for (k, exp) in [
        ("deliver-612-0", Some(612)),
        ("deliver-612-3-retry-2", Some(612)),
        ("deliver-612-1-moved-9182", Some(612)),
        ("deliver-612-1-moved-", None),
        ("handoff-refused-612-1", None),
    ] {
        assert_eq!(delivered_task(k), exp);
    }
    assert_eq!(
        (
            launched("deliver-612-0-retry-1"),
            launched("restart-612-2"),
            launched("dispatch-resume-exec_9"),
            launched("restart-612-2-stop")
        ),
        (
            Launched::Task(612),
            Launched::Task(612),
            Launched::Session,
            Launched::Session
        )
    );
    let h612 = held(612, None);
    let rp = restart_prompt(
        &contracted(612, TaskState::Delivered, h612.clone()),
        &Restart {
            n: 2,
            execution_id: Some("exec_1".into()),
            by: Some("sup".into()),
            reason: Some("hung ".repeat(60)),
        },
    );
    assert!(
        rp.len() <= STUB_CAP
            && rp.starts_with(&binding(612, 1, &h612))
            && rp.contains(HANDOFF)
            && !rp.contains(REPORT)
    );
    assert!(
        restart_prompt(
            &task(612, TaskState::Delivered, "resident"),
            &Restart {
                n: 2,
                execution_id: None,
                by: None,
                reason: None
            }
        )
        .contains(REPORT)
    );
}

struct HookFx {
    db: Db,
    s: Scratch,
    cas: ContextCas,
    hook: super::super::start_hook::ContextStartHook,
    mission: i64,
}
impl HookFx {
    fn new(name: &str) -> Self {
        let db = Db::new(name);
        let s = Scratch::new(name);
        let cas = cas_store(&s);
        let hook = context_start_hook(db.store.clone(), s.0.join("cas"), TRUSTED);
        let mission = db
            .store
            .mission_add("Hooked", &json!([REPO]), "human")
            .unwrap();
        Self {
            db,
            s,
            cas,
            hook,
            mission,
        }
    }
    fn mk_task(&self, lbl: &str) -> i64 {
        self.db
            .store
            .task_assign(self.mission, "ephemeral", lbl, "brief", "default")
            .unwrap()
    }
    fn contract_in_db(&self, tid: i64, tag: &str) -> HeldContract {
        let mut hc = stored(&self.cas, tid, tag);
        hc.contract.mission = self.mission;
        hc.contract.source = Text::new(REPO).unwrap();
        hc.contract.leases.clear();
        hc.digest = hc.contract.digest().unwrap();
        self.db.store.task_contract(&hc.contract).unwrap();
        hc
    }
    fn revised(&self, prior: &HeldContract) -> HeldContract {
        let mut n = prior.clone();
        n.revision += 1;
        n.contract.revision = n.revision;
        n.contract.goal = Text::new("Revised goal").unwrap();
        n.digest = n.contract.digest().unwrap();
        self.db.store.task_contract(&n.contract).unwrap();
        n
    }
    fn bound(&self, tid: i64, hc: &HeldContract) -> String {
        format!("{}\n\nRead contract.", binding(tid, self.mission, hc))
    }
    fn claim_with(
        &self,
        principal: &str,
        key: &str,
        sess: &str,
        action: &CommandAction,
    ) -> Claimed {
        let (aid, sid) = (
            AgentId::new("agent_worker_hook").unwrap(),
            SessionId::new(sess).unwrap(),
        );
        let cid = self
            .db
            .store
            .submit(
                &Principal::new(principal).unwrap(),
                &Submission {
                    agent_id: aid.clone(),
                    session_id: sid.clone(),
                    idempotency_key: IdempotencyKey::new(key).unwrap(),
                    action: action.clone(),
                },
            )
            .unwrap();
        Claimed {
            command_id: cid,
            attempt: 1,
            agent_id: aid,
            session_id: sid,
            principal: principal.into(),
            created_at_ms: 0,
            action: serde_json::to_value(action).unwrap(),
        }
    }
    fn mk_ws(&self, n: &str) -> std::path::PathBuf {
        let p = self.s.0.join(n);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

#[test]
fn start_hook_launch_and_stale_refusal_e2e() {
    let fx = HookFx::new("start_hook_launch");
    let (t_start, t_queue, t_brief, t_rev) = (
        fx.mk_task("start"),
        fx.mk_task("queue"),
        fx.mk_task("brief"),
        fx.mk_task("rev"),
    );
    let h_start = fx.contract_in_db(t_start, "start");
    let h_queue = fx.contract_in_db(t_queue, "queue");
    let ws1 = fx.mk_ws("ws1");
    fx.hook
        .before_launch(
            &fx.claim_with(
                DISPATCHER,
                &format!("deliver-{t_start}-0-retry-1"),
                "session_hook",
                &start_action(&fx.bound(t_start, &h_start)),
            ),
            &ws1,
        )
        .unwrap();
    assert_eq!(contract_in(&ws1), h_start.digest);
    assert!(
        referenced(&h_start)
            .iter()
            .all(|d| ws1.join(record_file(d)).exists())
    );
    assert!(!ws1.join(record_file(&h_queue.digest)).exists());

    // Brief-only / untrusted principal writes nothing
    let ws_skip = fx.mk_ws("ws_skip");
    for (p, k) in [
        (DISPATCHER, format!("deliver-{t_brief}-0")),
        (DISPATCHER, "start-hook-1".into()),
        ("tester", format!("deliver-{t_queue}-0")),
    ] {
        fx.hook
            .before_launch(
                &fx.claim_with(p, &k, "session_hook", &start_action("brief")),
                &ws_skip,
            )
            .unwrap();
    }
    assert!(!ws_skip.join(CONTRACT_FILE).exists());

    // Stale revision, quoted-in-body revision, brief-only after contract attached, and missing CAS record fail closed
    let h_v1 = fx.contract_in_db(t_rev, "rev");
    let c_v1 = fx.claim_with(
        DISPATCHER,
        &format!("deliver-{t_rev}-0"),
        "session_hook",
        &start_action(&fx.bound(t_rev, &h_v1)),
    );
    let h_v2 = fx.revised(&h_v1);
    let ws_stale = fx.mk_ws("ws_stale");
    assert!(
        fx.hook
            .before_launch(&c_v1, &ws_stale)
            .unwrap_err()
            .contains("another contract")
            && !ws_stale.join(CONTRACT_FILE).exists()
    );
    let quoted_body = format!(
        "{}\n\nNote: {}",
        binding(t_rev, fx.mission, &h_v1),
        binding(t_rev, fx.mission, &h_v2)
    );
    assert!(
        fx.hook
            .before_launch(
                &fx.claim_with(
                    DISPATCHER,
                    &format!("deliver-{t_rev}-0-retry-1"),
                    "session_hook",
                    &start_action(&quoted_body)
                ),
                &ws_stale
            )
            .unwrap_err()
            .contains("another contract")
    );
    fx.hook
        .before_launch(
            &fx.claim_with(
                DISPATCHER,
                &format!("deliver-{t_rev}-0-retry-2"),
                "session_hook",
                &start_action(&fx.bound(t_rev, &h_v2)),
            ),
            &ws_stale,
        )
        .unwrap();
    assert_eq!(contract_in(&ws_stale), h_v2.digest);
    verify_start_hook_unbound_and_missing_cas(&fx, t_brief, t_start, &h_start);
}

fn verify_start_hook_unbound_and_missing_cas(
    fx: &HookFx,
    t_brief: i64,
    t_start: i64,
    h_start: &HeldContract,
) {
    let c_brief = fx.claim_with(
        DISPATCHER,
        &format!("deliver-{t_brief}-0-retry-1"),
        "session_hook",
        &start_action("brief"),
    );
    fx.contract_in_db(t_brief, "late_c");
    assert!(
        fx.hook
            .before_launch(&c_brief, &fx.mk_ws("ws_unbound"))
            .unwrap_err()
            .contains("or none")
    );

    let empty_s = Scratch::new("empty-cas");
    cas_store(&empty_s);
    let lacking_hook = context_start_hook(fx.db.store.clone(), empty_s.0.join("cas"), TRUSTED);
    assert!(
        lacking_hook
            .before_launch(
                &fx.claim_with(
                    DISPATCHER,
                    &format!("deliver-{t_start}-0"),
                    "session_hook",
                    &start_action(&fx.bound(t_start, h_start))
                ),
                &fx.mk_ws("ws_lack")
            )
            .unwrap_err()
            .contains("does not hold")
    );
}

#[test]
fn start_hook_recovery_revival_and_input_fencing_e2e() {
    let fx = HookFx::new("start_hook_revival");
    let t_rev = fx.mk_task("rev");
    let h_v1 = fx.contract_in_db(t_rev, "rev");
    let h_v2 = fx.revised(&h_v1);
    fx.db.store.task_delivered(t_rev, 1).unwrap();
    let rev_sess: String = fx
        .db
        .client()
        .query_one(
            "select session_id from mission_tasks where id = $1",
            &[&t_rev],
        )
        .unwrap()
        .get(0);
    let ws_rec = fx.mk_ws("ws_rec");
    fx.hook
        .before_launch(
            &fx.claim_with(
                DISPATCHER,
                "dispatch-resume-exec_1",
                &rev_sess,
                &start_action("lost"),
            ),
            &ws_rec,
        )
        .unwrap();
    assert_eq!(contract_in(&ws_rec), h_v2.digest);

    let rev_act = under_held_contract(
        &fx.db.store,
        &rev_sess,
        CommandAction::Resume {
            prompt: Some("lost".into()),
            model: None,
        },
    )
    .unwrap();
    assert_eq!(
        claimed_binding(text_of(&rev_act).unwrap()),
        Some(binding(t_rev, fx.mission, &h_v2).as_str())
    );
    let ws_revive = fx.mk_ws("ws_rev");
    fx.hook
        .before_launch(
            &fx.claim_with(RECOVERER, "recover-0", &rev_sess, &rev_act),
            &ws_revive,
        )
        .unwrap();
    assert_eq!(contract_in(&ws_revive), h_v2.digest);

    let ws_in = fx.mk_ws("ws_in");
    let inp = |t: &str| CommandAction::Input {
        text: t.into(),
        tags: vec![],
    };
    assert!(
        fx.hook
            .before_input(
                &fx.claim_with(
                    DISPATCHER,
                    &format!("deliver-{t_rev}-1"),
                    &rev_sess,
                    &inp(&fx.bound(t_rev, &h_v1))
                ),
                &ws_in
            )
            .unwrap_err()
            .contains("another contract")
            && !ws_in.join(CONTRACT_FILE).exists()
    );
    fx.hook
        .before_input(
            &fx.claim_with(
                DISPATCHER,
                &format!("deliver-{t_rev}-1-retry-1"),
                &rev_sess,
                &inp(&fx.bound(t_rev, &h_v2)),
            ),
            &ws_in,
        )
        .unwrap();
    assert_eq!(contract_in(&ws_in), h_v2.digest);
    let ws_noop = fx.mk_ws("ws_noop");
    fx.hook
        .before_input(
            &fx.claim_with(RECOVERER, "recover-nudge", &rev_sess, &inp("continue")),
            &ws_noop,
        )
        .unwrap();
    assert!(!ws_noop.join(CONTRACT_FILE).exists());
}

#[test]
fn unpause_failed_resume_retries_with_backoff_and_stops_when_reached() {
    let base_key = "unpause-1-60-session_resident_core";
    let paused_work = || Work {
        tasks: vec![task(4, TaskState::Delivered, "resident")],
        pauses: vec![PausedMission {
            id: 1,
            pause_event: None,
            unpause_event: Some(60),
            unpause_at_ms: Some(2_000),
            sessions: vec![PausedWorker {
                agent_id: "agent_resident_core".into(),
                session_id: "session_resident_core".into(),
                started_at_ms: Some(1_000),
                ended_final: true,
                resumed: false,
            }],
        }],
        ..Work::default()
    };
    let attempt = |id, key: &str, finished, succeeded, error: Option<&str>| Sent {
        id: Some(id),
        key: key.into(),
        created_at_ms: finished - 1,
        finished_at_ms: Some(finished),
        succeeded,
        error: error.map(str::to_string),
    };
    let keys = |facts: &Facts, now: i64| -> Vec<String> {
        crate::deliver::orders(&paused_work(), std::slice::from_ref(facts), now)
            .into_iter()
            .map(|o| o.key)
            .collect()
    };
    let retry = |n: usize| crate::deliver::retry_wait_ms(n);

    assert_eq!(
        keys(&worker(false, false), 8_000),
        vec![base_key.to_string()]
    );

    let mut facts = worker(false, false);
    facts.dispatched = vec![attempt(
        1,
        base_key,
        5_000,
        Some(false),
        Some("pane refused"),
    )];
    assert!(keys(&facts, 5_000 + retry(1) - 1).is_empty());
    assert_eq!(
        keys(&facts, 5_000 + retry(1)),
        vec![format!("{base_key}-retry-1")]
    );

    let retry1 = format!("{base_key}-retry-1");
    facts
        .dispatched
        .push(attempt(2, &retry1, 200_000, Some(false), Some("again")));
    assert!(keys(&facts, 200_000 + retry(2) - 1).is_empty());
    assert_eq!(
        keys(&facts, 200_000 + retry(2)),
        vec![format!("{base_key}-retry-2")]
    );

    let reached = [
        attempt(3, base_key, 5_000, Some(true), None),
        attempt(
            4,
            base_key,
            5_000,
            Some(false),
            Some(spawn_core::bridge::MAY_HAVE_TYPED),
        ),
        attempt(5, base_key, 5_000, None, None),
    ];
    for reached in reached {
        let mut facts = worker(false, false);
        facts.dispatched = vec![reached];
        assert!(keys(&facts, 10_000_000).is_empty());
    }

    let mut resumed_work = paused_work();
    resumed_work.pauses[0].sessions[0].resumed = true;
    let mut facts = worker(false, false);
    facts.dispatched = vec![attempt(6, base_key, 5_000, Some(false), Some("failed"))];
    assert!(
        crate::deliver::orders(&resumed_work, &[facts], 10_000_000)
            .iter()
            .all(|o| o.session_id != "session_resident_core")
    );
}
