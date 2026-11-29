#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::agy_rig::{
    AGY_RULE, agy_config, agy_idle, agy_reading, agy_working, records, submit_agy_start,
};
use super::hosts::{BUSY, DIALOG, READY, Witnessed};
use super::rig::{
    PINNED_SEQUENCE, TOOL_LINE, TURN_LINE, World, command_outcome, drive_work,
    submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::Outcome;
use crate::event::{EventKind, GlobalPosition};
use crate::id::{ExecutionId, TerminalName};
use crate::memory::MemoryStore;
use crate::port::EventLog;
use crate::screen::ScreenState;
use crate::time::{ManualClock, Timestamp};

/// Issue #91 P2 PR 2: on a host that reads no agent (tmux, in memory),
/// Claude Code's execution records exactly what it did before the host's
/// second witness existed: every event, in order, with its source and
/// key, through a start, a turn that runs, a dialog, the turn's end and
/// a busy screen recorded again after `screen_refresh`. The expected
/// sequence is the one the base (a2f1ab397) records.
#[test]
fn claude_on_a_host_without_agent_readings_records_what_it_did_before() {
    let mut world = World::new();
    world.set_pane(BUSY);
    world.engine_writes(TOOL_LINE);
    for _ in 0..4 {
        world.advance(600);
        world.tick();
    }
    world.set_pane(DIALOG);
    for _ in 0..3 {
        world.advance(31_000);
        world.tick();
    }
    world.set_pane(BUSY);
    for _ in 0..3 {
        world.advance(31_000);
        world.tick();
    }
    world.engine_writes(TURN_LINE);
    world.set_pane(READY);
    for _ in 0..4 {
        world.advance(600);
        world.tick();
    }
    let sequence: Vec<String> = world
        .store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read")
        .into_iter()
        .map(|record| {
            let state = match &record.event.kind {
                EventKind::ScreenObserved { state, evidence } => {
                    format!(" {state:?} {evidence:?}")
                }
                _ => String::new(),
            };
            format!(
                "{} {:?} {} {}{state}",
                record.event.kind.name(),
                record.event.source,
                record
                    .event
                    .execution_id
                    .as_ref()
                    .map_or("-", |execution| execution.as_str()),
                record.event.source_event_id.as_deref().unwrap_or("-"),
            )
        })
        .collect();
    let expected: &[&str] = &PINNED_SEQUENCE;
    assert_eq!(sequence, expected, "actual:\n{sequence:#?}");
}

fn screens_with_keys(store: &Arc<MemoryStore>) -> Vec<(ScreenState, Option<String>)> {
    records(store)
        .into_iter()
        .filter_map(|record| match record.event.kind {
            EventKind::ScreenObserved { state, .. } => Some((state, record.event.source_event_id)),
            _ => None,
        })
        .collect()
}

/// A Bridge over the agy start of [`submit_agy_start`] with a witness at
/// `seq` 1, started until the start is done and the ready pane keyed.
fn n12_rig() -> (
    Arc<ManualClock>,
    Arc<MemoryStore>,
    Arc<Witnessed>,
    TerminalName,
    Bridge,
) {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    store.set_terminal_server(crate::port::ServerSeen::Answers(Some(
        crate::port::TerminalServer {
            pid: 77,
            started_at_ms: 1_700,
        },
    )));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let id = submit_agy_start(&store, "");
    let mut bridge = n12_bridge(&clock, &store, &host);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    bridge.poll().expect("poll");
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    (clock, store, host, terminal, bridge)
}

fn n12_bridge(clock: &Arc<ManualClock>, store: &Arc<MemoryStore>, host: &Arc<Witnessed>) -> Bridge {
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        agy_config(Some("gemini-3.8-flash-low")),
    )
    .with_clock(clock.clone());
    bridge.recover().expect("recover");
    bridge
}

fn agy_drafted() -> String {
    format!("Antigravity CLI 1.5.14\n{AGY_RULE}\n> half a thought\n{AGY_RULE}\n? for shortcuts\n")
}

/// Carry list N12 (a): ready (keyed by `seq` 1), then a draft under the
/// same `seq` (unkeyed), then a restart and the pane ready again: the
/// log's last screen is `Ready`, recorded unkeyed, never a keyed repeat
/// the log refuses (which left the log at `Drafted` while the pane was
/// ready).
#[test]
fn n12_ready_drafted_restart_ready_leaves_the_log_at_ready() {
    let (clock, store, host, terminal, mut bridge) = n12_rig();
    store.set_pane(&terminal, &agy_drafted());
    bridge.poll().expect("poll");
    bridge.poll().expect("poll");
    assert_eq!(
        screens_with_keys(&store),
        vec![
            (ScreenState::Ready, Some("exec_1:hs:77.1700:1".to_string())),
            (ScreenState::Drafted, None),
        ]
    );
    drop(bridge);
    let mut restarted = n12_bridge(&clock, &store, &host);
    store.set_pane(&terminal, &agy_idle());
    restarted.poll().expect("poll");
    restarted.poll().expect("poll");
    let screens = screens_with_keys(&store);
    assert_eq!(
        screens.last(),
        Some(&(ScreenState::Ready, None)),
        "{screens:?}"
    );
    assert_eq!(screens.len(), 3, "{screens:?}");
}

/// Carry list N12 (b): a restart over an unchanged pane records nothing
/// new, and never a keyed duplicate.
#[test]
fn n12_a_restart_over_an_unchanged_pane_adds_no_keyed_duplicate() {
    let (clock, store, host, _terminal, bridge) = n12_rig();
    let before = screens_with_keys(&store);
    drop(bridge);
    let mut restarted = n12_bridge(&clock, &store, &host);
    restarted.poll().expect("poll");
    restarted.poll().expect("poll");
    let after = screens_with_keys(&store);
    assert!(after.len() <= before.len() + 1, "{after:?}");
    let keyed: Vec<&Option<String>> = after
        .iter()
        .map(|(_, key)| key)
        .filter(|key| key.is_some())
        .collect();
    let mut unique = keyed.clone();
    unique.dedup();
    assert_eq!(keyed, unique, "no keyed duplicate: {after:?}");
    assert_eq!(after, before, "nothing changed on the pane: {after:?}");
}

/// Carry list N12 (c): a new `seq` after a restart is keyed again.
#[test]
fn n12_a_new_seq_after_a_restart_is_keyed_again() {
    let (clock, store, host, terminal, bridge) = n12_rig();
    drop(bridge);
    let mut restarted = n12_bridge(&clock, &store, &host);
    store.set_pane(&terminal, &agy_working());
    host.set(agy_reading(
        Some("agy"),
        crate::port::AgentStatus::Working,
        2,
    ));
    restarted.poll().expect("poll");
    assert_eq!(
        screens_with_keys(&store).last(),
        Some(&(ScreenState::Busy, Some("exec_1:hs:77.1700:2".to_string())))
    );
}

/// With the host's reading, one capture that agrees with it is a fact,
/// keyed by the host's server and reading; a busy screen recorded again
/// after `screen_refresh` is unkeyed, so the log's unique keys never
/// swallow it; another agent in the pane records nothing.
#[test]
fn a_host_reading_that_agrees_records_at_once_keyed_by_its_seq() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    store.set_terminal_server(crate::port::ServerSeen::Answers(Some(
        crate::port::TerminalServer {
            pid: 77,
            started_at_ms: 1_700,
        },
    )));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let id = submit_agy_start(&store, "");
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        agy_config(Some("gemini-3.8-flash-low")),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    bridge.poll().expect("poll");
    let screens = screens_with_keys(&store);
    assert_eq!(
        screens,
        vec![(ScreenState::Ready, Some("exec_1:hs:77.1700:1".to_string()))],
        "one agreeing capture is the fact"
    );
    store.set_pane(&terminal, &agy_working());
    host.set(agy_reading(
        Some("agy"),
        crate::port::AgentStatus::Working,
        2,
    ));
    bridge.poll().expect("poll");
    clock.advance(Duration::from_secs(31));
    bridge.poll().expect("poll");
    let screens = screens_with_keys(&store);
    assert_eq!(
        screens[1..],
        [
            (ScreenState::Busy, Some("exec_1:hs:77.1700:2".to_string())),
            (ScreenState::Busy, None),
        ]
    );
    // The host idle by its fallback while the pane shows no prompt: no
    // Ready, whatever the host says.
    store.set_pane(&terminal, "╭──────╮\n│ new! │\n╰──────╯\n");
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 3));
    bridge.poll().expect("poll");
    bridge.poll().expect("poll");
    assert_eq!(screens_with_keys(&store).len(), 3);
    // Another agent in the pane: nothing, even at a prompt.
    store.set_pane(&terminal, &agy_idle());
    host.set(agy_reading(
        Some("claude"),
        crate::port::AgentStatus::Idle,
        4,
    ));
    bridge.poll().expect("poll");
    bridge.poll().expect("poll");
    assert_eq!(screens_with_keys(&store).len(), 3);
    // The engine's again, at its prompt.
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 5));
    bridge.poll().expect("poll");
    assert_eq!(
        screens_with_keys(&store)[3],
        (ScreenState::Ready, Some("exec_1:hs:77.1700:5".to_string()))
    );
    assert!(host.asked.load(Ordering::SeqCst) > 0);
}

/// Claude Code's screens under Herdr are not captured yet against
/// Herdr's claude manifest (design §9.2): on a host that reads agents,
/// Claude Code is not merged with the host's reading, nor keyed by it,
/// and the host is never asked. Its screen goes by two readings in a
/// row, as on tmux.
#[test]
fn claude_on_an_agent_host_stays_on_its_own_readings_for_now() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    store.set_terminal_server(crate::port::ServerSeen::Answers(Some(
        crate::port::TerminalServer {
            pid: 77,
            started_at_ms: 1_700,
        },
    )));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(
        Some("claude"),
        crate::port::AgentStatus::Idle,
        1,
    ));
    let id = submit_resumable_start(&store, 1, "", READY);
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    store.set_pane(&terminal, BUSY);
    host.set(agy_reading(
        Some("claude"),
        crate::port::AgentStatus::Working,
        2,
    ));
    bridge.poll().expect("poll");
    let busy = |store: &Arc<MemoryStore>| {
        screens_with_keys(store)
            .into_iter()
            .filter(|(state, _)| *state == ScreenState::Busy)
            .collect::<Vec<_>>()
    };
    assert!(
        busy(&store).is_empty(),
        "one reading is no fact, whatever the host says"
    );
    bridge.poll().expect("poll");
    assert_eq!(busy(&store), vec![(ScreenState::Busy, None)], "unkeyed");
    assert!(
        screens_with_keys(&store)
            .iter()
            .all(|(_, key)| key.is_none()),
        "{:?}",
        screens_with_keys(&store)
    );
    assert_eq!(
        host.asked.load(Ordering::SeqCst),
        0,
        "the host is not asked"
    );
}

/// The merge, case by case: a state is taken at once only where both
/// witnesses agree.
#[test]
fn the_witnesses_merge_only_where_they_agree() {
    use super::{Merged, merge_witness};
    use crate::port::AgentStatus::{Blocked, Idle, Unknown, Working};
    use crate::screen::ScreenReading;
    let driver = crate::driver::driver("agy").expect("agy");
    let screen = |state: ScreenState| ScreenReading {
        state,
        evidence: "e".to_string(),
    };
    let reading = |status, rule: Option<&str>, blocker: bool| crate::port::AgentReading {
        rule: rule.map(str::to_string),
        blocker_visible: blocker,
        ..agy_reading(Some("agy"), status, 9)
    };
    let agrees = |state| Merged::Agrees(state, "e".to_string());
    let cases = [
        (
            reading(Working, None, false),
            ScreenState::Busy,
            agrees(ScreenState::Busy),
        ),
        (
            reading(Working, None, false),
            ScreenState::Ready,
            Merged::Own,
        ),
        (
            reading(Blocked, Some("permission_prompt"), true),
            ScreenState::Permission,
            agrees(ScreenState::Permission),
        ),
        (
            reading(Blocked, None, true),
            ScreenState::Permission,
            Merged::Own,
        ),
        (
            reading(Blocked, Some("permission_prompt"), false),
            ScreenState::Unknown,
            Merged::Own,
        ),
        (
            reading(Idle, None, false),
            ScreenState::Ready,
            agrees(ScreenState::Ready),
        ),
        (
            reading(Idle, None, false),
            ScreenState::Error,
            agrees(ScreenState::Error),
        ),
        (
            reading(Idle, None, false),
            ScreenState::Unknown,
            Merged::Own,
        ),
        (reading(Idle, None, false), ScreenState::Busy, Merged::Own),
        (
            reading(Unknown, None, false),
            ScreenState::Ready,
            Merged::Own,
        ),
    ];
    for (witness, state, merged) in cases {
        assert_eq!(
            merge_witness(driver, &witness, &screen(state)),
            merged,
            "{witness:?} {state:?}"
        );
    }
    assert_eq!(
        merge_witness(
            driver,
            &reading(Working, None, false),
            &screen(ScreenState::Unknown)
        ),
        Merged::Agrees(ScreenState::Busy, "herdr agy: working".to_string())
    );
    assert_eq!(
        merge_witness(
            driver,
            &reading(Blocked, Some("question_prompt"), true),
            &screen(ScreenState::Unknown)
        ),
        Merged::Agrees(
            ScreenState::Permission,
            "herdr agy: blocked (question_prompt)".to_string()
        )
    );
    let gone = agy_reading(None, Working, 1);
    assert_eq!(
        merge_witness(driver, &gone, &screen(ScreenState::Busy)),
        Merged::Gone
    );
    let foreign = agy_reading(Some("claude"), Working, 1);
    assert_eq!(
        merge_witness(driver, &foreign, &screen(ScreenState::Busy)),
        Merged::Foreign
    );
}
