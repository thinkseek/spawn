#![cfg(test)]

use std::sync::{Arc, Mutex};

use super::agy_rig::{agy_config, agy_idle, agy_reading, records, submit_agy_start_on};
use super::fakes::{ShiftingHost, count_abort_steps, styled_claude_trust};
use super::hosts::{READY, Witnessed};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig, EngineViewPolicy, RESOLVE_PRINCIPAL};
use crate::command::{CommandAction, NamedKey, Outcome, Submission};
use crate::event::{ENGINE, EventKind, Source};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, WorkspaceStore};
use crate::screen::ScreenState;
use crate::time::{ManualClock, Timestamp};

#[test]
fn trust_dialog_retry_survives_bridge_restart() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
    let snap_yes = styled_claude_trust(true);
    let snap_no = styled_claude_trust(false);
    store.set_snapshot(&terminal, snap_yes);
    host.shifts
        .lock()
        .expect("arm first drift")
        .push_back((terminal.clone(), snap_no));

    let mut bridge1 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester-1"),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge1, &store, || {
        count_abort_steps(&store, &execution) >= 2
    });
    drop(bridge1);
    store.expire_leases();

    let mut bridge2 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host,
        BridgeConfig::new("tester-2"),
    )
    .with_clock(clock);
    drive_work(&mut bridge2, &store, || {
        store.key_chord_batches().len() == 1
    });
    store.set_pane(&terminal, READY);
    drive_work(&mut bridge2, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));

    let principal = Principal::new(RESOLVE_PRINCIPAL).expect("principal");
    let slot0_cmd = store
        .submit(
            &principal,
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new(super::trust_answer_key(&execution, 1))
                    .expect("key"),
                action: CommandAction::Key { key: NamedKey::Y },
            },
        )
        .expect("existing slot 0");
    assert!(matches!(
        command_outcome(&store, slot0_cmd),
        Some(Outcome::Failed(_))
    ));
    let r1_cmd = store
        .submit(
            &principal,
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new(super::trust_answer_key_for(&execution, 1, 1))
                    .expect("r1 key"),
                action: CommandAction::Key { key: NamedKey::Y },
            },
        )
        .expect("existing r1");
    assert_eq!(command_outcome(&store, r1_cmd), Some(Outcome::Succeeded));
}

#[test]
fn trust_dialog_retry_caps_durably_across_restarts() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
    let snap_yes = styled_claude_trust(true);
    let snap_no = styled_claude_trust(false);
    store.set_snapshot(&terminal, snap_yes.clone());
    {
        let mut shifts = host.shifts.lock().expect("arm shifts");
        shifts.push_back((terminal.clone(), snap_no.clone()));
        shifts.push_back((terminal.clone(), snap_yes.clone()));
    }

    let mut bridge1 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester-1"),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge1, &store, || {
        count_abort_steps(&store, &execution) >= 4
    });
    drop(bridge1);
    store.expire_leases();

    {
        let mut shifts = host.shifts.lock().expect("arm final shifts");
        shifts.push_back((terminal.clone(), snap_no));
        shifts.push_back((terminal, snap_yes));
    }
    let mut bridge2 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host,
        BridgeConfig::new("tester-2"),
    )
    .with_clock(clock);
    drive_work(&mut bridge2, &store, || {
        command_outcome(&store, id).is_some()
    });
    match command_outcome(&store, id) {
        Some(Outcome::Failed(why)) => {
            assert!(why.contains("answer trust dialog"), "{why}");
            assert!(why.contains("guard_mismatch"), "{why}");
        }
        other => panic!("expected durable retry cap failure, got {other:?}"),
    }
    assert!(store.key_chord_batches().is_empty());
}

#[test]
fn follow_screen_merges_witness_from_tui_snapshot() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let mut config = agy_config(Some("gemini-3.8-pro"));
    config.engine_view = EngineViewPolicy::Off;
    let id = submit_agy_start_on(&store, "hello", Some("gemini-3.8-pro"));
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
    store.set_pane(&terminal, &agy_idle());

    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        config,
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));

    // Clear the streaming `terminals.agent()` reading so `follow_screen` must rely on the
    // structured `TuiSnapshot` witness (`snap.to_agent_reading()`).
    host.clear();
    let snap = crate::tui::TuiSnapshot::from_styled_vt(
        crate::tui::RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: crate::tui::TerminalLiveState::Live { pid: Some(9) },
            title: None,
            raw_vt: "\x1b[H\x1b[2JRun command?\r\n\x1b[0;7m  1. Yes\x1b[0m\r\n  2. No\r\n\x1b[?9001l",
        },
        crate::tui::SnapshotObservation {
            agent: Some("agy".to_string()),
            agent_status: crate::port::AgentStatus::Blocked,
            rule: Some("permission_prompt".to_string()),
            blocker_visible: true,
        },
    );
    store.set_snapshot(&terminal, snap);
    clock.advance(bridge.config.screen_refresh);
    bridge.poll().expect("follow_screen via snapshot");

    let observed: Vec<(ScreenState, String, Option<String>)> = records(&store)
        .into_iter()
        .filter_map(|record| match record.event.kind {
            EventKind::ScreenObserved { state, evidence } => {
                Some((state, evidence, record.event.source_event_id))
            }
            _ => None,
        })
        .collect();
    assert!(
        observed.iter().any(|(state, evidence, key)| {
            *state == ScreenState::Permission
                && evidence == "herdr agy: blocked (permission_prompt)"
                && key.is_none()
        }),
        "TuiSnapshot witness must promote Permission in follow_screen without a fake hs key: {observed:?}"
    );
}

#[test]
fn gone_runner_with_absent_foreign_workspace_ends_without_stalling() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = store.clone();
    let mut config = BridgeConfig::new("gc-foreign-bridge");
    config.recover_worker_leases = false;
    let agent = AgentId::new("agent_foreign_1").expect("agent");
    let session = SessionId::new("session_foreign_1").expect("session");
    let execution = ExecutionId::new("exec_foreign_1").expect("execution");
    let foreign_ws =
        WorkspaceId::new("agent_foreign_1:/workspaces/agent_foreign_1").expect("foreign workspace");

    store
        .append(crate::event::NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: Some(execution.clone()),
            source: Source::Bridge,
            source_event_id: Some(format!("{execution}:started")),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: foreign_ws.clone(),
                command_id: CommandId(1),
                fork: None,
                model: crate::event::ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .expect("append execution.started");

    let mut bridge =
        Bridge::new(store.clone(), store.clone(), store.clone(), host, config).with_clock(clock);

    assert!(!store.is_mounted(&foreign_ws));
    let tick = bridge.tick().expect("single bridge tick");
    assert!(!bridge.ends_pending(), "end must finish without stalling");

    let kinds: Vec<EventKind> = records(&store).into_iter().map(|r| r.event.kind).collect();
    assert!(
        !kinds
            .iter()
            .any(|k| matches!(k, EventKind::ExecutionEndStalled { .. })),
        "must not emit execution.end_stalled for gone runner with absent workspace: {kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| matches!(
            k,
            EventKind::ExecutionEnded {
                cause: crate::event::EndCause::Lost,
                evidence: Some(ev),
                ..
            } if ev.contains("workspace absent on this host")
        )),
        "expected immediate execution.ended (Lost) with absent workspace evidence, got: {kinds:?}, warnings: {:?}",
        tick.warnings
    );
}
