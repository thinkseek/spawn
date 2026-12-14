//! What a pass reads ahead of acting: running sessions, precommitted

use std::collections::{HashMap, HashSet};

use super::active::Active;
use super::output::ParsedFollowed;
use crate::event::CheckpointReason;
use crate::id::{AgentId, ExecutionId, SessionId};
use crate::port::{Commit, TerminalError, WorkspaceError};

pub(super) type FollowedRead = Result<Option<(Vec<u8>, usize)>, TerminalError>;

pub(super) type PrecommittedMap = HashMap<SessionId, Result<Commit, WorkspaceError>>;

pub(super) struct RunningSession {
    pub(super) session: SessionId,
    pub(super) agent_id: AgentId,
    pub(super) native: Option<String>,
    pub(super) active: Active,
}

pub(super) struct PrecommitOwner {
    pub(super) agent_id: AgentId,
    pub(super) execution: ExecutionId,
    pub(super) reason: CheckpointReason,
}

pub(super) struct PrefetchedPass {
    pub(super) registered: HashSet<SessionId>,
    pub(super) reads: HashMap<SessionId, FollowedRead>,
    pub(super) parsed: HashMap<SessionId, ParsedFollowed>,
    pub(super) precommitted: PrecommittedMap,
}

pub(super) struct AdvancePrefetch<'a> {
    pub(super) register_watch: bool,
    pub(super) read: Option<FollowedRead>,
    pub(super) parsed: Option<ParsedFollowed>,
    pub(super) precommitted: Option<&'a mut PrecommittedMap>,
    pub(super) newly_bound: &'a mut HashSet<String>,
    pub(super) newly_seen: &'a mut Vec<String>,
}

pub(super) struct FollowPrefetch<'a> {
    pub(super) read: Option<FollowedRead>,
    pub(super) parsed: Option<ParsedFollowed>,
    pub(super) precommitted: Option<&'a mut PrecommittedMap>,
    pub(super) newly_seen: &'a mut Vec<String>,
}

pub(super) struct TranscriptTarget<'a> {
    pub(super) agent_id: &'a AgentId,
    pub(super) session: &'a SessionId,
    pub(super) native: &'a str,
    pub(super) path: &'a str,
}
