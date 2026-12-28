//! Following an execution's transcript and the watches that say when to

use std::collections::HashSet;

use super::active::Active;
use super::files::{exit_file, watch_key};
use super::prefetch::{FollowPrefetch, TranscriptTarget};
use super::report::TickReport;
use super::state::Bridge;
use crate::driver::{AgentDriver, LineCursor, LineFacts};
use crate::event::{CheckpointReason, NewEvent, Source};
use crate::id::{AgentId, SessionId};
use crate::port::{READ_LIMIT, StoreError, TerminalError};

pub(super) struct ParsedLine {
    pub(super) start: usize,
    pub(super) facts: LineFacts,
    pub(super) cursor_before: LineCursor,
}

pub(super) struct ParsedFollowed {
    pub(super) lines: Vec<ParsedLine>,
    pub(super) final_cursor: LineCursor,
}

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

fn pending_line_len(tail: &[u8], bytes: &[u8]) -> usize {
    let retained = tail
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(tail, |at| &tail[at + 1..]);
    retained.len().saturating_add(bytes.len())
}

impl Bridge {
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
            let cursor_before = probe.clone();
            let facts = driver.read_line(&text, &mut probe);
            lines.push(ParsedLine {
                start,
                facts,
                cursor_before,
            });
        }
        ParsedFollowed {
            lines,
            final_cursor: probe,
        }
    }

    pub(super) fn parse_followed_bytes(
        driver: &dyn AgentDriver,
        cursor: &LineCursor,
        bytes: &[u8],
    ) -> Option<ParsedFollowed> {
        let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
        Some(Self::parse_followed_slice(driver, cursor, &bytes[..end]))
    }

    pub(super) fn ingest_followed_bytes(
        &self,
        target: &TranscriptTarget<'_>,
        active: &mut Active,
        bytes: &[u8],
        prefetch: &mut FollowPrefetch<'_>,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        let parsed = prefetch.parsed.take();
        let mut precommitted = prefetch.precommitted.take();
        let newly_seen = &mut *prefetch.newly_seen;
        let ParsedFollowed {
            lines,
            final_cursor,
            ..
        } = parsed.unwrap_or_else(|| {
            Self::parse_followed_slice(active.driver, &active.follow.cursor, bytes)
        });
        let seen_in_log = self
            .sessions
            .get(target.session)
            .map(|view| &view.seen_claude_events);
        let mut checkpointed = false;
        for ParsedLine {
            start,
            facts,
            cursor_before,
        } in lines
        {
            let events = facts.events;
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
                    active.follow.cursor = cursor_before;
                    active.follow.advance(&bytes[..start]);
                    return Ok(false);
                }
                checkpointed = true;
                active.checkpoint = None;
            } else if seen_turn_stop {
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
        mut prefetch: FollowPrefetch<'_>,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let watched = self.config.watch.is_some() && !active.follow.watch.is_polling();
        if watched && !active.follow.watch.is_dirty() && !self.due_to_read(active) {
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
        let read_result = match prefetch.read.take() {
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
                active.follow.watch.clear_dirty();
                active.follow.due_at =
                    (!active.follow.warned).then(|| since.saturating_add(60_001));
                return Ok(());
            }
            Err(error) => {
                active.follow.archiving.due = true;
                if !active.follow.warned {
                    active.follow.warned = true;
                    report
                        .warnings
                        .push(format!("{session}: read {path}: {error}"));
                }
                return Ok(());
            }
        };
        active.follow.due_at = (bytes.len() >= limit).then(|| self.clock.now().0);
        if !bytes.is_empty() {
            active.follow.archiving.due = true;
            active.follow.unread_since = Some(self.clock.now().0);
        }
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            if bytes.is_empty() {
                active.follow.watch.clear_dirty();
                return Ok(());
            }
            if pending_line_len(&active.follow.tail, &bytes) >= READ_LIMIT {
                active.follow.advance(&bytes);
                active.follow.watch.clear_dirty();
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
        if self.ingest_followed_bytes(&target, active, &bytes[..end], &mut prefetch, report)? {
            active.follow.advance(&bytes[..=end]);
            active.follow.watch.clear_dirty();
        }
        Ok(())
    }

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
        report.warnings.push(format!(
            "{session}: the transcript {path} shrank below the {} bytes read, \
             or was replaced: reading it again from the start",
            active.follow.offset
        ));
        active.follow.offset = 0;
        active.follow.tail.clear();
        active.follow.cursor = LineCursor {
            native: active.follow.cursor.native.clone(),
            ..LineCursor::default()
        };
        Ok(self
            .terminals
            .read_from(&active.workspace, path, 0)?
            .map(|bytes| (bytes, READ_LIMIT)))
    }

    pub(super) fn due_to_read(&self, active: &Active) -> bool {
        active
            .follow
            .due_at
            .is_some_and(|at| self.clock.now().0 >= at)
    }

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
        if !active.follow.watch.is_dirty() {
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
                if active.follow.watch.fallback_to_poll() {
                    report.warnings.push(format!(
                        "{session}: no watch on {path} ({error}); its files are read on every pass"
                    ));
                }
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
