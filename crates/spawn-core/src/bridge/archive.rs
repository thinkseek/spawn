//! Keeping a running transcript's archive across passes.

use super::active::Active;
use super::archive_state::{
    ARCHIVE_SLACK_MS, ArchiveWanted, EndedArchive, PROGRESS_REFRESH_MS, Pass, PendingArchiveEvent,
    wanted_archive_state,
};
use super::files::unknown_behind;
use super::report::TickReport;
use super::state::Bridge;
use crate::event::{EventKind, Source};
use crate::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
use crate::port::{StoreError, TranscriptArchive};
use crate::transcripts;
use crate::transcripts::ArchiveProgress;

impl Bridge {
    /// Keeping a running transcript's archive across passes.
    ///
    /// Copy what the engine appended to its transcript into the archive,
    /// if there is one, and record where the archive stands
    /// ([`ArchiveProgress`]). A copy is made when the transcript was read
    /// growing on this pass, a copy failed before, or the execution is
    /// ending (`live` false); otherwise nothing was added and the
    /// transcript is only known unchanged until this pass. A failure is
    /// warned when it changes, and the copy is made again next pass; the
    /// record then says from when the archive lacks lines. A database the
    /// store cannot reach propagates ([`crate::port::is_unreachable`], #360):
    /// the pass ends and the loop reconnects rather than recording archive
    /// state against a dead log.
    pub(super) fn keep_archive(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        live: bool,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let native = self
            .sessions
            .get(session)
            .and_then(|view| view.native.clone());
        let (Some(archive), Some(native)) = (self.transcripts.as_deref(), native) else {
            return Ok(());
        };
        let path = self.transcript_of(
            active.driver,
            &active.workspace,
            Some(agent_id.as_str()),
            &native,
        );
        let state = &mut active.follow.archiving;
        if state.due || !live {
            let pass = self.copy_transcript(
                archive,
                agent_id,
                &native,
                &active.workspace,
                &path,
                (
                    &mut state.archived,
                    &mut state.behind_ms,
                    &mut state.known_ms,
                ),
            );
            self.record_archive_pass(
                agent_id,
                session,
                Some(&active.execution_id),
                &native,
                &pass,
                report,
            )?;
            let error = pass.error();
            state.due = error.is_some();
            if let Some(error) = &error
                && state.error.as_ref() != Some(error)
            {
                report
                    .warnings
                    .push(format!("{session}: archive the transcript: {error}"));
            }
            state.error = error;
        } else {
            // Nothing was added: read empty, or the watch told of no write.
            let known = self.pass_started.saturating_sub(ARCHIVE_SLACK_MS);
            state.known_ms = Some(state.known_ms.map_or(known, |was| was.max(known)));
        }
        let progress = ArchiveProgress {
            agent: agent_id.clone(),
            native,
            session: session.clone(),
            execution: active.execution_id.clone(),
            workspace: active.workspace.clone(),
            live,
            known_ms: state.known_ms.unwrap_or(i64::MIN),
            archived: state.archived,
            behind_ms: unknown_behind(state.behind_ms, state.known_ms, live),
        };
        let fresh = state.written.as_ref().is_some_and(|written| {
            ArchiveProgress {
                known_ms: written.known_ms,
                ..progress.clone()
            } == *written
                && progress.known_ms.saturating_sub(written.known_ms) < PROGRESS_REFRESH_MS
        });
        if fresh && live {
            return Ok(());
        }
        match archive.put_progress(&progress, !live) {
            Ok(()) => state.written = Some(progress.clone()),
            Err(error) if crate::port::is_unreachable(&error.to_string()) => {
                return Err(StoreError::Unreachable(error.to_string()));
            }
            Err(error) => report.warnings.push(format!(
                "{session}: record the transcript archive's progress: {error}"
            )),
        }
        if !live && progress.behind_ms.is_some() {
            self.ended_archives
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    (agent_id.clone(), progress.native.clone()),
                    EndedArchive {
                        written: Some(progress.clone()),
                        progress,
                        error: state.error.clone(),
                    },
                );
        }
        Ok(())
    }

    /// One copy of the transcript at `path` into the archive: on success the
    /// archive's length and nothing behind, known until the read; on
    /// failure the time of the first line the archive lacks, if the
    /// transcript can be read. A transcript gone while the archive lacks
    /// lines of it (`behind_ms` set) keeps `behind_ms`: nothing is behind
    /// only once every line was copied, never because the file went
    /// (objective 179 R3). What the pass did.
    pub(super) fn copy_transcript(
        &self,
        archive: &dyn TranscriptArchive,
        agent_id: &AgentId,
        native: &str,
        workspace: &WorkspaceId,
        path: &str,
        (archived, behind_ms, known_ms): (&mut Option<u64>, &mut Option<i64>, &mut Option<i64>),
    ) -> Pass {
        let read_at = self.clock.now().0.saturating_sub(ARCHIVE_SLACK_MS);
        let known = |known_ms: &mut Option<i64>| {
            *known_ms = Some(known_ms.map_or(read_at, |was| was.max(read_at)));
        };
        // The mask first: without it nothing is copied (objective 175).
        let copied = match self.archive_mask.as_deref() {
            None => transcripts::archive_to(
                self.terminals.as_ref(),
                archive,
                None,
                workspace,
                path,
                agent_id,
                native,
            ),
            Some(source) => match source.mask() {
                Err(why) => Err(format!("the credential mask: {why}")),
                Ok(mask) => {
                    let current = || source.current(&mask);
                    let masking = transcripts::Masking {
                        mask: mask.clone(),
                        current: &current,
                    };
                    transcripts::archive_to(
                        self.terminals.as_ref(),
                        archive,
                        Some(&masking),
                        workspace,
                        path,
                        agent_id,
                        native,
                    )
                }
            },
        };
        match copied {
            Ok(done) if done.gone && behind_ms.is_some() => {
                known(known_ms);
                Pass::Gone
            }
            Ok(done) => {
                let moved = done
                    .offset
                    .map_or(0, |offset| offset.saturating_sub(archived.unwrap_or(0)));
                if done.offset.is_some() {
                    *archived = done.offset;
                }
                *behind_ms = None;
                known(known_ms);
                Pass::Copied(moved)
            }
            Err(error) => {
                // The first line it lacks stays the first while nothing more
                // is archived: read once, once it reads a time. "No time that
                // reads" (`i64::MIN`, which holds every window open) is read
                // again each pass: the line may have been half written (S33).
                if behind_ms.is_none_or(|at| at == i64::MIN) {
                    match transcripts::first_line_ms(
                        self.terminals.as_ref(),
                        workspace,
                        path,
                        archived.unwrap_or(0),
                    ) {
                        Ok(at) => {
                            *behind_ms = at;
                            known(known_ms);
                        }
                        Err(_) => return Pass::Failed(error),
                    }
                } else {
                    known(known_ms);
                }
                Pass::Failed(error)
            }
        }
    }

    /// Record a change of one transcript's archive state (objective 179),
    /// after each pass that tried a copy, on the session's own stream:
    /// - `archive.failed {native, reason}` when the pass failed for a reason
    ///   other than the one recorded last (cut to [`ARCHIVE_REASON_MAX`](crate::event::ARCHIVE_REASON_MAX));
    ///   a first [`transcripts::MASK_CHANGED`] records nothing (a rotation
    ///   between the mask and the read is copied next pass), a second in a
    ///   row does;
    /// - `archive.resumed {native, copied}` at the first pass that copied
    ///   after a recorded failure;
    /// - for a transcript gone with lines the archive lacks ([`Pass::Gone`]),
    ///   never a resume: a recorded failure, or one still waiting, stands;
    ///   with neither, the loss is recorded once ([`ARCHIVE_GONE`](super::archive_state::ARCHIVE_GONE));
    /// - nothing while the state is what the log holds.
    ///
    /// A change gets its key (`archive:<native>:<ms>:<n>`) when it is first
    /// tried and keeps it until the log takes it: a failed append is warned
    /// and tried again next pass under the same key, so a log that took it
    /// and lost its answer stores it once; a newer change replaces it. What
    /// the log holds is also read back as it is folded
    /// ([`Self::fold_archive_event`]), so a restarted Bridge neither says a
    /// failure again nor leaves one ended while it was down unended.
    pub(super) fn record_archive_pass(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        execution: Option<&ExecutionId>,
        native: &str,
        pass: &Pass,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let mut events = self
            .archive_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = events
            .entry((agent_id.clone(), native.to_string()))
            .or_default();
        if let ArchiveWanted::State(wanted) = wanted_archive_state(entry, pass) {
            if wanted == entry.failed {
                entry.pending = None;
            } else if entry
                .pending
                .as_ref()
                .is_none_or(|pending| pending.failed != wanted)
            {
                let n = self
                    .archive_keys
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let kind = match (&wanted, pass) {
                    (Some(reason), _) => EventKind::ArchiveFailed {
                        native: native.to_string(),
                        reason: reason.clone(),
                    },
                    (None, Pass::Copied(copied)) => EventKind::ArchiveResumed {
                        native: native.to_string(),
                        copied: *copied,
                    },
                    // Only a copy wants the state resumed.
                    (None, _) => return Ok(()),
                };
                entry.pending = Some(PendingArchiveEvent {
                    key: format!("archive:{native}:{}:{n}", self.clock.now().0),
                    failed: wanted,
                    kind,
                });
            }
        }
        if let Some(pending) = entry.pending.clone() {
            match self.append(
                agent_id,
                session,
                execution,
                Source::Bridge,
                Some(pending.key),
                pending.kind,
            ) {
                Ok(()) => {
                    entry.failed = pending.failed;
                    entry.pending = None;
                }
                Err(error) => {
                    // A lost database ends the pass: the pending archive event
                    // stays under its key and is retried after reconnect, so it
                    // is neither warned away nor folded as recorded (#360).
                    if crate::port::is_unreachable(&error.to_string()) {
                        return Err(error);
                    }
                    report.warnings.push(format!(
                        "{session}: record the transcript archive's state: {error}"
                    ));
                }
            }
        }
        Ok(())
    }
}
