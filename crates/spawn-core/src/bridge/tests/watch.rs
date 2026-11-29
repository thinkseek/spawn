#![cfg(test)]

use std::sync::Arc;

use super::hosts::BUSY;
use super::rig::World;
use crate::event::{EventKind, GlobalPosition};
use crate::id::{CommandId, ExecutionId, TerminalName};
use crate::memory::MemoryWatch;
use crate::port::EventLog;

#[test]
fn a_killed_terminal_ends_its_execution_on_the_next_pass() {
    let mut world = World::new();
    assert_eq!(world.pass(), 0, "idle: nothing to do");
    world.store.untrack(
        &TerminalName::for_execution(&ExecutionId::for_command(CommandId(1))),
        "a shell prompt after the host move",
    );
    world.tick();
    let ended = world
        .store
        .read_global(GlobalPosition(0), 500)
        .expect("read")
        .into_iter()
        .find_map(|record| match record.event.kind {
            EventKind::ExecutionEnded { cause, .. } => Some(cause),
            _ => None,
        });
    assert_eq!(ended, Some(crate::event::EndCause::Lost), "ended as lost");
}

/// A watch that can be set on one of an execution's files and not on
/// another falls back for the whole execution: both are read on every
/// pass, and the file that could not be watched is named once.
#[test]
fn a_watch_refused_for_one_file_falls_back_for_the_whole_execution() {
    let watch = Arc::new(MemoryWatch::new());
    // The first mount's exit file: the start command's execution.
    let exit = "/workspaces/1/.spawn/exit-exec_1";
    watch.refuse(exit);
    let mut world = World::build(watch.clone(), false);
    assert!(
        world
            .first
            .iter()
            .any(|warning| warning.contains(exit) && warning.contains("read on every pass")),
        "the file that cannot be watched is named: {:?}",
        world.first
    );
    world.set_pane(BUSY);
    assert_eq!(world.pass(), 1, "its files are read on every pass");
    assert_eq!(world.pass(), 1);
}

/// A session whose files cannot be watched is read on every pass, as
/// before, and the fallback is said once.
#[test]
fn a_watch_that_cannot_be_set_falls_back_to_reading_every_pass_once() {
    let mut world = World::polled();
    assert!(
        world
            .first
            .iter()
            .any(|warning| warning.contains("read on every pass")),
        "the fallback is said: {:?}",
        world.first
    );
    world.set_pane(BUSY);
    assert_eq!(world.pass(), 1, "read on every pass");
    assert_eq!(world.pass(), 1);
    let warnings = world.tick();
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("read on every pass")),
        "said once: {warnings:?}"
    );
}
