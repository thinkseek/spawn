#![cfg(test)]

//! Contract matrices for cancel notices, retries, reissues, stop pursuit, contract invariants, delivery rows, and digest news.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::command::CommandAction;
use spawn_core::coord::{
    FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath, Sha256, TaskContract,
};
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;
use spawn_core::observation::SemanticState;

use super::super::attempts::{
    Attempts, delivered, delivery_of, delivery_spent, judge_attempts, reissues,
};
use super::super::cancel::{CancelledBy, cancel_notice, notice_task};
use super::super::invariants::{REGISTRY, RegistryFile, Sources, Violation, added, check};
use super::super::news::{News, ReportNote, news_items, report_line};
use super::super::orders::{next_due, reassign_held};
use super::super::reports::{delivery_mark, mark_delivery};
use super::super::rows::{Attempt, Moved, Predecessor, TaskRow, reassign_stop_key};
use super::super::status::delivery_status;
use super::super::unfinished_note::note_retry;
use super::super::waits::{
    DELIVERY_RETRIES, NOT_READY_FREE, NOT_READY_RETRY_MS, RETRY_MAX_MS, Waits, retry_wait_ms,
};
use super::super::work::{Work, check_rows, duplicate_in_flight};
use super::sealing::FakeTree;
use super::{
    bare, cancelled, failed_switch, held, marked_workspace, note_sent, orders, pass, sent,
    short_waits, task, with, work, worker,
};
use crate::dispatch::{Facts, Order, Sent, Why};

const REFUSED: &str = "pane state Ready does not accept input: submit text refused before typing (set-buffer failed: command too long)";
const PROTECTED: &[u8] = include_bytes!("../../../../../rsi/scenarios/protected");

fn spent_facts(key: &str, last: i64) -> Facts {
    let mut f = worker(true, true);
    let total = NOT_READY_FREE + DELIVERY_RETRIES + 1;
    for n in 0..total {
        let k = if n == 0 {
            key.into()
        } else {
            format!("{key}-retry-{n}")
        };
        f.dispatched.push(sent(
            100 + i64::try_from(n).unwrap(),
            &k,
            last - i64::try_from(total - 1 - n).unwrap() * 1_000,
            Some(REFUSED),
        ));
    }
    f
}

fn delivery_row(fields: &serde_json::Value) -> TaskRow {
    let mut row = json!({
        "id": 9, "mission_id": 1, "kind": "ephemeral",
        "agent_id": "agent_worker_task_9", "session_id": "session_worker_task_9",
        "brief": "b", "state": "assigned", "revisions": 0, "review_note": null,
        "delivered_at_ms": null, "model": "default", "reissue_of": null, "reassign_of": null,
        "pinned": false, "preset_id": null, "preset_engine": null, "preset_model_label": null,
        "reassign_from_session": null, "reassigned_as": null, "reassigned_to_session": null,
        "restart": null, "reissued_attempts": null, "mission_text": "m", "gated": false,
        "mission_state": "open", "mission_halted": false, "charter": null, "resident": null,
        "reassign_from_job": null, "placement": "local"
    });
    for (k, v) in fields.as_object().unwrap() {
        row[k] = v.clone();
    }
    serde_json::from_value(row).unwrap()
}

fn cancel_work(told: bool) -> Work {
    Work {
        tasks: vec![task(8, TaskState::Assigned, "resident")],
        cancelled: vec![cancelled(told)],
        ..Work::default()
    }
}

fn delivered_worker(live: bool, idle: bool) -> Facts {
    Facts {
        last_delivery: Some("deliver-7-0".into()),
        ..worker(live, idle)
    }
}

#[test]
fn cancel_stop_notice_retry_and_wording_contract() {
    // 1. Live resident (busy or idle) stopped once; waiting task held
    for f in [delivered_worker(true, false), worker(true, true)] {
        let p = orders(&cancel_work(false), &[f]);
        assert_eq!(
            (p.len(), p[0].key.as_str(), &p[0].action, p[0].task),
            (1, "cancel-stop-7-exec_3", &CommandAction::Stop {}, None)
        );
    }
    // 2. Stopped resident resumed with notice; retry increments after latest key; told unblocks waiting task
    let p = orders(&cancel_work(false), &[delivered_worker(false, false)]);
    assert_eq!(
        (p[0].key.as_str(), notice_task(&p[0].key)),
        ("cancel-notice-7-0", Some(7))
    );
    assert!(
        matches!(&p[0].action, CommandAction::Resume { prompt: Some(t), model: None } if t.contains("Task #7 of mission #1 was cancelled") && !t.contains("brief 7"))
    );

    let mut open = delivered_worker(false, false);
    open.command_state = crate::dispatch::DispatchCommandState::Open;
    assert!(orders(&cancel_work(false), &[open]).is_empty());
    let mut later = delivered_worker(false, false);
    later
        .dispatched
        .push(sent(33, "cancel-notice-7-3", 1_000, Some("pane not ready")));
    assert_eq!(
        crate::deliver::orders(&cancel_work(false), &[later], 1_000 + RETRY_MAX_MS)[0].key,
        "cancel-notice-7-4"
    );

    // Recorded notice (even failed or after restart) never blocks idle pane for Assigned/Revise
    for st in [TaskState::Assigned, TaskState::Revise] {
        let w = Work {
            tasks: vec![task(8, st, "resident")],
            cancelled: vec![cancelled(true)],
            ..Work::default()
        };
        let mut f = worker(true, true);
        f.dispatched
            .push(sent(30, "cancel-notice-7-0", 1_000, Some("pane not ready")));
        let p = orders(&w, &[f]);
        assert!(
            p.len() == 1
                && p[0].task == Some(8)
                && matches!(p[0].action, CommandAction::Input { .. })
        );
    }

    // 3. Live resident already stopped (direct, reassign stop, or stop-retry) gets typed notice not another stop
    let mut resumed = Facts {
        execution_id: Some("exec_5".into()),
        ..worker(true, true)
    };
    resumed.dispatched = vec![
        sent(20, "cancel-stop-7-exec_3", 1_000, Some("refused")),
        sent(22, "stop-exec_3-retry-2", 200_000, None),
    ];
    let pn = orders(&cancel_work(false), &[resumed.clone()]);
    assert!(
        pn[0].key == "cancel-notice-7-0" && matches!(pn[0].action, CommandAction::Input { .. })
    );
    // Busy-pane refusal on typed notice backs off via retry_wait_ms
    resumed.dispatched.push(sent(
        30,
        "cancel-notice-7-0",
        1_000,
        Some("pane state Busy does not accept input"),
    ));
    let w1 = retry_wait_ms(1);
    assert!(
        crate::deliver::orders(&cancel_work(false), &[resumed.clone()], 1_000 + w1 - 1).is_empty()
    );
    assert_eq!(
        crate::deliver::orders(&cancel_work(false), &[resumed], 1_000 + w1)[0].key,
        "cancel-notice-7-1"
    );

    // Failed stop or unrelated stop-retry still stops current execution
    let mut bad_retry = Facts {
        execution_id: Some("exec_5".into()),
        ..worker(true, true)
    };
    bad_retry.dispatched = vec![
        sent(20, "cancel-stop-7-exec_3", 1_000, Some("refused")),
        sent(21, "stop-exec_4-retry-1", 70_000, None),
    ];
    assert_eq!(
        orders(&cancel_work(false), &[bad_retry])[0].key,
        "cancel-stop-7-exec_5"
    );
}

#[test]
fn cancel_reassign_ephemeral_and_wording_contract() {
    // Reassigned resident uses reassign_stop_key, then typed notice
    let mut mov = cancelled(false);
    mov.reassigned_as = Some(9);
    mov.reassigned_to_session = Some("session_other".into());
    let rw = Work {
        cancelled: vec![mov],
        ..Work::default()
    };
    assert_eq!(
        orders(&rw, &[worker(true, true)])[0].key,
        reassign_stop_key(7)
    );
    let mut after_r = worker(true, true);
    after_r
        .dispatched
        .push(sent(20, &reassign_stop_key(7), 1_000, None));
    assert!(orders(&rw, &[after_r])[0].key == "cancel-notice-7-0");

    // Pursued stop / ephemeral / retired / non-latest cancellation
    let mut pursued = delivered_worker(true, false);
    pursued
        .stops
        .push(failed_switch("cancel-stop-7-exec_3", 1_000));
    assert!(orders(&cancel_work(false), &[pursued]).is_empty());
    assert_eq!(
        orders(
            &work(vec![task(4, TaskState::Cancelled, "ephemeral")]),
            &[delivered_worker(true, false)]
        )[0]
        .key,
        "retire-task-4"
    );
    assert!(
        orders(
            &work(vec![task(4, TaskState::Cancelled, "ephemeral")]),
            &[delivered_worker(false, false)]
        )
        .is_empty()
    );
}

#[test]
fn cancel_notice_classification_and_wording_contract() {
    // 4. CancelledBy classification & notice wording matrix (abort, yield, human, reassign)
    for (closed_by, reason, yielded, yield_reason, kind, needle) in [
        (
            Some("task.aborted"),
            Some("over"),
            false,
            None,
            "abort",
            "by the integrator (over)",
        ),
        (
            Some("task.aborted"),
            Some("over"),
            true,
            Some("slot"),
            "abort",
            "it also yields its objective's slot (slot)",
        ),
        (
            Some("task.cancelled"),
            Some("slot"),
            true,
            None,
            "yield",
            "to yield its objective's slot (slot)",
        ),
        (
            Some("task.cancelled"),
            Some("not needed"),
            false,
            None,
            "other",
            "reassigned to a fresh worker as task #12",
        ),
    ] {
        let mut c = cancelled(false);
        c.closed_by = closed_by.map(str::to_string);
        c.reason = reason.map(str::to_string);
        c.yielded = yielded;
        c.yield_reason = yield_reason.map(str::to_string);
        c.reassigned_as = Some(12);
        c.reassigned_to_session = Some("session_12".into());
        let tag = match c.cancelled_by() {
            CancelledBy::Abort { .. } => "abort",
            CancelledBy::Yield { .. } => "yield",
            CancelledBy::Other { .. } => "other",
        };
        let txt = cancel_notice(&c);
        assert!(
            tag == kind && txt.contains(needle),
            "{tag} vs {kind}: {txt}"
        );
    }
}

#[test]
fn delivery_retries_reissue_deploy_move_and_stop_pursuit_contract() {
    // 1. Waits::read defaults, custom values, floor enforcement, not-ready vs counted retries
    let (def, warns) = Waits::read(|_| None);
    assert_eq!(
        (def.retry_ms, def.reissue_after_ms, warns.len()),
        (60_000, 300_000, 0)
    );
    assert_eq!(
        Waits::read(|k| match k {
            "SPAWN_DELIVERY_RETRY_SECS" => Some("2".into()),
            "SPAWN_REISSUE_AFTER_SECS" => Some(" 10 ".into()),
            _ => None,
        })
        .0,
        short_waits()
    );
    assert_eq!(
        Waits::read(|k| (k == "SPAWN_DELIVERY_NOT_READY_MS").then(|| "100".into()))
            .0
            .not_ready_ms,
        100
    );
    for bad in ["99", "0", "-5", "soon"] {
        let (w, wrn) = Waits::read(|k| (k == "SPAWN_DELIVERY_NOT_READY_MS").then(|| bad.into()));
        assert!(w.not_ready_ms == 5_000 && wrn.len() == 1);
    }
    let w500 = Waits {
        not_ready_ms: 500,
        ..Waits::default()
    };
    let busy_err = format!("pane state Busy {PANE_NOT_READY}");
    let s1 = sent(7, "deliver-3-0", 10_000, Some(&busy_err));
    assert!(matches!(
        judge_attempts(&w500, &[&s1]),
        Attempts::Retry { due_ms: 10_500, .. }
    ));
    let mut nf = worker(true, true);
    nf.dispatched = vec![note_sent(
        "report-unfinished-7-0-ab",
        1_000,
        Some(&busy_err),
    )];
    assert_eq!(
        (
            note_retry("report-unfinished-7-0-ab", &nf, &w500, 1_499),
            note_retry("report-unfinished-7-0-ab", &nf, &w500, 1_500).as_deref()
        ),
        (None, Some("report-unfinished-7-0-ab-retry-1"))
    );

    // 2. Busy-pane retry on blocked worker whose last delivery closed + free refusals before counted retry + retry keeps delivery mark
    let blk_tasks = work(vec![
        task(24, TaskState::Accepted, "resident"),
        task(25, TaskState::Assigned, "resident"),
    ]);
    let mut bf = worker(true, true);
    bf.observation.as_mut().unwrap().state = SemanticState::Blocked;
    bf.last_delivery = Some("deliver-24-0".into());
    bf.dispatched = vec![
        sent(30, "deliver-24-0", 500, None),
        sent(
            31,
            "deliver-25-0",
            1_000,
            Some("pane state Busy does not accept input"),
        ),
    ];
    assert!(crate::deliver::orders(&blk_tasks, &[bf.clone()], 5_999).is_empty());
    assert_eq!(
        crate::deliver::orders(&blk_tasks, &[bf.clone()], 6_000)[0].key,
        "deliver-25-0-retry-1"
    );
    bf.dispatched
        .push(sent(32, "deliver-25-0-retry-1", 6_500, None));
    assert_eq!(delivered(&blk_tasks, &[bf]), vec![(25, 32)]);

    let (mroot, mws, mord) = marked_workspace("retry-mark");
    let first_mt = std::fs::metadata(mws.join(delivery_mark(&mord.key).as_path()))
        .unwrap()
        .modified()
        .unwrap();
    mark_delivery(
        &bare(&mroot),
        &Order {
            key: format!("{}-retry-1", mord.key),
            ..mord.clone()
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(mws.join(delivery_mark(&mord.key).as_path()))
            .unwrap()
            .modified()
            .unwrap(),
        first_mt
    );
    let _ = std::fs::remove_dir_all(&mroot);
}

#[test]
fn delivery_reissue_deploy_move_and_stop_pursuit_contract() {
    // 3. Spent first delivery -> reissued after wait; MAY_HAVE_TYPED -> escalated immediately; spent reissue -> escalated naming both
    let t66 = with(vec![task(66, TaskState::Assigned, "resident")], None);
    let sp66 = spent_facts("deliver-66-0", 50_000);
    assert!(
        news_items(&t66, std::slice::from_ref(&sp66)).is_empty()
            && reissues(&t66, std::slice::from_ref(&sp66), 59_999).is_empty()
    );
    let due = reissues(&t66, std::slice::from_ref(&sp66), 60_000);
    assert_eq!((due.len(), due[0].task, due[0].attempts.len()), (1, 66, 14));
    assert!(delivery_status(&t66, &t66.tasks[0], Some(&sp66), 55_000).given_up);
    assert_eq!(pass(&t66, &sp66, 60_000).reissues, due);

    let mut mht = spent_facts("deliver-4-0", 50_000);
    mht.dispatched[3].error = Some(format!("host died {MAY_HAVE_TYPED}"));
    let t4 = with(vec![task(4, TaskState::Assigned, "resident")], None);
    assert!(
        reissues(&t4, std::slice::from_ref(&mht), i64::MAX / 2).is_empty()
            && news_items(&t4, &[mht])[0].why == Why::DeliveryFailed
    );

    let reissue_row = TaskRow {
        reissue_of: Some(3),
        reissued_attempts: Some(
            (0..14)
                .map(|n| Attempt {
                    command: Some(n),
                    key: if n == 0 {
                        "deliver-3-0".into()
                    } else {
                        format!("deliver-3-0-retry-{n}")
                    },
                    error: Some(REFUSED.into()),
                })
                .collect(),
        ),
        ..task(4, TaskState::Assigned, "resident")
    };
    let r_work = with(vec![reissue_row.clone()], None);
    let sp4 = spent_facts("deliver-4-0", 50_000);
    let r_news = news_items(&r_work, std::slice::from_ref(&sp4));
    assert!(
        r_news[0].line.contains("re-issue of task #3")
            && r_news[0].line.contains("14 attempts")
            && !r_news[0].line.contains('\n')
    );

    // 4. Deploy source.moved grants one attempt after spend; scorecard ignores moved key; next_due timers
    assert!(
        crate::deliver::orders(
            &with(
                vec![reissue_row.clone()],
                Some(Moved {
                    id: 70,
                    at_ms: 40_000
                })
            ),
            std::slice::from_ref(&sp4),
            60_000
        )
        .is_empty()
    );
    let moved_w = with(
        vec![reissue_row],
        Some(Moved {
            id: 90,
            at_ms: 60_000,
        }),
    );
    assert_eq!(
        crate::deliver::orders(&moved_w, std::slice::from_ref(&sp4), 60_001)[0].key,
        "deliver-4-0-moved-90"
    );
    assert_eq!(
        (
            delivery_of("deliver-4-0-moved-90"),
            delivery_of("deliver-4-0-retry-13")
        ),
        (None, Some((4, "deliver-4-0")))
    );
    let srefs: Vec<&Sent> = sp4.dispatched.iter().collect();
    assert!(delivery_spent(&srefs) && !delivery_spent(&srefs[..13]));
    let mut nd_f = worker(true, true);
    nd_f.dispatched = vec![sent(
        30,
        "deliver-7-0",
        100_000,
        Some("pane state Busy does not accept input"),
    )];
    assert_eq!(
        next_due(
            &work(vec![task(7, TaskState::Assigned, "resident")]),
            &[nd_f],
            100_000
        ),
        Some(100_000 + NOT_READY_RETRY_MS)
    );
}

#[test]
fn switch_stop_pursuit_and_resume_contract() {
    // 5. Failed switch Stop retried then escalated; succeeded switch Stop resumes on target profile
    let cheap_w = work(vec![TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    }]);
    let mut sf = worker(true, true);
    sf.evidence_seq = Some(8);
    sf.stops.push(failed_switch("switch-model-4-0", 1_000));
    sf.dispatched.push(sent(
        10,
        "switch-model-4-0",
        1_000,
        Some("kill-session refused"),
    ));
    assert!(pass(&cheap_w, &sf, 60_999).orders.is_empty());
    assert_eq!(
        pass(&cheap_w, &sf, 61_000).orders[0].key,
        "stop-exec_3-retry-1"
    );
    for r in 1..=DELIVERY_RETRIES {
        sf.stops.push(failed_switch(
            &format!("stop-exec_3-retry-{r}"),
            70_000 + i64::try_from(r).unwrap() * 7_200_000,
        ));
    }
    let esc = pass(&cheap_w, &sf, 30_000_000);
    assert_eq!(
        (esc.pending[0].why, esc.orders[0].session_id.as_str()),
        (Why::StopFailed, "session_supervisor")
    );
    let mut stopped_sw = worker(false, false);
    stopped_sw
        .dispatched
        .push(sent(10, "switch-model-4-0", 1_000, None));
    assert!(matches!(
        pass(&cheap_w, &stopped_sw, 2_000).orders[0].action,
        CommandAction::Resume {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
}

#[derive(Default)]
struct FakeSrc {
    objs: BTreeMap<Sha256, Vec<u8>>,
    reg: Option<Vec<u8>>,
}
impl Sources for FakeSrc {
    fn object(&self, d: &Sha256) -> Result<Option<Vec<u8>>, String> {
        Ok(self.objs.get(d).cloned())
    }
    fn registry(&self) -> Result<RegistryFile, String> {
        Ok(match &self.reg {
            Some(b) => RegistryFile::Bytes(b.clone()),
            None => RegistryFile::Unreadable("none".into()),
        })
    }
}
struct FailSrc;
impl Sources for FailSrc {
    fn object(&self, _: &Sha256) -> Result<Option<Vec<u8>>, String> {
        Err("damaged".into())
    }
    fn registry(&self) -> Result<RegistryFile, String> {
        Err("not held".into())
    }
}

fn repo_paths(ps: &[&str]) -> BTreeSet<RepoPath> {
    ps.iter().map(|p| RepoPath::new(*p).unwrap()).collect()
}

fn contract_with_invariants(invs: &[Invariant]) -> TaskContract {
    let mut c = held(571, None).contract;
    c.invariants = invs.iter().copied().collect();
    c.leases = [FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates").unwrap()),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    c
}

#[test]
fn path_invariants_delivery_rows_and_digest_news_contract() {
    // 1. Path invariants: protected list, feature registry coverage, lease boundaries, host error vs violation
    let (rps, mk_c) = (repo_paths, contract_with_invariants);
    let list_d = Sha256::of(PROTECTED);
    let src_p = FakeSrc {
        objs: BTreeMap::from([(list_d, PROTECTED.to_vec())]),
        reg: None,
    };
    assert_eq!(
        check(
            &mk_c(&[Invariant::ProtectedPathsUntouched { list: list_d }]),
            &rps(&["web/public/sw.js", "web/src/app.js"]),
            &BTreeSet::new(),
            &src_p
        )
        .unwrap(),
        [Violation::Protected {
            list: list_d,
            paths: vec![RepoPath::new("web/public/sw.js").unwrap()]
        }]
    );
    assert!(matches!(
        check(
            &mk_c(&[Invariant::ProtectedPathsUntouched { list: list_d }]),
            &rps(&["web/public/sw.js"]),
            &BTreeSet::new(),
            &FakeSrc::default()
        )
        .unwrap()
        .as_slice(),
        [Violation::ProtectedListUnreadable { .. }]
    ));
    assert!(
        check(
            &mk_c(&[Invariant::ProtectedPathsUntouched { list: list_d }]),
            &rps(&["web/public/sw.js"]),
            &BTreeSet::new(),
            &FailSrc
        )
        .unwrap_err()
        .contains("damaged")
    );
}

#[test]
fn path_invariants_registry_coverage_and_leases_contract() {
    let (rps, mk_c) = (repo_paths, contract_with_invariants);
    let reg_json = |files: &[&str]| {
        serde_json::to_vec(&json!({"schema_version": 1, "initiative_id": "spawn", "boundary": spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary(), "features": [{"id": "c", "title": "X", "kind": "capability", "summary": "x", "files": files}]})).unwrap()
    };
    let new_f = "crates/spawn-cli/src/deliver/new_mod.rs";
    let reg_c = mk_c(&[Invariant::RegistryCoversFiles {}]);
    assert_eq!(
        check(
            &reg_c,
            &rps(&[new_f]),
            &rps(&[new_f]),
            &FakeSrc {
                reg: Some(reg_json(&["crates/other.rs"])),
                ..Default::default()
            }
        )
        .unwrap(),
        [Violation::Unregistered {
            paths: vec![RepoPath::new(new_f).unwrap()]
        }]
    );
    assert!(
        check(
            &reg_c,
            &rps(&[new_f]),
            &rps(&[new_f]),
            &FakeSrc {
                reg: Some(reg_json(&[new_f])),
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty()
    );
    assert!(
        check(
            &reg_c,
            &rps(&["target/debug/a.log"]),
            &rps(&["target/debug/a.log"]),
            &FakeSrc {
                reg: Some(reg_json(&[])),
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty()
    );
    assert!(
        check(&reg_c, &rps(&[new_f]), &rps(&[new_f]), &FailSrc)
            .unwrap_err()
            .contains("not held")
    );
    assert_eq!(
        check(
            &mk_c(&[Invariant::LeasesRespected {}]),
            &rps(&["crates/a.rs", "cratesx/b.rs", "docs/d.md"]),
            &BTreeSet::new(),
            &FakeSrc::default()
        )
        .unwrap(),
        [Violation::OutsideLeases {
            paths: vec![
                RepoPath::new("cratesx/b.rs").unwrap(),
                RepoPath::new("docs/d.md").unwrap()
            ]
        }]
    );
    assert_eq!(
        (
            added(
                &rps(&["a.rs", "b.rs", "gone.rs"]),
                &FakeTree::with_files(&["a.rs", "b.rs"]),
                &FakeTree::with_files(&["a.rs", "gone.rs"])
            ),
            REGISTRY
        ),
        (Ok(rps(&["b.rs"])), "docs/feature-map/registry.json")
    );
}

/// RSI lease-gap regression: a derived objective contract widens new files to
/// exclusive parent-directory leases and shares root files. Seal enforcement
/// must admit every generated sibling (cairn artifacts, `mod.rs`) while still
/// refusing paths outside those leases.
#[test]
fn greenfield_dir_leases_admit_generated_siblings_and_reject_outside() {
    let mut contract = held(1771, None).contract;
    contract.invariants = [Invariant::LeasesRespected {}].into();
    contract.leases = [
        FileLockLease {
            path: LeasePath::Dir(RepoPath::new("spec/intent").unwrap()),
            mode: LeaseMode::Exclusive,
        },
        FileLockLease {
            path: LeasePath::Dir(RepoPath::new("crates/spawn-core/src/verified").unwrap()),
            mode: LeaseMode::Exclusive,
        },
        FileLockLease {
            path: LeasePath::File(RepoPath::new("crates/spawn-core/src/lib.rs").unwrap()),
            mode: LeaseMode::Shared,
        },
        FileLockLease {
            path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").unwrap()),
            mode: LeaseMode::Shared,
        },
    ]
    .into();

    let touched = repo_paths(&[
        "spec/intent/task_lifecycle.ca",
        "spec/intent/cairn.proof.json",
        "spec/intent/cairn.h",
        "spec/intent/cairn.release.ll",
        "crates/spawn-core/src/verified/task_lifecycle.rs",
        "crates/spawn-core/src/verified/mod.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
    ]);
    assert!(
        check(&contract, &touched, &BTreeSet::new(), &FakeSrc::default())
            .unwrap()
            .is_empty(),
        "the derived leases must admit every objective-required path"
    );

    let outside = repo_paths(&[
        "crates/spawn-core/src/other_module.rs",
        "spec/other/notes.md",
    ]);
    let violations = check(&contract, &outside, &BTreeSet::new(), &FakeSrc::default()).unwrap();
    assert_eq!(
        violations,
        [Violation::OutsideLeases {
            paths: vec![
                RepoPath::new("crates/spawn-core/src/other_module.rs").unwrap(),
                RepoPath::new("spec/other/notes.md").unwrap(),
            ]
        }]
    );
}

#[test]
fn delivery_rows_and_digest_news_contract() {
    // 2. Delivery rows: remote placement, predecessor lineage, invalid row refusal
    let remote = delivery_row(&json!({"placement": "remote"}));
    let local = delivery_row(&json!({}));
    assert!(
        remote.is_a_nodes_work()
            && !remote.reissuable()
            && orders(&work(vec![remote]), &[]).is_empty()
    );
    assert!(
        !local.is_a_nodes_work()
            && local.reissuable()
            && !orders(&work(vec![local.clone()]), &[]).is_empty()
    );
    assert!(
        !delivery_row(&json!({"state": "landed", "placement": "remote"})).retires_its_worker_here()
            && delivery_row(&json!({"state": "landed"})).retires_its_worker_here()
    );

    let mut old_f = worker(true, false);
    old_f.session_id = "session_worker_task_7".into();
    let fmap = BTreeMap::from([(old_f.session_id.as_str(), &old_f)]);
    assert!(reassign_held(
        &delivery_row(&json!({"reassign_of": 7, "reassign_from_session": "session_worker_task_7"})),
        &fmap
    ));
    assert!(!reassign_held(
        &delivery_row(
            &json!({"reassign_of": 7, "reassign_from_session": "session_worker_task_7", "reassign_from_job": "agent-0123456789ab-k3x9q2ma"})
        ),
        &fmap
    ));

    let reiss = delivery_row(
        &json!({"reissue_of": 8, "reissued_attempts": [{"command": 3, "key": "deliver-8-0", "error": "busy"}]}),
    );
    let reassigned =
        delivery_row(&json!({"reassign_of": 7, "reassign_from_session": "session_worker_task_7"}));
    assert!(
        matches!(
            reiss.predecessor(),
            Ok(Some(Predecessor::Reissue { of: 8, .. }))
        ) && !reiss.reissuable()
    );
    assert!(
        matches!(
            reassigned.predecessor(),
            Ok(Some(Predecessor::Reassign { of: 7, .. }))
        ) && reassigned.reissuable()
    );
    let dup_w = work(vec![delivery_row(&json!({"id": 5, "state": "delivered"}))]);
    assert!(
        duplicate_in_flight(&dup_w, &reiss).is_none()
            && duplicate_in_flight(&dup_w, &local).map(|t| t.id) == Some(5)
    );
    for bad in [
        json!({"reissue_of": 8, "reassign_of": 7}),
        json!({"reissued_attempts": [{"key": "k"}]}),
        json!({"reassign_from_session": "s"}),
        json!({"reassigned_as": 10}),
    ] {
        assert!(check_rows(&[delivery_row(&bad)], &[]).is_err());
    }

    // 3. Human command news & sealed-handoff vs prose report lines
    let news: News = serde_json::from_value(json!({"human": [
        {"command_id": 40, "session_id": "s", "action": "input", "text": "use eu", "succeeded": false, "error": "Busy"},
        {"command_id": 41, "session_id": "s", "action": "stop", "text": "stop", "succeeded": false, "error": "refused"},
        {"command_id": 42, "session_id": "s", "action": "input", "text": "use us", "succeeded": true},
    ]})).unwrap();
    let lines: Vec<String> = news_items(
        &Work {
            news,
            ..Work::default()
        },
        &[],
    )
    .into_iter()
    .map(|i| i.line)
    .collect();
    assert_eq!(
        lines,
        [
            "a human's message could not be delivered (Busy): use eu",
            "a human's `stop` failed (refused)",
            "a human told it: use us"
        ]
    );

    let mk_note = |ho: serde_json::Value| -> ReportNote {
        serde_json::from_value(json!({"id": 612, "mission_id": 7, "kind": "ephemeral", "session_id": "s", "revisions": 2, "report": "Stub written.", "handoff": ho})).unwrap()
    };
    assert!(report_line(&mk_note(serde_json::Value::Null)).contains("«Stub written.»"));
    let dig = Sha256::of(b"ho");
    let done_l = report_line(&mk_note(
        json!({"digest": dig.to_string(), "outcome": {"type": "done"}}),
    ));
    assert!(done_l.contains(&format!("outcome done; handoff {dig}")) && !done_l.contains('«'));
    assert!(report_line(&mk_note(json!({"digest": dig.to_string(), "outcome": {"type": "blocked", "on": [{"type": "dependency", "task": 611}]}}))).contains("outcome blocked (1 blocker(s), first task #611)"));
    assert!(report_line(&mk_note(json!({"digest": dig.to_string(), "outcome": {"type": "failed", "failure": {"type": "infeasible", "why": "no API"}}}))).contains("outcome failed, infeasible: no API"));
}
