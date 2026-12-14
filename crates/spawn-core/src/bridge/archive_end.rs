//! The archive of an ended execution, its events, and the archives

use super::archive_state::EndedArchive;
use super::files::unknown_behind;
use super::report::TickReport;
use super::state::Bridge;
use crate::event::{EventKind, NewEvent};
use crate::id::AgentId;
use crate::port::StoreError;
use crate::transcripts::ArchiveProgress;

impl Bridge {
    pub(super) fn fold_archive_event(&self, event: &NewEvent) {
        let (native, failed) = match &event.kind {
            EventKind::ArchiveFailed { native, reason } => (native, Some(reason.clone())),
            EventKind::ArchiveResumed { native, .. } => (native, None),
            _ => return,
        };
        if let Some(n) = event
            .source_event_id
            .as_deref()
            .and_then(|key| key.rsplit(':').next())
            .and_then(|n| n.parse::<u64>().ok())
        {
            self.archive_keys
                .fetch_max(n.saturating_add(1), std::sync::atomic::Ordering::Relaxed);
        }
        self.archive_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((event.agent_id.clone(), native.clone()))
            .or_default()
            .failed = failed;
    }

    pub(super) fn archive_ended(&self, report: &mut TickReport) -> Result<(), StoreError> {
        let Some(archive) = self.transcripts.as_deref() else {
            return Ok(());
        };
        let ended: Vec<((AgentId, String), EndedArchive)> = self
            .ended_archives
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for (key, mut entry) in ended {
            if !self.config.shard.owns_session(&entry.progress.session) {
                continue;
            }
            let live = self.sessions.values().any(|view| {
                view.active.is_some()
                    && view.agent_id == key.0
                    && view.native.as_deref() == Some(key.1.as_str())
            });
            let progress = &mut entry.progress;
            let done = if live {
                true
            } else {
                let path = self.transcript_of(
                    self.session_driver(&progress.session),
                    &progress.workspace,
                    Some(progress.agent.as_str()),
                    &progress.native,
                );
                let mut known = (progress.known_ms != i64::MIN).then_some(progress.known_ms);
                let pass = self.copy_transcript(
                    archive,
                    &progress.agent,
                    &progress.native,
                    &progress.workspace,
                    &path,
                    (&mut progress.archived, &mut progress.behind_ms, &mut known),
                );
                self.record_archive_pass(
                    &progress.agent,
                    &progress.session,
                    Some(&progress.execution),
                    &progress.native,
                    &pass,
                    report,
                )?;
                let error = pass.error();
                if let Some(error) = &error
                    && entry.error.as_ref() != Some(error)
                {
                    report.warnings.push(format!(
                        "{}: archive the transcript of ended {}: {error}",
                        progress.session, progress.execution
                    ));
                }
                entry.error = error;
                progress.live = false;
                progress.known_ms = known.unwrap_or(i64::MIN);
                progress.behind_ms = unknown_behind(progress.behind_ms, known, false);
                let unchanged = entry.written.as_ref().is_some_and(|written| {
                    ArchiveProgress {
                        known_ms: written.known_ms,
                        ..progress.clone()
                    } == *written
                });
                let put = if unchanged {
                    Ok(())
                } else {
                    archive.put_progress(progress, true)
                };
                match &put {
                    Ok(()) => entry.written = Some(progress.clone()),
                    Err(put) if crate::port::is_unreachable(&put.to_string()) => {
                        return Err(StoreError::Unreachable(put.to_string()));
                    }
                    Err(put) => report.warnings.push(format!(
                        "{}: record the transcript archive's progress: {put}",
                        progress.session
                    )),
                }
                put.is_ok() && progress.behind_ms.is_none()
            };
            let mut list = self
                .ended_archives
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if done {
                list.remove(&key);
            } else {
                list.insert(key, entry);
            }
        }
        Ok(())
    }

    pub(super) fn recover_archives(&mut self) {
        let mut list = self
            .ended_archives
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        list.clear();
        let Some(archive) = self.transcripts.as_deref() else {
            return;
        };
        let records = match archive.progress() {
            Ok(records) => records,
            Err(error) => {
                eprintln!("spawn: the transcript archive's progress: {error}");
                return;
            }
        };
        for record in records {
            let running = self.sessions.values_mut().find_map(|view| {
                (view.agent_id == record.agent
                    && view.native.as_deref() == Some(record.native.as_str()))
                .then_some(view.active.as_mut())
                .flatten()
            });
            if let Some(active) = running {
                active.follow.archiving.archived = record.archived;
                continue;
            }
            if self.config.shard.owns_session(&record.session)
                && (record.live || record.behind_ms.is_some())
            {
                list.insert(
                    (record.agent.clone(), record.native.clone()),
                    EndedArchive {
                        written: Some(record.clone()),
                        progress: record,
                        error: None,
                    },
                );
            }
        }
    }
}
