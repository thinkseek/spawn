#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::READY;
use super::rig::{command_outcome, resumable_agent, resumable_session, submit_resumable_start};
use super::{Bridge, BridgeConfig};
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::ENGINE;
use crate::id::{BranchName, CommandId, IdempotencyKey, Principal};
use crate::memory::MemoryStore;
use crate::port::CommandQueue;
use crate::time::{ManualClock, Timestamp};

#[test]
fn tick_report_records_single_retried_start_as_one_distinct_command_id() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "say hello", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);

    let (first, _) = bridge.work().expect("pass 1");
    assert_eq!(first.commands, 1);
    assert_eq!(first.command_ids, vec![id]);
    assert!(bridge.starts_pending());

    let mut seen: BTreeSet<CommandId> = first.command_ids.iter().copied().collect();
    let mut total_claims = first.commands;
    store.expire_leases();
    mounts.release(&branch);
    for attempt in 0..1_024 {
        if command_outcome(&store, id).is_some() {
            break;
        }
        let (report, _) = bridge.work().expect("follow-up pass");
        assert_eq!(report.command_ids.len(), report.commands);
        total_claims += report.commands;
        seen.extend(report.command_ids.iter().copied());
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert!(
        total_claims >= 2,
        "expected multiple claims, got {total_claims}"
    );
    assert_eq!(seen, BTreeSet::from([id]));
}

#[test]
fn tick_report_records_two_distinct_command_ids_for_queued_starts_on_one_session() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let start_1 = submit_resumable_start(&store, 1, "say hello", READY);
    let start_2 = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new("start-2-queued").expect("key"),
                action: CommandAction::Start {
                    engine: ENGINE.to_string(),
                    prompt: "never".to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit start-2");
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);

    let (first, _) = bridge.work().expect("pass 1");
    assert_eq!(first.commands, 1);
    assert_eq!(first.command_ids, vec![start_1]);
    assert!(bridge.starts_pending());
    assert_eq!(command_outcome(&store, start_2), None);

    let mut seen: BTreeSet<CommandId> = first.command_ids.iter().copied().collect();
    store.expire_leases();
    mounts.release(&branch);
    for attempt in 0..1_024 {
        if command_outcome(&store, start_1).is_some() && command_outcome(&store, start_2).is_some()
        {
            break;
        }
        let (report, _) = bridge.work().expect("follow-up pass");
        assert_eq!(report.command_ids.len(), report.commands);
        seen.extend(report.command_ids.iter().copied());
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    assert_eq!(command_outcome(&store, start_1), Some(Outcome::Succeeded));
    let Some(Outcome::Failed(reason)) = command_outcome(&store, start_2) else {
        panic!("expected start-2 to fail");
    };
    assert!(reason.contains("already runs an execution"), "{reason}");
    assert_eq!(seen, BTreeSet::from([start_1, start_2]));
}
