//! Following an execution's transcript and the watches that say when to
//! read it.

use std::collections::HashSet;

use super::active::Active;
use super::files::{exit_file, watch_key};
use super::prefetch::{FollowPrefetch, PrecommittedMap, TranscriptTarget};
use super::report::TickReport;
use super::state::Bridge;
use crate::driver::{AgentDriver, LineCursor, LineFacts};
use crate::event::{CheckpointReason, NewEvent, Source};
use crate::id::{AgentId, SessionId};
use crate::port::{READ_LIMIT, StoreError, TerminalError};

/// One line parsed from a prefetched transcript chunk.
pub(super) struct ParsedLine {
    pub(super) start: usize,
    pub(super) facts: LineFacts,
    pub(super) cursor_after: Option<LineCursor>,
}

/// Complete single-pass parse of the `\n`-terminated prefix of a followed read.
pub(super) struct ParsedFollowed {
    pub(super) lines: Vec<ParsedLine>,
    pub(super) final_cursor: LineCursor,
}

/// Whether a transcript event's key was already folded into the session view
/// (`seen_in_log`) or appended earlier in this same advance (`newly_seen`).
/// An event without a key is always treated as unseen: drivers that omit
/// `source_event_id` keep the old append/checkpoint behavior.
pub(super) fn event_key_is_seen(
    key: Option<&str>,
    seen_in_log: Option<&HashSet<String>>,
    newly_seen: &[String],
) -> bool {
    let Some(key) = key else {
        return false;
    };
    seen_in_log.is_some_and(|seen| seen.contains(key)) || newly_seen.iter().any(|seen| seen == key)
}

/// Whether a parsed chunk contains a `TurnStopped` event whose key is not
/// already in the folded set. On a restart replay from offset 0 every old
/// turn end is seen, so this is false and no precommit/checkpoint is wasted.
pub(super) fn chunk_has_unseen_turn_stop(
    chunk: &ParsedFollowed,
    seen_in_log: Option<&HashSet<String>>,
) -> bool {
    chunk.lines.iter().any(|line| {
        line.facts.events.iter().any(|event| {
            event.kind.checkpoint_reason() == Some(CheckpointReason::TurnStopped)
                && !event_key_is_seen(event.source_event_id.as_deref(), seen_in_log, &[])
        })
    })
}

impl Bridge {
    /// Append the events in what the engine wrote to its transcript since
    /// the last read. Only whole lines are read; a line being written waits
    /// for the next tick, and so does one whose checkpoint failed.
    ///
    /// The read happens when the watch says the file changed, and on every
    /// pass when no watch could be set for the execution
    /// ([`Follow::poll`](super::follow::Follow::poll)). A read that leaves a line half-written, or a
    /// checkpoint uncommitted, keeps the execution due, so the next pass
    /// reads again: a line is never lost to the moment it was written. So
    /// does a read that came back full (objective 241): a backlog over one
    /// read ([`READ_LIMIT`]), such as a long transcript read again from its
    /// execution's start after a restart, is read through in passes, never
    /// left waiting for the next change of the file (LOOK 4082: an idle
    /// session's new turn was never reached, its message read as not taken).
    ///
    /// A transcript that shrank below the offset, or was replaced (other
    /// bytes than the ones read just before the offset: a rewrite, a
    /// restore, a file renamed over it, of any length), is read again from
    /// the start, warned once per time it is found. Without this the offset
    /// pointed past the end of the new file, every read came back empty and
    /// its lines were never seen (incident 2026-11-12, D1: markers never
    /// taken, turns and usage missed). Reading again appends nothing twice:
    /// a line's events carry its key (`source_event_id`), which the log
    /// takes once per session.
    fn parse_followed_slice(
        driver: &dyn AgentDriver,
        cursor: &LineCursor,
        slice: &[u8],
    ) -> ParsedFollowed {
        let mut probe = cursor.clone();
        let mut read = 0_usize;
        let mut lines = Vec::new();
        for raw_line in slice.split(|byte| *byte == b'\n') {
            let start = read;
            read += raw_line.len() + 1;
            let text = String::from_utf8_lossy(raw_line);
            let facts = driver.read_line(&text, &mut probe);
            let ends_turn = facts
                .events
                .iter()
                .any(|event| event.kind.checkpoint_reason() == Some(CheckpointReason::TurnStopped));
            lines.push(ParsedLine {
                start,
                facts,
                cursor_after: ends_turn.then(|| probe.clone()),
            });
        }
        ParsedFollowed {
            lines,
            final_cursor: probe,
        }
    }

    /// Parse every `\n`-terminated line in `bytes` once (returning `None` when
    /// `bytes` holds no newline), advancing a cloned `LineCursor` so callers can
    /// decide whether the chunk holds an unseen turn end during precommit and
    /// reuse the parsed [`LineFacts`] during ingestion without double JSON
    /// parsing.
    pub(super) fn parse_followed_bytes(
        driver: &dyn AgentDriver,
        cursor: &LineCursor,
        bytes: &[u8],
    ) -> Option<ParsedFollowed> {
        let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
        Some(Self::parse_followed_slice(driver, cursor, &bytes[..end]))
    }

    // The follow ingest carries the target, the mutable follow state, the
    // parsed chunk/precommit and the restart-dedup accumulator as separate
    // contexts; grouping them would obscure the pass threading.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ingest_followed_bytes(
        &self,
        target: &TranscriptTarget<'_>,
        active: &mut Active,
        bytes: &[u8],
        parsed: Option<ParsedFollowed>,
        mut precommitted: Option<&mut PrecommittedMap>,
        newly_seen: &mut Vec<String>,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        // `bytes` is already the slice up to the trailing `\n` when `parsed` is absent.
        let ParsedFollowed {
            lines,
            final_cursor,
            ..
        } = parsed.unwrap_or_else(|| {
            Self::parse_followed_slice(active.driver, &active.follow.cursor, bytes)
        });
        // Keys the log already folded for this session (recovery or earlier
        // passes). The shared borrow of `self.sessions` stays valid across the
        // `&self` appends/checkpoints below.
        let seen_in_log = self
            .sessions
            .get(target.session)
            .map(|view| &view.seen_claude_events);
        // One checkpoint per read: the workspace does not change while the
        // lines are read, so a later turn end in the same read finds the
        // one taken for the first, and a transcript read again from the
        // start commits once, not at each of its old turns (rev-g on S15).
        let mut checkpointed = false;
        for ParsedLine {
            start,
            facts,
            cursor_after,
            ..
        } in lines
        {
            if let Some(cursor) = cursor_after {
                active.follow.cursor = cursor;
            }
            let events = facts.events;
            // A turn's checkpoint is part of the turn's end: the workspace
            // is committed (and its `artifact.committed` recorded) before
            // the `turn.stopped` or `turn.failed` that ends it, so whoever
            // reads the turn's end from the log also finds the checkpoint
            // of what it wrote. A commit that fails holds the line back: it
            // is read (and committed) again next tick.
            //
            // On a restart replay from offset 0 the turn lines are already
            // in the log with their keys: they neither settle the screen nor
            // run another checkpoint, and their events are not appended again
            // (serial WAN append round-trips were the 9-minute replay storm).
            let has_turn_stop = events
                .iter()
                .any(|event| event.kind.checkpoint_reason() == Some(CheckpointReason::TurnStopped));
            let unseen_turn_stop = has_turn_stop
                && events.iter().any(|event| {
                    event.kind.checkpoint_reason() == Some(CheckpointReason::TurnStopped)
                        && !event_key_is_seen(
                            event.source_event_id.as_deref(),
                            seen_in_log,
                            newly_seen,
                        )
                });
            let seen_turn_stop = has_turn_stop && !unseen_turn_stop;
            if unseen_turn_stop {
                // The screen has not shown this turn over yet, or this pass
                // would not be reading it: see [`Follow::settling`].
                active.follow.settling = Some(self.clock.now().0);
            }
            if unseen_turn_stop && !checkpointed {
                let precommit = precommitted
                    .as_mut()
                    .and_then(|map| map.remove(target.session));
                if !self.checkpoint(
                    target.agent_id,
                    target.session,
                    active,
                    CheckpointReason::TurnStopped,
                    precommit,
                    report,
                )? {
                    active.follow.advance(&bytes[..start]);
                    // The commit stays due: the line is read again next pass.
                    return Ok(false);
                }
                checkpointed = true;
                active.checkpoint = None;
            } else if seen_turn_stop {
                // Recovery folded the old `turn.stopped` and re-armed
                // `active.checkpoint`; that checkpoint was already recorded by
                // the Bridge that first ingested the line. Drop the stale
                // request so the end-of-pass checkpoint backstop does not
                // commit the unchanged workspace again.
                active.checkpoint = None;
            }
            if active.follow.version.is_none()
                && let Some(version) = facts.version
            {
                self.record_version(
                    target.agent_id,
                    target.session,
                    target.native,
                    active,
                    target.path,
                    version,
                )?;
            }
            for event in events {
                if event_key_is_seen(event.source_event_id.as_deref(), seen_in_log, newly_seen) {
                    // Already in the log (folded at recovery or appended
                    // earlier in this pass): skip the append entirely rather
                    // than pay the store round-trip and rely on key dedup.
                    continue;
                }
                let key = event.source_event_id.clone();
                self.log.append(NewEvent {
                    agent_id: target.agent_id.clone(),
                    session_id: target.session.clone(),
                    execution_id: Some(active.execution_id.clone()),
                    source: Source::Claude,
                    source_event_id: event.source_event_id,
                    kind: event.kind,
                })?;
                if let Some(key) = key {
                    newly_seen.push(key);
                }
            }
        }
        active.follow.cursor = final_cursor;
        Ok(true)
    }

    pub(super) fn follow_output(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: Option<&str>,
        active: &mut Active,
        prefetch: FollowPrefetch<'_>,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let watched = self.config.watch.is_some() && !active.follow.watch.poll;
        if watched && !active.follow.watch.dirty && !self.due_to_read(active) {
            return Ok(());
        }
        let Some(native) = native else {
            return Ok(());
        };
        let path = self.transcript_of(
            active.driver,
            &active.workspace,
            Some(agent_id.as_str()),
            native,
        );
        active.follow.reading(native);
        // Read past the offset only while the file holds what was read there
        // ([`Bridge::read_followed`]); `limit`: a full read's bytes past it.
        let read_result = match prefetch.read {
            Some(result) => result,
            None => self.read_followed(session, &path, active, report),
        };
        let (bytes, limit) = match read_result {
            Ok(Some(read)) => read,
            Ok(None) => {
                let now = self.clock.now().0;
                let since = *active.follow.first_seen.get_or_insert(now);
                let grace = now.saturating_sub(since) > 60_000;
                if grace && !active.follow.warned {
                    active.follow.warned = true;
                    report
                        .warnings
                        .push(format!("{session}: no engine output at {path}"));
                }
                // The file's appearance is a change the watch reports: with
                // one set, it is not asked again every pass, only once at
                // the grace that reports a transcript that never came.
                active.follow.watch.dirty = false;
                active.follow.due_at =
                    (!active.follow.warned).then(|| since.saturating_add(60_001));
                return Ok(());
            }
            Err(error) => {
                // Nothing is known of what it holds: the archive reads it.
                active.follow.archiving.due = true;
                if !active.follow.warned {
                    active.follow.warned = true;
                    report
                        .warnings
                        .push(format!("{session}: read {path}: {error}"));
                }
                // An error says nothing about the file: it is read again on
                // the next pass.
                return Ok(());
            }
        };
        // The file is there (no grace to wait for): due next pass only when
        // this read came back full, so more of it waits to be read.
        active.follow.due_at = (bytes.len() >= limit).then(|| self.clock.now().0);
        if !bytes.is_empty() {
            // The transcript grew: the archive copies it on this pass.
            active.follow.archiving.due = true;
            // Its screen is looked at once it holds still, not while it is
            // being written.
            active.follow.unread_since = Some(self.clock.now().0);
        }
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            if bytes.is_empty() {
                // Nothing past the offset: the watch notification added no
                // transcript bytes. Because the transcript and the runner's
                // exit file share one watch key (`watch_key`), that
                // notification may be a metadata-only change OR the exit
                // file being written (with no new transcript bytes). Clear
                // the mark so the transcript is not read again on every
                // pass until the next write marks it (#361); `advance`
                // snapshots `watch.dirty` before this call and ORs it into
                // `looked_at`, so an exit-file change is still checked and
                // ended on this same pass.
                active.follow.watch.dirty = false;
                return Ok(());
            }
            // A full read without a newline is one line longer than the
            // limit: skip what was read rather than stall on it forever (the
            // rest of it parses as nothing). Anything shorter is a line
            // still being written: it is read next pass, with the mark kept.
            if bytes.len() >= limit {
                active.follow.advance(&bytes);
                active.follow.watch.dirty = false;
                report.warnings.push(format!(
                    "{session}: skipped a line over {READ_LIMIT} bytes in {path}"
                ));
            }
            return Ok(());
        };
        let target = TranscriptTarget {
            agent_id,
            session,
            native,
            path: &path,
        };
        if self.ingest_followed_bytes(
            &target,
            active,
            &bytes[..end],
            prefetch.parsed,
            prefetch.precommitted,
            prefetch.newly_seen,
            report,
        )? {
            active.follow.advance(&bytes[..=end]);
            active.follow.watch.dirty = false;
        }
        Ok(())
    }

    /// The transcript at `path` past the offset, and how many bytes a full
    /// read holds there. It is read from [`Follow::kept`](super::follow::Follow::kept) bytes before the
    /// offset, and those must be what was read there. When they are not
    /// (the file shrank below the offset, or was replaced) it is said, and
    /// the file is read again from the start ([`Bridge::follow_output`]).
    pub(super) fn read_followed(
        &self,
        session: &SessionId,
        path: &str,
        active: &mut Active,
        report: &mut TickReport,
    ) -> Result<Option<(Vec<u8>, usize)>, TerminalError> {
        let kept = active.follow.kept();
        let from = active
            .follow
            .offset
            .saturating_sub(u64::try_from(kept).unwrap_or(0));
        let Some(mut bytes) = self.terminals.read_from(&active.workspace, path, from)? else {
            return Ok(None);
        };
        let tail = &active.follow.tail;
        if bytes.len() >= kept && (tail.is_empty() || bytes[..kept] == tail[..]) {
            bytes.drain(..kept);
            return Ok(Some((bytes, READ_LIMIT.saturating_sub(kept))));
        }
        // Lines read before are not appended twice (their events' keys are
        // taken), so reading it again loses nothing and repeats nothing.
        report.warnings.push(format!(
            "{session}: the transcript {path} shrank below the {} bytes read, \
             or was replaced: reading it again from the start",
            active.follow.offset
        ));
        active.follow.offset = 0;
        active.follow.tail.clear();
        Ok(self
            .terminals
            .read_from(&active.workspace, path, 0)?
            .map(|bytes| (bytes, READ_LIMIT)))
    }

    /// Whether the transcript is read on this pass although nothing was
    /// watched: the grace that reports a transcript that never appeared.
    pub(super) fn due_to_read(&self, active: &Active) -> bool {
        active
            .follow
            .due_at
            .is_some_and(|at| self.clock.now().0 >= at)
    }

    /// Watch the execution's files: its transcript (once the session's
    /// native id is known) and the runner's exit status. A file that cannot
    /// be watched is read on every pass instead, said once.
    pub(super) fn register_watch(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: Option<&str>,
        active: &mut Active,
        report: &mut TickReport,
    ) {
        let Some(watch) = &self.config.watch else {
            return;
        };
        // Nothing new and the watch is set: no system call at all. A dirty
        // execution ([`Self::mark_changed_files`]) calls again, so a watch
        // the kernel dropped (its directory went) is carried again or falls
        // back.
        if !active.follow.watch.dirty {
            return;
        }
        let key = watch_key(&active.execution_id);
        let mut paths = vec![exit_file(active)];
        if let Some(native) = native {
            paths.push(self.transcript_of(
                active.driver,
                &active.workspace,
                Some(agent_id.as_str()),
                native,
            ));
        }
        for path in paths {
            if let Err(error) = watch.watch(&key, &path) {
                active.follow.watch.poll = true;
                active.follow.watch.dirty = true;
                if !active.follow.watch.said {
                    active.follow.watch.said = true;
                    report.warnings.push(format!(
                        "{session}: no watch on {path} ({error}); its files are read on every pass"
                    ));
                }
                return;
            }
        }
    }
}
