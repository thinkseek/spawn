#![cfg(test)]

use std::sync::Arc;

use super::hosts::BUSY;
use super::rig::{TOOL_LINE, World};
use crate::event::{EndCause, EventKind, GlobalPosition, Source};
use crate::id::{CommandId, ExecutionId, SessionId, TerminalName};
use crate::memory::MemoryWatch;
use crate::port::EventLog;

/// A complete tool line with its own tool id, so a re-write after the
/// zero-byte polls is distinguishable from the setup line's event key.
const REWRITE_TOOL_LINE: &str = "{\"type\":\"assistant\",\"uuid\":\"rewrite-361\",\
     \"timestamp\":\"2099-01-01T00:00:00.000Z\",\"message\":{\"content\":\
     [{\"type\":\"tool_use\",\"id\":\"toolu-rewrite-361\",\"name\":\"Bash\"}]}}\n";

/// The opening bytes of [`PARTIAL_TOOL_LINE`], written without its newline
/// while the engine is still writing the line.
const PARTIAL_LINE_PREFIX: &str = "{\"type\":\"assistant\",\"uuid\":\"partial-361\"";

/// A complete tool line whose prefix is [`PARTIAL_LINE_PREFIX`].
const PARTIAL_TOOL_LINE: &str = "{\"type\":\"assistant\",\"uuid\":\"partial-361\",\
     \"timestamp\":\"2099-01-01T00:00:00.000Z\",\"message\":{\"content\":\
     [{\"type\":\"tool_use\",\"id\":\"toolu-361\",\"name\":\"Bash\"}]}}\n";

/// The settled world's one session (`session_one`) and its watch mark.
fn watch_dirty(world: &World) -> bool {
    world
        .bridge
        .sessions
        .get(&SessionId::new("session_one").expect("session id"))
        .and_then(|view| view.active.as_ref())
        .expect("session_one is running")
        .follow
        .watch
        .is_dirty()
}

/// The transcript offset the Bridge holds for `session_one`.
fn follow_offset(world: &World) -> u64 {
    world
        .bridge
        .sessions
        .get(&SessionId::new("session_one").expect("session id"))
        .and_then(|view| view.active.as_ref())
        .expect("session_one is running")
        .follow
        .offset
}

/// The exit file of `session_one`'s execution, computed with the same
/// helper the Bridge uses when it watches and reads it.
fn exit_path(world: &World) -> String {
    let session = SessionId::new("session_one").expect("session id");
    let active = world
        .bridge
        .sessions
        .get(&session)
        .and_then(|view| view.active.as_ref())
        .expect("session_one is running");
    super::super::files::exit_file(active)
}

/// The shared watch key (`execution:<id>`) under which the Bridge watches
/// both `session_one`'s transcript and its exit file.
fn watch_key_of_session_one() -> String {
    super::super::files::watch_key(&ExecutionId::for_command(CommandId(1)))
}

/// The Claude transcript event keys (`source_event_id`) the log holds.
fn claude_event_keys(world: &World) -> Vec<String> {
    world
        .store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read the event log")
        .into_iter()
        .filter(|record| record.event.source == Source::Claude)
        .filter_map(|record| record.event.source_event_id)
        .collect()
}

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

/// Issue #361, probe (a): a metadata-only `watch.changed` adds no bytes to
/// the transcript. The read past the offset comes back zero bytes, and an
/// empty read clears `follow.watch.dirty`: the notification was not a write,
/// so the five metadata-only polls observe `dirty == [false; 5]`. The
/// cleared mark also means later passes with no notification do not read
/// the file again (the bug's one-zero-byte-read-per-pass cost), while the
/// next real write marks and is read again.
#[test]
fn metadata_only_watch_changes_clear_the_mark_after_an_empty_read() {
    let mut world = World::new();
    // One complete line consumed first: the offset is at EOF and the overlap
    // tail holds that line, so reads past the offset are the zero-byte case.
    world.engine_writes(TOOL_LINE);
    world.tick();
    assert!(!watch_dirty(&world), "a consumed line clears the mark");
    let reads_at_eof = world.terminal.read_count_of(&world.path);

    let mut dirty = Vec::with_capacity(5);
    for _ in 0..5 {
        // A metadata-only change: the watch reports the path, but nothing
        // is appended to the transcript.
        world.watch.changed(&world.path);
        world.tick();
        dirty.push(watch_dirty(&world));
    }
    assert_eq!(dirty, vec![false; 5], "issue #361's five-poll probe");
    assert_eq!(
        world.terminal.read_count_of(&world.path),
        reads_at_eof + 5,
        "each metadata notification is serviced by exactly one empty read"
    );

    // Three idle passes with no watch notification: the cleared mark must
    // not send the Bridge back to the transcript.
    let idle_reads = world.terminal.read_count_of(&world.path);
    for _ in 0..3 {
        world.tick();
        assert!(
            !watch_dirty(&world),
            "an empty read leaves the mark clear on idle passes"
        );
    }
    assert_eq!(
        world.terminal.read_count_of(&world.path),
        idle_reads,
        "no transcript read on a pass whose mark is clear"
    );

    // The next real write is reported again: the watch marks the execution
    // and the new line is ingested.
    world.engine_writes(REWRITE_TOOL_LINE);
    world.tick();
    assert!(
        !watch_dirty(&world),
        "the next write is serviced and clears"
    );
    assert!(
        claude_event_keys(&world)
            .iter()
            .any(|key| key == "toolu-rewrite-361:started"),
        "the next write's line is read: {:?}",
        claude_event_keys(&world)
    );
}

/// Issue #361, the preserved half: bytes past the offset with no newline
/// are a line still being written. The mark stays set (unlike an empty
/// read), the partial bytes are not consumed, and the next pass reads the
/// partial line again even with no new watch notification. Once the engine
/// finishes the line, the completed line is ingested and the mark clears.
#[test]
fn a_partial_line_without_newline_keeps_the_mark_and_is_read_next_pass() {
    let mut world = World::new();
    // A consumed first line puts the offset at the end of the file and the
    // overlap tail at that line, as in a real follow.
    world.engine_writes(TOOL_LINE);
    world.tick();
    assert!(!watch_dirty(&world), "a consumed line clears the mark");
    let reads_after_first_line = world.terminal.read_count_of(&world.path);

    // The engine starts a second line and stops mid-write: some bytes, no
    // newline.
    world.engine_writes(PARTIAL_LINE_PREFIX);
    world.tick();
    assert!(
        watch_dirty(&world),
        "a partial line without a newline keeps the watch mark"
    );
    assert_eq!(
        follow_offset(&world),
        TOOL_LINE.len() as u64,
        "the partial bytes are not advanced past"
    );
    let reads_after_partial = world.terminal.read_count_of(&world.path);
    assert_eq!(
        reads_after_partial,
        reads_after_first_line + 1,
        "the partial line is read on the pass it appears"
    );

    // The next pass brings no new watch notification; the kept mark alone
    // makes the Bridge read the transcript again.
    world.tick();
    assert!(
        watch_dirty(&world),
        "the mark stays set while the line is half-written"
    );
    assert_eq!(
        follow_offset(&world),
        TOOL_LINE.len() as u64,
        "the still-partial line is not consumed"
    );
    assert_eq!(
        world.terminal.read_count_of(&world.path),
        reads_after_partial + 1,
        "the partial line is read again on the next pass"
    );

    // The engine finishes the line (the remainder completes the prefix).
    world.engine_writes(&PARTIAL_TOOL_LINE[PARTIAL_LINE_PREFIX.len()..]);
    world.tick();
    assert!(!watch_dirty(&world), "the completed line clears the mark");
    assert_eq!(
        follow_offset(&world),
        (TOOL_LINE.len() + PARTIAL_TOOL_LINE.len()) as u64,
        "the completed line is advanced past"
    );
    assert!(
        claude_event_keys(&world)
            .iter()
            .any(|key| key == "toolu-361:started"),
        "the completed partial line is ingested: {:?}",
        claude_event_keys(&world)
    );
}

/// P1 regression for the #361 zero-byte clear: the transcript and the
/// runner's exit file share one watch key (`watch_key(&execution_id)`), so
/// an exit-file change with no new transcript bytes reaches
/// `follow_output` as an empty read past the offset, whose zero-byte arm
/// clears `follow.watch.dirty`. `advance` snapshots the mark before that
/// read and ORs it into `looked_at`, so the exit file is still checked on
/// the same pass and the execution ends `Exited(0)` in that single tick.
/// Without the snapshot the cleared mark makes `looked_at` return false
/// and the exit file is skipped on the pass its event fired.
#[test]
fn an_exit_file_change_on_the_shared_watch_key_ends_in_one_pass() {
    let mut world = World::new();
    // One complete transcript line consumed while the runner is still
    // reported running: the offset is at EOF and the mark is clear, the
    // same starting state as the two #361 probes.
    world.engine_writes(TOOL_LINE);
    world.tick();
    assert!(!watch_dirty(&world), "a consumed line clears the mark");

    let exit = exit_path(&world);
    assert_eq!(
        exit, "/workspaces/1/.spawn/exit-exec_1",
        "the world's first execution is exec_1 in /workspaces/1"
    );
    assert!(
        world.watch.watching(&watch_key_of_session_one()),
        "the exit file and transcript are watched under the shared key"
    );
    // The runner writes the exit status and the shared watch key reports a
    // change; no new transcript bytes are appended.
    world.store.append_file(&exit, "0\n");
    let exit_reads_before_pass = world.terminal.read_count_of(&exit);
    world.watch.changed(&exit);

    // Exactly one pass after the exit-file event: the exit must be read and
    // the execution transition to ExecutionEnded(Exited, code 0) now.
    let warnings = world.tick();
    let ended = world
        .store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read the event log")
        .into_iter()
        .find_map(|record| match record.event.kind {
            EventKind::ExecutionEnded {
                cause, exit_code, ..
            } => Some((cause, exit_code)),
            _ => None,
        });
    assert_eq!(
        ended,
        Some((EndCause::Exited, Some(0))),
        "the shared-key exit change is read on the same pass it fired; \
         warnings: {warnings:?}"
    );
    assert_eq!(
        world.terminal.read_count_of(&exit),
        exit_reads_before_pass + 1,
        "the exit file is read exactly once on the pass its watch event fired"
    );

    // After the end the shared key is unwatched and no further exit read
    // happens on a later idle pass.
    assert!(
        !world.watch.watching(&watch_key_of_session_one()),
        "the ended execution's watch key is removed"
    );
    let exit_reads_after_end = world.terminal.read_count_of(&exit);
    world.tick();
    assert_eq!(
        world.terminal.read_count_of(&exit),
        exit_reads_after_end,
        "an idle pass after the end does not read the exit file again"
    );
}
