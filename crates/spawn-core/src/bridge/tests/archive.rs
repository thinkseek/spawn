#![cfg(test)]

use std::sync::{Arc, Mutex};

use super::rig::{World, call_line};
use crate::id::{CommandId, ExecutionId, TerminalName};
use crate::port::TerminalHost;

/// Objective 47 (a): a model call of a turn that is still running is in
/// the archive within a pass of being written, not at the turn's end;
/// nothing is copied when nothing was added, and the progress record
/// says until when the transcript is known.
#[test]
fn a_running_turn_is_archived_within_a_pass() {
    let mut world = World::with_archive();
    world.advance(20_000);
    let first = call_line("c1", 18);
    world.engine_writes(&first);
    world.tick();
    assert!(
        world.archived().contains(&first),
        "the call is archived mid-turn"
    );
    let progress = world.progress();
    assert!(progress.live);
    assert_eq!(progress.behind_ms, None);
    assert_eq!(
        progress.known_ms,
        crate::time::Clock::now(world.clock.as_ref()).0 - super::ARCHIVE_SLACK_MS
    );
    // Nothing added: nothing copied, and the window up to the read is
    // settled while a later one is not yet known.
    let length = world.archived().len();
    world.tick();
    assert_eq!(world.archived().len(), length);
    assert!(!world.settling(19_000));
    assert!(world.settling(22_000), "not read since the window's end");
    // An idle execution is known on as the passes go: it holds no
    // window open once read past its end.
    world.advance(5_000);
    world.tick();
    assert!(!world.settling(22_000), "{:?}", world.progress());
    let second = call_line("c2", 27);
    world.engine_writes(&second);
    world.tick();
    assert!(world.archived().ends_with(&second));
    assert_eq!(world.archived().matches("msg_c1").count(), 1, "copied once");
}

/// A made-up credential mask that can be had or not, as a credential
/// file readable or not makes the collector's.
struct Flip {
    mask: Arc<crate::mask::Mask>,
    had: Mutex<bool>,
}

impl crate::port::ArchiveMask for Flip {
    fn mask(&self) -> Result<Arc<crate::mask::Mask>, String> {
        if *self.had.lock().expect("lock") {
            Ok(self.mask.clone())
        } else {
            Err("/made-up/cred/spawn.env is unreadable".to_string())
        }
    }

    fn current(&self, mask: &Arc<crate::mask::Mask>) -> bool {
        *self.had.lock().expect("lock") && Arc::ptr_eq(mask, &self.mask)
    }
}

/// Objective 175: with a credential mask, what the archive copies is
/// masked; without it a pass copies nothing, says why, and the record
/// says from when the archive lacks lines; once it is had, the waiting
/// lines are copied masked.
#[test]
fn the_archive_masks_values_and_copies_nothing_without_the_mask() {
    const VALUE: &str = "made-up-token-0123456789";
    let mut world = World::with_archive();
    let flip = Arc::new(Flip {
        mask: Arc::new(crate::mask::Mask::new(
            &[("spawn.env:API_TOKEN".to_string(), VALUE.as_bytes().to_vec())],
            crate::transcripts::ARCHIVE_MARKER,
        )),
        had: Mutex::new(false),
    });
    world.bridge.set_archive_mask(flip.clone());
    world.advance(20_000);
    let said = call_line("c1", 18).replace("\"model\":\"m\"", &format!("\"model\":\"{VALUE}\""));
    assert!(said.contains(VALUE));
    world.engine_writes(&said);
    let warnings = world.tick();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("the credential mask: /made-up/cred/spawn.env")),
        "{warnings:?}"
    );
    assert_eq!(world.archived(), "", "nothing copied without the mask");
    assert!(world.progress().behind_ms.is_some());
    *flip.had.lock().expect("lock") = true;
    world.watch.changed(&world.path.clone());
    world.tick();
    let archived = world.archived();
    assert!(
        archived.contains("[REDACTED:spawn.env:API_TOKEN]") && !archived.contains(VALUE),
        "{archived}"
    );
    assert_eq!(world.progress().behind_ms, None);
    assert!(
        String::from_utf8(
            world
                .store
                .read_from(&world.progress().workspace, &world.path, 0)
                .expect("read")
                .expect("present")
        )
        .expect("utf-8")
        .contains(VALUE),
        "the transcript is never written"
    );
}

/// S33: a failing copy whose first read of what the archive lacks meets
/// a line still being written holds every window open for that pass
/// ("no time that reads"), never settles one early, and does not keep
/// that answer for as long as the copy fails: it reads the line again,
/// and once the line is whole a window ending before its call reads
/// settled while one ending after it stays open.
#[test]
fn a_failed_copy_over_a_half_line_reads_settled_once_the_line_is_whole() {
    let mut world = World::with_archive();
    world.advance(20_000);
    world.store.hold_archive(&World::agent(), true);
    let line = call_line("c1", 19);
    let (half, rest) = line.split_at(20);
    world.engine_writes(half);
    world.tick();
    assert_eq!(world.progress().behind_ms, Some(i64::MIN), "no time yet");
    assert!(world.settling(18_500), "a half line settles no window");
    assert!(world.settling(19_500), "a half line settles no window");
    world.engine_writes(rest);
    world.tick();
    let progress = world.progress();
    assert_eq!(progress.behind_ms, Some(19_000), "{progress:?}");
    assert!(
        !world.settling(18_500),
        "a window ending before the call reads settled: {progress:?}"
    );
    assert!(
        world.settling(19_500),
        "a call before the end is not archived"
    );
}

/// Objective 47 (a), (b): a copy that fails is warned once and made
/// again on every pass, live, after the execution ended, and after a
/// restart, which reads what is still to copy from the records; while
/// it fails, a window ending after the first line the archive lacks is
/// settling, and one ending before it is not.
#[test]
fn a_failed_copy_holds_the_window_open_until_it_is_made_across_an_end_and_a_restart() {
    let mut world = World::with_archive();
    world.advance(20_000);
    world.store.hold_archive(&World::agent(), true);
    world.engine_writes(&call_line("c1", 19));
    let warnings = world.tick();
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.contains("archive the transcript"))
            .count(),
        1,
        "{warnings:?}"
    );
    assert!(
        !world
            .tick()
            .iter()
            .any(|warning| warning.contains("archive the transcript")),
        "the same failure is warned once"
    );
    let progress = world.progress();
    assert_eq!(progress.behind_ms, Some(19_000));
    assert!(
        world.settling(19_500),
        "a call before the end is not archived"
    );
    assert!(
        !world.settling(18_500),
        "a call after the end holds nothing open"
    );
    // The execution ends, its transcript still not archived.
    world.store.untrack(
        &TerminalName::for_execution(&ExecutionId::for_command(CommandId(1))),
        "gone",
    );
    world.tick();
    world.tick();
    let progress = world.progress();
    assert!(!progress.live, "the record says it ended");
    assert_eq!(progress.behind_ms, Some(19_000));
    assert!(world.settling(19_500));
    assert!(!world.settling(18_500));
    // The loop restarts: what is still to copy is read back.
    world.restart();
    world.tick();
    assert!(world.settling(19_500), "{:?}", world.progress());
    // The archive takes writes again: the next pass copies and settles.
    world.store.hold_archive(&World::agent(), false);
    world.tick();
    assert!(world.archived().contains("msg_c1"));
    assert!(!world.settling(19_500), "{:?}", world.progress());
    assert!(
        !world.settling(i64::MAX),
        "an ended execution, all archived"
    );
    assert!(world.bridge.ended_archives.lock().expect("lock").is_empty());
}
