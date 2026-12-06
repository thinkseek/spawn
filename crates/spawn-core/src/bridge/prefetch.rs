//! What a pass reads ahead of acting: running sessions, precommitted
//! checkpoints and transcript targets.

use std::collections::{HashMap, HashSet};

use super::active::Active;
use super::output::ParsedFollowed;
use crate::event::CheckpointReason;
use crate::id::{AgentId, ExecutionId, SessionId};
use crate::port::{Commit, TerminalError, WorkspaceError};

/// One transcript tail read returned by [`Bridge::read_followed`](super::state::Bridge::read_followed).
pub(super) type FollowedRead = Result<Option<(Vec<u8>, usize)>, TerminalError>;

/// Pre-committed turn checkpoints keyed by session id.
pub(super) type PrecommittedMap = HashMap<SessionId, Result<Commit, WorkspaceError>>;

/// Active session snapshot gathered at the start of [`Bridge::act`](super::state::Bridge::act).
pub(super) struct RunningSession {
    pub(super) session: SessionId,
    pub(super) agent_id: AgentId,
    pub(super) native: Option<String>,
    pub(super) active: Active,
}

/// Whose a pre-committed checkpoint is, to record one no `advance` took
/// ([`Bridge::keep_unconsumed_precommits`](super::state::Bridge::keep_unconsumed_precommits)).
pub(super) struct PrecommitOwner {
    pub(super) agent_id: AgentId,
    pub(super) execution: ExecutionId,
    pub(super) reason: CheckpointReason,
}

/// Prefetched transcript reads and pre-committed checkpoints for one pass.
pub(super) struct PrefetchedPass {
    pub(super) registered: HashSet<SessionId>,
    pub(super) reads: HashMap<SessionId, FollowedRead>,
    pub(super) parsed: HashMap<SessionId, ParsedFollowed>,
    pub(super) precommitted: PrecommittedMap,
}

/// Watch-registration state and prefetched artifacts passed into [`Bridge::advance`](super::state::Bridge::advance).
pub(super) struct AdvancePrefetch<'a> {
    pub(super) register_watch: bool,
    pub(super) read: Option<FollowedRead>,
    pub(super) parsed: Option<ParsedFollowed>,
    pub(super) precommitted: Option<&'a mut PrecommittedMap>,
    pub(super) newly_bound: &'a mut HashSet<String>,
    /// `source_event_id`s appended during this session's advance, so the
    /// ingest dedup sees keys earlier lines of the same pass just added.
    pub(super) newly_seen: &'a mut Vec<String>,
}

/// Prefetched transcript read and pre-committed checkpoints passed into [`Bridge::follow_output`](super::state::Bridge::follow_output).
pub(super) struct FollowPrefetch<'a> {
    pub(super) read: Option<FollowedRead>,
    pub(super) parsed: Option<ParsedFollowed>,
    pub(super) precommitted: Option<&'a mut PrecommittedMap>,
    /// Keys this pass's ingest has just appended; merged into the session
    /// view's `seen_claude_events` by [`Bridge::advance_running`].
    pub(super) newly_seen: &'a mut Vec<String>,
}

/// Session identity and transcript path passed into [`Bridge::ingest_followed_bytes`](super::state::Bridge::ingest_followed_bytes).
pub(super) struct TranscriptTarget<'a> {
    pub(super) agent_id: &'a AgentId,
    pub(super) session: &'a SessionId,
    pub(super) native: &'a str,
    pub(super) path: &'a str,
}
