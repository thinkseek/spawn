#![cfg(test)]

use std::sync::Arc;

use super::agy_rig::records;
use super::fakes::submit_key;
use super::hosts::{BUSY, Counted, READY};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig, RESOLVE_PRINCIPAL, trust_answer_key, waits};
use crate::command::{CommandAction, NamedKey, Outcome, Submission};
use crate::event::{CommandStep, EventKind, GlobalPosition};
use crate::id::{CommandId, ExecutionId, IdempotencyKey, Principal, TerminalName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, TerminalHost};
use crate::time::{ManualClock, Timestamp};

#[test]
fn an_unready_start_does_not_delay_another_sessions_prompt() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 16;
    config.ready_attempts = 40;
    let a = submit_resumable_start(&store, 1, "A's prompt", BUSY);
    let b = submit_resumable_start(&store, 2, "B's prompt", READY);
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        config,
    )
    .with_clock(clock);

    drive_work(&mut bridge, &store, || command_outcome(&store, b).is_some());
    assert_eq!(command_outcome(&store, b), Some(Outcome::Succeeded));
    assert_eq!(command_outcome(&store, a), None, "A is still unready");
    assert!(
        host.captures() < 40,
        "B did not wait for A's whole readiness budget: {} captures",
        host.captures()
    );
    let records = store.read_global(GlobalPosition(0), 1_000).expect("read");
    assert!(!records.iter().any(|record| {
        matches!(
            record.event.kind,
            EventKind::CommandStepped {
                command_id,
                step: CommandStep::Waiting,
                ..
            } if command_id == a || command_id == b
        )
    }));
    let pane = host
        .inner
        .capture_tail(
            &TerminalName::for_execution(&ExecutionId::for_command(b)),
            &WorkspaceId::new("1:/workspaces/1").expect("workspace"),
            super::TAIL_LINES,
        )
        .expect("pane");
    assert!(pane.contains("B's prompt"), "{pane}");

    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(a)),
        READY,
    );
    drive_work(&mut bridge, &store, || command_outcome(&store, a).is_some());
    assert_eq!(command_outcome(&store, a), Some(Outcome::Succeeded));
}

#[test]
fn a_trust_dialog_is_confirmed_once_across_resumable_claims() {
    const TRUST: &str = "Quick safety check: Is this a project you created or one you trust?\n\
                             y. Yes, I trust this folder\n\
                             n. No, exit\n\
                             Enter y/n:\n\
                             Enter to confirm · Esc to cancel\n";
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let id = submit_resumable_start(&store, 1, "work", TRUST);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        host.keys().len() == crate::screen::TRUST_KEYS.len()
    });
    assert_eq!(command_outcome(&store, id), None);

    // Another claim sees the same dialog. The retained `answered_trust`
    // bit prevents a second confirmation landing in the future input box.
    bridge.work().expect("one more claim");
    store.expire_leases();
    assert_eq!(host.keys().len(), crate::screen::TRUST_KEYS.len());
    store.set_pane(&terminal, READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let expected: Vec<String> = crate::screen::TRUST_KEYS
        .iter()
        .map(|key| (*key).to_string())
        .collect();
    assert_eq!(host.keys(), expected);
    assert!(!bridge.prompting.contains_key(&id));

    // The answer is on the record (PR 3): one `key` command a key, of
    // `spawn-resolve`, keyed by the execution, recorded pressing and
    // pressed, then finished once the start was done, with nothing
    // pressed again. Submitting a key again returns the same command.
    let execution = ExecutionId::for_command(id);
    let principal = Principal::new(RESOLVE_PRINCIPAL).expect("principal");
    for (at, key) in crate::screen::TRUST_KEYS.iter().enumerate() {
        let named = crate::tui::KeyChord::from_legacy_key_name(key)
            .expect("valid key")
            .to_named_key()
            .expect("a named key");
        let command = store
            .submit(
                &principal,
                &Submission {
                    agent_id: resumable_agent(1),
                    session_id: resumable_session(1),
                    idempotency_key: IdempotencyKey::new(trust_answer_key(&execution, at + 1))
                        .expect("key"),
                    action: CommandAction::Key { key: named },
                },
            )
            .expect("the same command");
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, command).is_some()
        });
        assert_eq!(command_outcome(&store, command), Some(Outcome::Succeeded));
        let steps: Vec<CommandStep> = store
            .read_global(GlobalPosition(0), 100_000)
            .expect("read")
            .into_iter()
            .filter_map(|record| match record.event.kind {
                EventKind::CommandStepped {
                    command_id, step, ..
                } if command_id == command => Some(step),
                _ => None,
            })
            .collect();
        assert_eq!(steps, vec![CommandStep::Pressing, CommandStep::Pressed]);
    }
    assert_eq!(host.keys(), expected, "nothing pressed twice");
}

/// `SPAWN_AUTO_APPROVE=off` (`auto_trust = false`): the trust dialog is
/// not answered, no command is submitted for it, and the wait fails
/// naming the dialog and the switch; once a person answers it (the pane
/// ready), the prompt is typed.
#[test]
fn with_auto_trust_off_the_trust_dialog_is_left_to_a_person() {
    const TRUST: &str = "Quick safety check: Is this a project you created or one you trust?\n\
                             y. Yes, I trust this folder\n\
                             n. No, exit\n\
                             Enter y/n:\n\
                             Enter to confirm · Esc to cancel\n";
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let id = submit_resumable_start(&store, 1, "work", TRUST);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let mut config = BridgeConfig::new("tester");
    config.auto_trust = false;
    config.ready_attempts = 6;
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        config,
    )
    .with_clock(clock.clone());
    for _ in 0..3 {
        bridge.work().expect("work");
        store.expire_leases();
    }
    assert!(host.keys().is_empty(), "nothing pressed");
    assert_eq!(command_outcome(&store, id), None, "still waiting");
    store.set_pane(&terminal, READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert!(host.keys().is_empty(), "still nothing pressed");
    let resolver_commands = records(&store)
        .into_iter()
        .filter(|record| matches!(record.event.kind, EventKind::CommandAccepted { .. }))
        .count();
    assert_eq!(resolver_commands, 1, "the start alone: no key command");

    // Never answered: the wait fails naming the dialog and the switch.
    let other = submit_resumable_start(&store, 2, "work", TRUST);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, other).is_some()
    });
    match command_outcome(&store, other) {
        Some(Outcome::Failed(why)) => {
            assert!(
                why.contains("trust dialog") && why.contains("SPAWN_AUTO_APPROVE=off"),
                "{why}"
            );
        }
        outcome => panic!("a failed wait, not {outcome:?}"),
    }
    assert!(host.keys().is_empty());
}

/// A person and the resolver both answer one dialog (design section 8,
/// PR 3 pitfall 2), on the in-memory host: the person's key, pressed
/// first, moves the dialog on, so the resolver's key, submitted after
/// it, presses nothing (`Failed`, no `pressing`), although the pane
/// still draws the dialog. Inputs of `spawn-resolve` would be refused
/// like any loop's, but a key never waits for a turn: listing it changes
/// no input rule.
#[test]
fn a_human_and_the_resolver_answering_one_dialog_each_press_once_in_order() {
    let (store, host, mut bridge, execution) = resolver_rig(PROCEED);
    let human = submit_key(&store, "human", "approve-1:1", NamedKey::Digit1);
    let resolver_key = format!("resolve:{execution}:session_1:0000000000000001:1:1");
    let resolver = submit_key(&store, RESOLVE_PRINCIPAL, &resolver_key, NamedKey::Digit1);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, resolver).is_some()
    });
    assert_eq!(command_outcome(&store, human), Some(Outcome::Succeeded));
    assert_eq!(
        command_outcome(&store, resolver),
        Some(Outcome::Failed(super::GONE_DIALOG.to_string()))
    );
    assert_eq!(host.keys(), vec!["1".to_string()], "the person's key only");
    assert!(steps_of(&store, resolver).is_empty(), "no pressing");
    assert_eq!(
        submit_key(&store, RESOLVE_PRINCIPAL, &resolver_key, NamedKey::Digit1),
        resolver
    );
    bridge.work().expect("one more claim");
    assert_eq!(host.keys().len(), 1, "a resubmitted answer presses nothing");
    assert!(!waits(RESOLVE_PRINCIPAL), "a loop principal");
    assert!(waits("human"));
}

/// A resolver's key whose dialog is gone (the pane is at its prompt)
/// presses nothing and records no `pressing`; one whose dialog still
/// shows, with nothing pressed since, is pressed.
#[test]
fn a_resolver_key_whose_dialog_is_gone_presses_nothing() {
    let (store, host, mut bridge, execution) = resolver_rig(READY);
    let gone = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:0000000000000002:1:1"),
        NamedKey::Digit1,
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, gone).is_some()
    });
    assert_eq!(
        command_outcome(&store, gone),
        Some(Outcome::Failed(super::GONE_DIALOG.to_string()))
    );
    assert!(host.keys().is_empty());
    assert!(steps_of(&store, gone).is_empty());
    store.set_pane(&TerminalName::for_execution(&execution), PROCEED);
    let shown = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:0000000000000003:1:1"),
        NamedKey::Digit1,
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, shown).is_some()
    });
    assert_eq!(command_outcome(&store, shown), Some(Outcome::Succeeded));
    assert_eq!(host.keys(), vec!["1".to_string()]);
    assert_eq!(
        steps_of(&store, shown),
        vec![CommandStep::Pressing, CommandStep::Pressed]
    );
}

/// Claude Code's numbered dialog at its prompt position.
const PROCEED: &str = "Do you want to proceed?\n$ 1. Yes\n  2. No\n";

/// A started Claude Code execution (session 1) whose pane then shows
/// `pane`, and the execution.
fn resolver_rig(pane: &str) -> (Arc<MemoryStore>, Arc<Counted>, Bridge, ExecutionId) {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    store.set_pane(&terminal, pane);
    (store, host, bridge, ExecutionId::for_command(id))
}

fn steps_of(store: &Arc<MemoryStore>, command: CommandId) -> Vec<CommandStep> {
    store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .filter_map(|record| match record.event.kind {
            EventKind::CommandStepped {
                command_id, step, ..
            } if command_id == command => Some(step),
            _ => None,
        })
        .collect()
}
