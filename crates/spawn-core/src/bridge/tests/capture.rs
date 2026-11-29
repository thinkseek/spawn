#![cfg(test)]

use super::hosts::{BUSY, DIALOG, READY};
use super::rfc3339_ms;
use super::rig::{TOOL_LINE, TURN_LINE, World};
use crate::command::{CommandAction, Submission};
use crate::id::{AgentId, IdempotencyKey, Principal, SessionId};
use crate::port::CommandQueue;
use crate::screen::ScreenState;

#[test]
fn rfc3339_ms_reads_utc_fractions_and_offsets() {
    assert_eq!(rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(rfc3339_ms("2026-11-25T14:25:59Z"), Some(1_795_616_759_000));
    assert_eq!(
        rfc3339_ms("2026-11-25T14:25:59.5Z"),
        Some(1_795_616_759_500)
    );
    assert_eq!(
        rfc3339_ms("2026-11-25T14:25:59.123456789Z"),
        Some(1_795_616_759_123)
    );
    assert_eq!(rfc3339_ms("2026-11-25t14:25:59z"), Some(1_795_616_759_000));
    assert_eq!(
        rfc3339_ms("2026-11-25T22:25:59+08:00"),
        Some(1_795_616_759_000)
    );
    assert_eq!(
        rfc3339_ms("2026-11-25T09:25:59.250-05:00"),
        Some(1_795_616_759_250)
    );
    assert_eq!(rfc3339_ms("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
    assert_eq!(rfc3339_ms("2000-03-01T00:00:00Z"), Some(951_868_800_000));
}

#[test]
fn rfc3339_ms_refuses_malformed_times() {
    for text in [
        "",
        "2026-11-25",
        "2026-11-25T14:25:59",
        "2026-11-25T14:25:59+0800",
        "2026-11-25T14:25:59.Z",
        "2026-11-25T14:25:59 Z",
        "2026-13-01T00:00:00Z",
        "2026-00-01T00:00:00Z",
        "2023-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-11-25T24:00:00Z",
        "2026-11-25T14:60:00Z",
        "2026-11-25T14:25:59+24:00",
        "2026/11/25T14:25:59Z",
        "+026-11-25T14:25:59Z",
        "2026-11-25T14:25:59Zjunk",
        "2026-11-25T14:25:59.12a3Z",
        "2026-11-25T14:25:5\u{e9}Z",
    ] {
        assert_eq!(rfc3339_ms(text), None, "{text:?}");
    }
}

/// A session whose command is in flight (an input waiting for its turn)
/// is captured on every pass: its screen is what the delivery waits for.
#[test]
fn a_session_with_a_command_in_flight_is_captured_every_pass() {
    let mut world = World::new();
    assert_eq!(world.pass(), 0, "an idle session costs no capture");
    world.set_pane(BUSY);
    world
        .store
        .submit(
            &Principal::new("person").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_one").expect("agent"),
                session_id: SessionId::new("session_one").expect("session"),
                idempotency_key: IdempotencyKey::new("input").expect("key"),
                action: CommandAction::Input {
                    text: "go on".to_string(),
                    tags: Vec::new(),
                },
            },
        )
        .expect("submit");
    // The input finds the pane busy and waits for its turn.
    world.tick();
    let held = world.pass();
    assert_eq!(held, 1, "the pass after the claim captures once");
    assert_eq!(world.pass(), 1, "a waiting command keeps the pane read");
    world.advance(500);
    assert_eq!(world.pass(), 1);
}

/// A turn ends in the transcript while the screen still shows the turn:
/// the pane keeps being read until the engine paints its prompt, so the
/// reading a delivery waits for is never left to the backstop.
#[test]
fn a_turn_that_ended_is_read_until_its_prompt_is_back() {
    let mut world = World::new();
    world.set_pane(BUSY);
    world.engine_writes(TURN_LINE);
    assert_eq!(world.pass(), 1, "the turn's end: a reading at once");
    assert_eq!(world.pass(), 1, "and its twin, which agrees");
    assert_eq!(world.screens(), vec![ScreenState::Busy]);
    // The transcript is quiet and the engine paints the prompt a moment
    // later: that reading is due on the next pass, not at the backstop.
    world.set_pane(READY);
    assert_eq!(world.pass(), 1, "the prompt: a reading");
    assert_eq!(world.pass(), 1, "and its twin");
    assert_eq!(
        world.screens(),
        vec![ScreenState::Busy, ScreenState::Ready],
        "the worker at its prompt is a fact"
    );
    assert_eq!(world.pass(), 0, "and then the session is left alone");
}

/// A screen that never shows its turn over costs the passes of one
/// `screen_refresh`, no more: the backstop takes it back.
#[test]
fn a_screen_that_never_settles_is_read_for_one_refresh_at_most() {
    let mut world = World::new();
    world.set_pane(BUSY);
    world.engine_writes(TURN_LINE);
    world.pass();
    world.pass();
    let mut reads = 0;
    for _ in 0..70 {
        world.advance(500);
        reads += world.pass();
    }
    assert!(
        (58..=62).contains(&reads),
        "one capture a pass for the 30 s after the turn ended: {reads}"
    );
    assert_eq!(world.pass(), 0, "then not until the backstop");
}

/// A transcript that grew does not take the pane with it: the screen is
/// read once the transcript has held still, then again until two
/// readings agree, and then not again until the backstop.
#[test]
fn a_grown_transcript_waits_for_quiet_then_two_readings() {
    let mut world = World::new();
    world.set_pane(BUSY);
    world.engine_writes(TOOL_LINE);
    world.advance(100);
    assert_eq!(world.pass(), 0, "the transcript only just grew");
    assert!(
        world.engine_events().contains(&"tool.started"),
        "the transcript is read as soon as it changed: {:?}",
        world.engine_events()
    );
    world.advance(500);
    assert_eq!(world.pass(), 1, "quiet for the bound: one reading");
    assert!(
        world.screens().is_empty(),
        "one reading is not a fact: {:?}",
        world.screens()
    );
    world.advance(500);
    assert_eq!(world.pass(), 1, "the second reading, which agrees");
    assert_eq!(world.screens(), vec![ScreenState::Busy]);
    world.advance(500);
    assert_eq!(world.pass(), 0, "and then nothing more");
}

/// The backstop: a screen that changes with nothing in the transcript (a
/// dialog, a crash to a shell) is read once per `screen_refresh`.
#[test]
fn the_backstop_reads_a_screen_the_transcript_does_not_move() {
    let mut world = World::new();
    world.set_pane(DIALOG);
    assert_eq!(world.pass(), 0, "not yet due");
    world.advance(29_000);
    assert_eq!(world.pass(), 0, "still short of the backstop");
    world.advance(1_000);
    assert_eq!(world.pass(), 1, "the backstop reads it");
    assert_eq!(world.pass(), 1, "the reading waits for its twin");
    assert_eq!(world.screens(), vec![ScreenState::Permission]);
    assert_eq!(world.pass(), 0, "and then nothing until the next");
}

/// A busy screen is recorded again every `screen_refresh` while the turn
/// keeps it busy, so the Observer keeps a current fact for a long turn.
#[test]
fn a_busy_screen_is_recorded_again_every_refresh() {
    let mut world = World::new();
    world.set_pane(BUSY);
    world.advance(30_000);
    world.pass();
    world.pass();
    assert_eq!(world.screens(), vec![ScreenState::Busy]);
    world.advance(30_000);
    world.pass();
    world.pass();
    assert_eq!(
        world.screens(),
        vec![ScreenState::Busy, ScreenState::Busy],
        "a long turn keeps a current fact"
    );
}

/// A change is read once, and a line written while a read is in progress
/// is read at the next pass: never lost to the moment it was written.
#[test]
fn a_transcript_change_is_read_once_and_a_half_written_line_next_pass() {
    let mut world = World::new();
    world.engine_writes(TOOL_LINE);
    world.tick();
    assert_eq!(world.engine_events(), vec!["tool.started"]);
    world.tick();
    assert_eq!(
        world.engine_events(),
        vec!["tool.started"],
        "nothing read twice"
    );
    // Half a line: the read that took it left it half-written, so the
    // next pass reads again even though no change is reported for the
    // rest (the write and the read raced).
    world
        .store
        .append_file(&world.path, "{\"type\":\"system\",\"subtype\":\"turn_dur");
    world.watch.changed(&world.path);
    world.tick();
    assert_eq!(world.engine_events(), vec!["tool.started"]);
    world
        .store
        .append_file(&world.path, "ation\",\"uuid\":\"t2\"}\n");
    world.tick();
    assert_eq!(
        world.engine_events(),
        vec!["tool.started", "turn.stopped"],
        "the rest of the line is read at the next pass"
    );
}

/// `mib` MiB of lines that carry no event (the engine's queue: no line
/// id), then `last`: one write, as a long-idle transcript holds them.
fn backlog(mib: usize, last: &str) -> String {
    let line = format!(
        "{{\"type\":\"queue-operation\",\"pad\":\"{}\"}}\n",
        "x".repeat(1000)
    );
    let mut text = line.repeat((mib << 20) / line.len() + 1);
    text.push_str(last);
    text
}

/// A backlog over one read is read through in passes (objective 241): a
/// full read leaves the execution due, so the next pass reads again with
/// no further change of the file; nothing is read twice.
#[test]
fn a_backlog_over_one_read_is_read_through_without_another_change() {
    let mut world = World::new();
    world.engine_writes(&backlog(20, TOOL_LINE));
    let mut passes = 0;
    while !world.engine_events().contains(&"tool.started") {
        passes += 1;
        assert!(passes <= 4, "20 MiB not read through in 4 passes");
        world.tick();
    }
    for _ in 0..3 {
        world.advance(500);
        world.tick();
    }
    assert_eq!(
        world.engine_events(),
        vec!["tool.started"],
        "nothing read twice"
    );
}

/// After a restart the follow starts again from the execution's start: a
/// transcript longer than one read is read through to the line the
/// engine writes next, whose event is logged; the old one not twice.
#[test]
fn after_a_restart_a_long_transcript_is_read_through_to_its_new_lines() {
    let mut world = World::new();
    world.engine_writes(&backlog(20, TOOL_LINE));
    for _ in 0..4 {
        world.tick();
    }
    assert_eq!(world.engine_events(), vec!["tool.started"]);
    world.restart();
    world.tick();
    world.engine_writes(TURN_LINE);
    for _ in 0..5 {
        world.advance(500);
        world.tick();
    }
    assert_eq!(
        world.engine_events(),
        vec!["tool.started", "turn.stopped"],
        "the new line is read, the old one not twice"
    );
}
