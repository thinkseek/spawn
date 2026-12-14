#![cfg(test)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::fakes::{ShiftingHost, styled_claude_trust, submit_key};
use super::hosts::{Counted, READY};
use super::rig::{command_outcome, drive_work, submit_resumable_start};
use super::{Bridge, BridgeConfig, RESOLVE_PRINCIPAL};
use crate::command::{NamedKey, Outcome};
use crate::event::{CommandStep, EventKind, GlobalPosition};
use crate::id::{CommandId, ExecutionId, TerminalName};
use crate::memory::MemoryStore;
use crate::port::{EventLog, KeyGuard, TerminalHost};
use crate::time::{ManualClock, Timestamp};
use crate::tui::{
    KeyChordSequence, RawStyledSnapshot, SnapshotObservation, TerminalLiveState, TuiSnapshot,
};

fn test_bridge(
    clock: Arc<ManualClock>,
    store: &Arc<MemoryStore>,
    host: Arc<dyn TerminalHost>,
) -> Bridge {
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host,
        BridgeConfig::new("tester"),
    )
    .with_clock(clock)
}

fn shifting_fixture() -> (
    Arc<MemoryStore>,
    Arc<ShiftingHost>,
    Bridge,
    CommandId,
    ExecutionId,
    TerminalName,
) {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Arc::new(ShiftingHost {
        inner: store.clone(),
        shifts: Mutex::new(VecDeque::new()),
    });
    let id = submit_resumable_start(&store, 1, "work", READY);
    let execution = ExecutionId::for_command(id);
    let terminal = TerminalName::for_execution(&execution);
    let bridge = test_bridge(clock, &store, host.clone());
    (store, host, bridge, id, execution, terminal)
}

fn styled_vt(raw_vt: &str) -> TuiSnapshot {
    TuiSnapshot::from_styled_vt(
        RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: TerminalLiveState::Live { pid: Some(7) },
            title: None,
            raw_vt,
        },
        SnapshotObservation::default(),
    )
}

fn arm_shift(host: &ShiftingHost, terminal: TerminalName, snap: TuiSnapshot) {
    host.shifts
        .lock()
        .expect("arm shift")
        .push_back((terminal, snap));
}

fn run_until_done(bridge: &mut Bridge, store: &Arc<MemoryStore>, id: CommandId) -> Option<Outcome> {
    drive_work(bridge, store, || command_outcome(store, id).is_some());
    command_outcome(store, id)
}

#[test]
fn trust_dialog_uses_styled_snapshot_screen_guard_cas_and_sends_single_chord_batch() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let (snap_no, snap_yes) = (styled_claude_trust(false), styled_claude_trust(true));
    assert_eq!(snap_no.plain_text(), snap_yes.plain_text());
    assert_ne!(snap_no.guard(), snap_yes.guard());

    store.set_snapshot(&terminal, snap_no);
    let mut bridge = test_bridge(clock, &store, host);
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

    drive_work(&mut bridge, &store, || store.key_chord_batches().len() == 1);
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].0, terminal);
    assert_eq!(
        batches[0].1,
        KeyChordSequence::from_legacy_keys(&crate::screen::TRUST_KEYS).expect("trust chords")
    );
    assert!(
        snap_yes.dialog_guard().is_none(),
        "borderless trust prompt must fail closed to FullScreen guard"
    );
    assert_eq!(batches[0].2, Some(KeyGuard::FullScreen(snap_yes.guard())));

    store.set_pane(&terminal, READY);
    assert_eq!(
        run_until_done(&mut bridge, &store, id),
        Some(Outcome::Succeeded)
    );
}

#[test]
fn resolver_key_command_fails_closed_on_screen_guard_mismatch() {
    let (store, host, mut bridge, id, execution, terminal) = shifting_fixture();
    run_until_done(&mut bridge, &store, id);

    let snap1 = styled_vt(
        "\x1b[H\x1b[2JDo you want to proceed?\r\n\x1b[0;7m❯ 1. Yes\x1b[0m\r\n  2. No\r\n\x1b[?9001l",
    );
    assert!(
        snap1.dialog_guard().is_none(),
        "borderless snapshot must fail closed to FullScreen guard"
    );
    let snap2 = styled_vt(
        "\x1b[H\x1b[2JDo you want to proceed?\r\n  1. Yes\r\n\x1b[0;7m❯ 2. No\x1b[0m\r\n\x1b[?9001l",
    );
    store.set_snapshot(&terminal, snap1);
    arm_shift(&host, terminal, snap2);

    let cmd = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:deadbeef:1:1"),
        NamedKey::Digit1,
    );
    match run_until_done(&mut bridge, &store, cmd) {
        Some(Outcome::Failed(why)) => assert!(why.contains("guard_mismatch"), "{why}"),
        other => panic!("expected Outcome::Failed(guard_mismatch), got {other:?}"),
    }
    assert!(
        store.key_chord_batches().is_empty(),
        "guard mismatch must abort key delivery"
    );
}

#[test]
fn trust_dialog_transient_guard_drift_retries_then_succeeds() {
    let (store, host, mut bridge, id, _, terminal) = shifting_fixture();
    store.set_snapshot(&terminal, styled_claude_trust(true));
    arm_shift(&host, terminal.clone(), styled_claude_trust(false));

    drive_work(&mut bridge, &store, || store.key_chord_batches().len() == 1);
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    let retried = styled_claude_trust(false);
    assert!(
        retried.dialog_guard().is_none(),
        "borderless trust prompt must fail closed to FullScreen guard"
    );
    assert_eq!(batches[0].2, Some(KeyGuard::FullScreen(retried.guard())));

    store.set_pane(&terminal, READY);
    assert_eq!(
        run_until_done(&mut bridge, &store, id),
        Some(Outcome::Succeeded)
    );
}

#[test]
fn trust_dialog_persistent_guard_drift_fails_closed_at_retry_cap() {
    let (store, host, mut bridge, id, _, terminal) = shifting_fixture();
    let (snap_yes, snap_no) = (styled_claude_trust(true), styled_claude_trust(false));
    store.set_snapshot(&terminal, snap_yes.clone());
    for i in 0..=(super::MAX_TRUST_GUARD_RETRIES + 2) {
        arm_shift(
            &host,
            terminal.clone(),
            if i % 2 == 0 {
                snap_no.clone()
            } else {
                snap_yes.clone()
            },
        );
    }
    match run_until_done(&mut bridge, &store, id) {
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
) -> TuiSnapshot {
    let (f_hl, f_rst, s_hl, s_rst) = if select_second {
        ("", "", "\x1b[0;7m", "\x1b[0m")
    } else {
        ("\x1b[0;7m", "\x1b[0m", "", "")
    };
    styled_vt(&format!(
        "\x1b[H\x1b[2J{spinner} Working ({timer})\r\n────────────────────\r\nDo you want to proceed?\r\n\
         {f_hl}❯ 1. Yes{f_rst}\r\n{s_hl}  2. No{s_rst}\r\nEnter to confirm · Esc to cancel\r\n\
         ────────────────────\r\n\x1b[0;7m [status] elapsed {timer} \x1b[0m\r\n\x1b[1;{cursor_col}H\x1b[?9001l"
    ))
}

#[test]
fn resolver_key_press_tolerates_spinner_jitter_but_rejects_selection_shift() {
    let (store, host, mut bridge, id, execution, terminal) = shifting_fixture();
    run_until_done(&mut bridge, &store, id);

    let (initial, tick) = (
        spinner_dialog_vt("⠋", "00:01", 2, false),
        spinner_dialog_vt("⠹", "00:08", 11, false),
    );
    assert_ne!(initial.guard(), tick.guard());
    store.set_snapshot(&terminal, initial.clone());
    arm_shift(&host, terminal.clone(), tick);

    let cmd1 = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:spinner_ok:1:1"),
        NamedKey::Digit1,
    );
    assert_eq!(
        run_until_done(&mut bridge, &store, cmd1),
        Some(Outcome::Succeeded)
    );
    let batches = store.key_chord_batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0].2,
        Some(KeyGuard::Dialog(
            initial.dialog_guard().expect("dialog guard")
        ))
    );

    arm_shift(&host, terminal, spinner_dialog_vt("⠹", "00:09", 11, true));
    let cmd2 = submit_key(
        &store,
        RESOLVE_PRINCIPAL,
        &format!("resolve:{execution}:session_1:shift_abort:1:1"),
        NamedKey::Digit1,
    );
    match run_until_done(&mut bridge, &store, cmd2) {
        Some(Outcome::Failed(why)) => assert!(why.contains("guard_mismatch"), "{why}"),
        other => panic!("expected Outcome::Failed(guard_mismatch), got {other:?}"),
    }
    assert_eq!(store.key_chord_batches().len(), 1);
    let cmd2_steps: Vec<CommandStep> = store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .filter_map(|r| match r.event.kind {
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
