//! The transcript archive's per-execution state ([`Archiving`]) and the
//! archive events a pass decides to record.

use crate::event::{ARCHIVE_REASON_MAX, EventKind};
use crate::transcripts;
use crate::transcripts::ArchiveProgress;

/// How far the archive has an execution's transcript ([`Bridge::keep_archive`](super::state::Bridge::keep_archive)),
/// as written to its progress record ([`ArchiveProgress`]).
#[derive(Debug, Clone)]
pub(super) struct Archiving {
    /// The transcript may hold bytes the archive lacks (it was read
    /// growing, or a copy failed): a copy is made on this pass.
    pub(super) due: bool,
    /// How far into the transcript the archive reaches after the last copy
    /// that succeeded ([`transcripts::Archived::offset`]).
    pub(super) archived: Option<u64>,
    /// The time of the first line the archive lacks, after a copy failed.
    pub(super) behind_ms: Option<i64>,
    /// Until when the transcript is known ([`ArchiveProgress::known_ms`]).
    pub(super) known_ms: Option<i64>,
    /// The record last written.
    pub(super) written: Option<ArchiveProgress>,
    /// The last copy's failure, warned when it changes.
    pub(super) error: Option<String>,
}

impl Default for Archiving {
    fn default() -> Self {
        Self {
            // Nothing is known of the file yet: the first pass copies.
            due: true,
            archived: None,
            behind_ms: None,
            known_ms: None,
            written: None,
            error: None,
        }
    }
}

/// What one copy of a transcript into the archive did (objective 179).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Pass {
    /// It copied: how far the transcript's archived offset moved.
    Copied(u64),
    /// It copied nothing, failing so (the loop's warning's words).
    Failed(String),
    /// The transcript is gone (Claude Code's cleanup deleted it) while the
    /// archive lacks lines of it: nothing can be copied, nor ever resumed.
    Gone,
}

impl Pass {
    /// The failure the loop warns of, if the pass did not copy.
    pub(super) fn error(&self) -> Option<String> {
        match self {
            Self::Copied(_) => None,
            Self::Failed(error) => Some(error.clone()),
            Self::Gone => Some(ARCHIVE_GONE.to_string()),
        }
    }
}

/// The `archive.failed` reason of a transcript removed before the archive
/// had every line of it (objective 179 R4).
pub const ARCHIVE_GONE: &str = "the transcript was removed before the archive had every line of it";

/// What the log was told of one transcript's archive state
/// ([`Bridge::record_archive_pass`](super::state::Bridge::record_archive_pass)).
#[derive(Debug, Clone, Default)]
pub(super) struct ArchiveEvents {
    /// The reason of the `archive.failed` the log holds last, `None` when it
    /// holds none or an `archive.resumed` after it.
    pub(super) failed: Option<String>,
    /// The last pass failed with [`transcripts::MASK_CHANGED`]: a second in
    /// a row is a failure (a rotation between the mask and the read is
    /// copied on the next pass).
    pub(super) stale: bool,
    /// A change tried and not yet taken by the log: tried again each pass
    /// under its key until it is, or until a newer change replaces it.
    pub(super) pending: Option<PendingArchiveEvent>,
}

/// An archive event waiting for the log: its key, the state it tells
/// (`failed` as in [`ArchiveEvents`]) and the event.
#[derive(Debug, Clone)]
pub(super) struct PendingArchiveEvent {
    pub(super) key: String,
    pub(super) failed: Option<String>,
    pub(super) kind: EventKind,
}

/// `reason` cut to [`ARCHIVE_REASON_MAX`] characters, on a character
/// boundary.
fn archive_reason(reason: &str) -> String {
    reason.chars().take(ARCHIVE_REASON_MAX).collect()
}

/// What a pass wants the log told of a transcript's archive state.
pub(super) enum ArchiveWanted {
    /// Nothing new: a first stale mask, or a transcript gone whose failure is
    /// already told or waiting to be.
    Nothing,
    /// The state `failed` as in [`ArchiveEvents`].
    State(Option<String>),
}

/// What `pass` wants the log told, given what it was told (`entry`).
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
            // A gone transcript never reads resumed.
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

/// An ended execution whose transcript the archive may still lack
/// ([`Bridge::archive_ended`](super::state::Bridge::archive_ended)): its last record, and the copy's last failure.
#[derive(Debug, Clone)]
pub(super) struct EndedArchive {
    pub(super) progress: ArchiveProgress,
    pub(super) error: Option<String>,
    /// The record as last written, if it was.
    pub(super) written: Option<ArchiveProgress>,
}

/// How much earlier than a read of a transcript Spawn takes it to be known:
/// a line is stamped before it is written, and the watch tells of a write a
/// moment after it.
pub const ARCHIVE_SLACK_MS: i64 = 2_000;

/// How often a live execution's progress record is written again when only
/// the time it is known until moved.
pub const PROGRESS_REFRESH_MS: i64 = 2_000;
