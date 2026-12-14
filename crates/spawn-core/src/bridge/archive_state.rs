//! The transcript archive's per-execution state ([`Archiving`]) and the

use crate::event::{ARCHIVE_REASON_MAX, EventKind};
use crate::transcripts;
use crate::transcripts::ArchiveProgress;

#[derive(Debug, Clone)]
pub(super) struct Archiving {
    pub(super) due: bool,
    pub(super) archived: Option<u64>,
    pub(super) behind_ms: Option<i64>,
    pub(super) known_ms: Option<i64>,
    pub(super) written: Option<ArchiveProgress>,
    pub(super) error: Option<String>,
}

impl Default for Archiving {
    fn default() -> Self {
        Self {
            due: true,
            archived: None,
            behind_ms: None,
            known_ms: None,
            written: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Pass {
    /// It copied: how far the transcript's archived offset moved.
    Copied(u64),
    /// It copied nothing, failing so (the loop's warning's words).
    Failed(String),
    /// The transcript is gone (Claude Code's cleanup deleted it) while the
    Gone,
}

impl Pass {
    pub(super) fn error(&self) -> Option<String> {
        match self {
            Self::Copied(_) => None,
            Self::Failed(error) => Some(error.clone()),
            Self::Gone => Some(ARCHIVE_GONE.to_string()),
        }
    }
}

/// The `archive.failed` reason of a transcript removed before the archive
pub const ARCHIVE_GONE: &str = "the transcript was removed before the archive had every line of it";

#[derive(Debug, Clone, Default)]
pub(super) struct ArchiveEvents {
    pub(super) failed: Option<String>,
    pub(super) stale: bool,
    pub(super) pending: Option<PendingArchiveEvent>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingArchiveEvent {
    pub(super) key: String,
    pub(super) failed: Option<String>,
    pub(super) kind: EventKind,
}

fn archive_reason(reason: &str) -> String {
    reason.chars().take(ARCHIVE_REASON_MAX).collect()
}

pub(super) enum ArchiveWanted {
    /// Nothing new: a first stale mask, or a transcript gone whose failure is
    Nothing,
    /// The state `failed` as in [`ArchiveEvents`].
    State(Option<String>),
}

pub(super) fn wanted_archive_state(entry: &mut ArchiveEvents, pass: &Pass) -> ArchiveWanted {
    match pass {
        Pass::Copied(_) => {
            entry.stale = false;
            ArchiveWanted::State(None)
        }
        Pass::Failed(reason) if reason == transcripts::MASK_CHANGED && !entry.stale => {
            entry.stale = true;
            ArchiveWanted::Nothing
        }
        Pass::Failed(reason) => {
            entry.stale = reason == transcripts::MASK_CHANGED;
            ArchiveWanted::State(Some(archive_reason(reason)))
        }
        Pass::Gone => {
            entry.stale = false;
            if entry.pending.as_ref().is_some_and(|p| p.failed.is_none()) {
                entry.pending = None;
            }
            let told = entry.failed.is_some()
                || entry.pending.as_ref().is_some_and(|p| p.failed.is_some());
            if told {
                ArchiveWanted::Nothing
            } else {
                ArchiveWanted::State(Some(ARCHIVE_GONE.to_string()))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct EndedArchive {
    pub(super) progress: ArchiveProgress,
    pub(super) error: Option<String>,
    pub(super) written: Option<ArchiveProgress>,
}

/// How much earlier than a read of a transcript Spawn takes it to be known.
pub const ARCHIVE_SLACK_MS: i64 = 2_000;

/// How often a live execution's progress record is written again when only
pub const PROGRESS_REFRESH_MS: i64 = 2_000;
