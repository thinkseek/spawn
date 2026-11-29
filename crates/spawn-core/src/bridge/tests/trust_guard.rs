#![cfg(test)]

use std::sync::{Arc, Mutex};

use super::fakes::{ShiftingHost, styled_claude_trust, submit_key};
use super::hosts::{Counted, READY};
use super::rig::{command_outcome, drive_work, submit_resumable_start};
use super::{Bridge, BridgeConfig, RESOLVE_PRINCIPAL};
use crate::command::{NamedKey, Outcome};
use crate::event::{CommandStep, EventKind, GlobalPosition};
use crate::id::{ExecutionId, TerminalName};
use crate::memory::MemoryStore;
use crate::port::EventLog;
use crate::time::{ManualClock, Timestamp};

#[test]
fn trust_dialog_uses_styled_snapshot_screen_guard_cas_and_sends_single_chord_batch() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let snap_no = styled_claude_trust(false);
    let snap_yes = styled_claude_trust(true);
    assert_eq!(snap_no.plain_text(), snap_yes.plain_text());
    assert_ne!(snap_no.guard(), snap_yes.guard());

    // Start on `snap_no`: first read records `snap_no.guard()`, then highlight moves to
    // `snap_yes` with identical plain text — Bridge must wait for two equal guards.
    store.set_snapshot(&terminal, snap_no);
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);

    bridge.work().expect("first trust read");
    store.expire_leases();
    assert!(store.key_chord_batches().is_empty());

    store.set_snapshot(&terminal, snap_yes.clone());
    bridge.work().expect("second read sees guard shift");
    store.expire_leases();
    assert!(
        store.key_chord_batches().is_empty(),
        "different ScreenGuard on identical plain lines must not answer yet"
    );

    // Third read confirms `snap_yes.guard()` and delivers ONE KeyChordSequence batch with CAS guard.
    drive_work(&mut bridge, &store, || store.key_chord_batches().len() == 1);
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].0, terminal);
    assert_eq!(
        batches[0].1,
        crate::tui::KeyChordSequence::from_legacy_keys(&crate::screen::TRUST_KEYS)
            .expect("trust chords")
    );
    assert!(
        snap_yes.dialog_guard().is_none(),
        "borderless trust prompt must fail closed to FullScreen guard"
    );
    assert_eq!(
        batches[0].2,
        Some(crate::port::KeyGuard::FullScreen(snap_yes.guard()))
    );

    store.set_pane(&terminal, READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
}

#[test]
fn resolver_key_command_fails_closed_on_screen_guard_mismatch() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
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

    let snap1 = crate::tui::TuiSnapshot::from_styled_vt(
        crate::tui::RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: crate::tui::TerminalLiveState::Live { pid: Some(7) },
            title: None,
            raw_vt: "\x1b[H\x1b[2JDo you want to proceed?\r\n\x1b[0;7m❯ 1. Yes\x1b[0m\r\n  2. No\r\n\x1b[?9001l",
        },
        crate::tui::SnapshotObservation::default(),
    );
    assert!(
        snap1.dialog_guard().is_none(),
        "borderless snapshot must fail closed to FullScreen guard"
    );
    let snap2 = crate::tui::TuiSnapshot::from_styled_vt(
        crate::tui::RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: crate::tui::TerminalLiveState::Live { pid: Some(7) },
            title: None,
            raw_vt: "\x1b[H\x1b[2JDo you want to proceed?\r\n  1. Yes\r\n\x1b[0;7m❯ 2. No\x1b[0m\r\n\x1b[?9001l",
        },
        crate::tui::SnapshotObservation::default(),
    );
    store.set_snapshot(&terminal, snap1);
    host.shifts
        .lock()
        .expect("arm shift")
        .push_back((terminal, snap2));

    let cmd = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:deadbeef:1:1"),
        NamedKey::Digit1,
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd).is_some()
    });
    match command_outcome(&store, cmd) {
        Some(Outcome::Failed(why)) => {
            assert!(why.contains("guard_mismatch"), "{why}");
        }
        other => panic!("expected Outcome::Failed(guard_mismatch), got {other:?}"),
    }
    assert!(
        store.key_chord_batches().is_empty(),
        "guard mismatch must abort key delivery"
    );
}

#[test]
fn trust_dialog_transient_guard_drift_retries_then_succeeds() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let snap_yes = styled_claude_trust(true);
    let snap_no = styled_claude_trust(false);
    store.set_snapshot(&terminal, snap_yes);
    host.shifts
        .lock()
        .expect("arm shift")
        .push_back((terminal.clone(), snap_no));

    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host,
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);

    // First two stabilized reads see `snap_yes`; send shifts to `snap_no` -> retries on `snap_no`.
    drive_work(&mut bridge, &store, || store.key_chord_batches().len() == 1);
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    let retried = styled_claude_trust(false);
    assert!(
        retried.dialog_guard().is_none(),
        "borderless trust prompt must fail closed to FullScreen guard"
    );
    assert_eq!(
        batches[0].2,
        Some(crate::port::KeyGuard::FullScreen(retried.guard()))
    );

    store.set_pane(&terminal, READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
}

#[test]
fn trust_dialog_persistent_guard_drift_fails_closed_at_retry_cap() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let snap_yes = styled_claude_trust(true);
    let snap_no = styled_claude_trust(false);
    store.set_snapshot(&terminal, snap_yes.clone());
    let mut shifts = host.shifts.lock().expect("arm shifts");
    for i in 0..=(super::MAX_TRUST_GUARD_RETRIES + 2) {
        let next = if i % 2 == 0 {
            snap_no.clone()
        } else {
            snap_yes.clone()
        };
        shifts.push_back((terminal.clone(), next));
    }
    drop(shifts);

    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host,
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);

    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    match command_outcome(&store, id) {
        Some(Outcome::Failed(why)) => {
            assert!(why.contains("answer trust dialog"), "{why}");
            assert!(why.contains("guard_mismatch"), "{why}");
        }
        other => panic!("expected bounded trust failure, got {other:?}"),
    }
    assert!(store.key_chord_batches().is_empty());
}

fn spinner_dialog_vt(
    spinner: &str,
    timer: &str,
    cursor_col: u8,
    select_second: bool,
) -> crate::tui::TuiSnapshot {
    let (first_hl, first_rst, second_hl, second_rst) = if select_second {
        ("", "", "\x1b[0;7m", "\x1b[0m")
    } else {
        ("\x1b[0;7m", "\x1b[0m", "", "")
    };
    let raw_vt = format!(
        "\x1b[H\x1b[2J{spinner} Working ({timer})\r\n\
             ────────────────────\r\n\
             Do you want to proceed?\r\n\
             {first_hl}❯ 1. Yes{first_rst}\r\n\
             {second_hl}  2. No{second_rst}\r\n\
             Enter to confirm · Esc to cancel\r\n\
             ────────────────────\r\n\
             \x1b[0;7m [status] elapsed {timer} \x1b[0m\r\n\
             \x1b[1;{cursor_col}H\x1b[?9001l"
    );
    crate::tui::TuiSnapshot::from_styled_vt(
        crate::tui::RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: crate::tui::TerminalLiveState::Live { pid: Some(7) },
            title: None,
            raw_vt: &raw_vt,
        },
        crate::tui::SnapshotObservation::default(),
    )
}

#[test]
fn resolver_key_press_tolerates_spinner_jitter_but_rejects_selection_shift() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(std::collections::VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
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

    let initial = spinner_dialog_vt("⠋", "00:01", 2, false);
    let tick = spinner_dialog_vt("⠹", "00:08", 11, false);
    assert_ne!(initial.guard(), tick.guard());
    store.set_snapshot(&terminal, initial.clone());
    host.shifts
        .lock()
        .expect("arm spinner tick")
        .push_back((terminal.clone(), tick));

    let cmd1 = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:spinner_ok:1:1"),
        NamedKey::Digit1,
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd1).is_some()
    });
    assert_eq!(command_outcome(&store, cmd1), Some(Outcome::Succeeded));
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0].2,
        Some(crate::port::KeyGuard::Dialog(
            initial.dialog_guard().expect("dialog guard")
        ))
    );

    let shifted = spinner_dialog_vt("⠹", "00:09", 11, true);
    host.shifts
        .lock()
        .expect("arm selection shift")
        .push_back((terminal, shifted));
    let cmd2 = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:shift_abort:1:1"),
        NamedKey::Digit1,
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd2).is_some()
    });
    match command_outcome(&store, cmd2) {
        Some(Outcome::Failed(why)) => assert!(why.contains("guard_mismatch"), "{why}"),
        other => panic!("expected Outcome::Failed(guard_mismatch), got {other:?}"),
    }
    assert_eq!(store.key_chord_batches().len(), 1);
    let cmd2_steps: Vec<CommandStep> = store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .filter_map(|record| match record.event.kind {
            EventKind::CommandStepped {
                command_id, step, ..
            } if command_id == cmd2 => Some(step),
            _ => None,
        })
        .collect();
    assert_eq!(
        cmd2_steps,
        vec![CommandStep::Pressing, CommandStep::PressAborted]
    );
}
