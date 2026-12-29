//! Ports to external systems.

use std::time::Duration;

use thiserror::Error;

use crate::command::{Claimed, Outcome, Submission};
use crate::event::{Appended, EventKind, EventRecord, Fork, GlobalPosition, NewEvent, Source};
use crate::id::{
    AgentId, BranchName, CommandId, CommitId, Principal, SessionId, TerminalName, WorkspaceId,
};
use crate::tui::{KeyChord, KeyChordSequence, ScreenGuard, TuiSnapshot};

/// Storage failure.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The attempt no longer holds the lease of the command.
    #[error("lease of {command} attempt {attempt} is no longer held")]
    LeaseLost {
        /// Command.
        command: CommandId,
        /// Rejected attempt.
        attempt: u32,
    },
    /// The store refused the input, for example an unknown action type.
    #[error("rejected: {0}")]
    Rejected(String),
    /// Stored data does not match the schema.
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
    /// The backend failed.
    #[error("storage backend failure: {0}")]
    Backend(String),
    /// The backend failed with a transaction-concurrency SQLSTATE, carrying
    /// the real PostgreSQL code so retry classification does not depend on
    /// message text that user data could forge.
    #[error("storage backend failure: {message}")]
    BackendRetry {
        /// Rendered backend message (the same shape as [`Self::Backend`]).
        message: String,
        /// The PostgreSQL SQLSTATE (`40P01` deadlock or `40001` serialization failure).
        sqlstate: String,
    },
    /// The database could not be reached: no server answered, the
    #[error("{UNREACHABLE}: {0}")]
    Unreachable(String),
}

impl StoreError {
    /// The same error, its message led by `what` was being done: the kind
    #[must_use]
    pub fn during(self, what: &str) -> Self {
        match self {
            Self::Rejected(message) => Self::Rejected(format!("{what}: {message}")),
            Self::Corrupt(message) => Self::Corrupt(format!("{what}: {message}")),
            Self::Backend(message) => Self::Backend(format!("{what}: {message}")),
            Self::BackendRetry { message, sqlstate } => Self::BackendRetry {
                message: format!("{what}: {message}"),
                sqlstate,
            },
            Self::Unreachable(message) => Self::Unreachable(format!("{what}: {message}")),
            lost @ Self::LeaseLost { .. } => lost,
        }
    }
}

/// The prefix of every [`StoreError::Unreachable`]: what a caller holding
pub const UNREACHABLE: &str = "database unreachable";

/// Whether an error's text is a [`StoreError::Unreachable`]: the store
pub fn is_unreachable(error: &str) -> bool {
    error.contains(UNREACHABLE)
}

/// Records a reader of the whole log asks for in one
pub const READ_BATCH: usize = 5_000;

/// Append-only event log with per-session and global order.
pub trait EventLog: Send + Sync {
    /// Append one event. A repeated `(session, source, source_event_id)`
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError>;

    /// All events with `position > after`, in order, at most `limit`.
    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError>;

    /// The session's open execution as the log has it: the record of its
    fn open_execution(&self, session: &SessionId) -> Result<Option<EventRecord>, StoreError> {
        const BATCH: usize = 1000;
        let mut after = GlobalPosition(0);
        let mut open: Option<EventRecord> = None;
        loop {
            let batch = self.read_global(after, BATCH)?;
            for record in &batch {
                let event = &record.event;
                if event.session_id != *session || event.execution_id.is_none() {
                    continue;
                }
                match &event.kind {
                    EventKind::ExecutionStarted { .. } => open = Some(record.clone()),
                    EventKind::ExecutionEnded { .. }
                        if event.source == Source::Bridge
                            && open.as_ref().is_some_and(|started| {
                                started.event.execution_id == event.execution_id
                            }) =>
                    {
                        open = None;
                    }
                    _ => {}
                }
            }
            match batch.last() {
                Some(last) if batch.len() == BATCH => after = last.position,
                _ => return Ok(open),
            }
        }
    }
}

/// One persisted per-session cold-start fold snapshot (issue #379 Goal 3,
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldSnapshotRow {
    /// The session the fold is of (`spawn_events.session_id`).
    pub session_id: String,
    /// The snapshot format version (`FOLD_SNAPSHOT_VERSION`).
    pub fold_version: u32,
    /// The greatest event id folded into the snapshot: the watermark the
    pub last_event_id: u64,
    /// The codec envelope bytes (one header line, its digest, the compact
    pub payload: Vec<u8>,
}

/// Persistence for per-session fold snapshots. The PostgreSQL adapter keeps
pub trait SessionFoldSnapshotStore: Send + Sync {
    /// Every stored snapshot row, one per session, for a cold start.
    fn load_fold_snapshots(&self) -> Result<Vec<FoldSnapshotRow>, StoreError>;

    /// Forget a damaged row if it is still current. Stores that overwrite
    fn discard_corrupt_fold_snapshot(&self, _row: &FoldSnapshotRow) -> Result<(), StoreError> {
        Ok(())
    }

    /// Never regress the watermark. A format change can replace an equal
    fn upsert_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError>;
}

/// Validated non-empty horizontal shard partition (`total >= 1`, `index < total`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShardPartition {
    index: u16,
    total: u16,
}

impl ShardPartition {
    /// Construct a validated partition `index/total` (`total >= 1`, `index < total`).
    pub fn new(index: u16, total: u16) -> Result<Self, String> {
        if total == 0 {
            return Err("shard total must be at least 1".to_string());
        }
        if index >= total {
            return Err(format!(
                "shard index {index} must be less than total {total}"
            ));
        }
        Ok(Self { index, total })
    }

    /// Zero-based partition index (`< total`).
    pub const fn index(self) -> u16 {
        self.index
    }

    /// Total partition count (`>= 1`).
    pub const fn total(self) -> u16 {
        self.total
    }
}

impl std::fmt::Display for ShardPartition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.index, self.total)
    }
}

/// Closed-set horizontal sharding assignment for a [`crate::bridge::Bridge`] worker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BridgeShard {
    /// Single-Bridge mode owning every session.
    #[default]
    All,
    /// Deterministic subset `index` of `total` partitions (`total >= 1`, `index < total`).
    Partition(ShardPartition),
}

impl BridgeShard {
    /// Construct a validated partition `index/total` (`total >= 1`, `index < total`).
    pub fn partition(index: u16, total: u16) -> Result<Self, String> {
        ShardPartition::new(index, total).map(Self::Partition)
    }

    /// Fail-closed parser for `"index/total"` shard specifications (rejects whitespace).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((index_raw, total_raw)) = raw.split_once('/') else {
            return Err(format!(
                "expected \"index/total\" (e.g. \"0/4\"), got {raw:?}"
            ));
        };
        if index_raw.is_empty()
            || total_raw.is_empty()
            || !index_raw.bytes().all(|b| b.is_ascii_digit())
            || !total_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(format!(
                "expected unsigned digits in \"index/total\", got {raw:?}"
            ));
        }
        let index = index_raw
            .parse::<u16>()
            .map_err(|err| format!("invalid shard index in {raw:?}: {err}"))?;
        let total = total_raw
            .parse::<u16>()
            .map_err(|err| format!("invalid shard total in {raw:?}: {err}"))?;
        Self::partition(index, total)
    }

    /// Partition pair `(index, total)` (`All` maps to `(0, 1)`).
    pub const fn index_and_total(self) -> (u16, u16) {
        match self {
            Self::All => (0, 1),
            Self::Partition(partition) => (partition.index(), partition.total()),
        }
    }

    /// Deterministic hash ownership check for `session`.
    pub fn owns_session(&self, session: &SessionId) -> bool {
        match *self {
            Self::All => true,
            Self::Partition(partition) => {
                crate::server_error::fnv1a64(session.as_str()) % u64::from(partition.total())
                    == u64::from(partition.index())
            }
        }
    }
}

/// Live horizontal shard coverage reported by a backing [`CommandQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardCoverage {
    /// Configured cluster shard count (`total >= 1`).
    pub total: u16,
    /// Sorted distinct shard indices currently owned by live workers.
    pub present: Vec<u16>,
    /// Sorted shard indices in `0..total` currently missing a live owner.
    pub missing: Vec<u16>,
}

impl ShardCoverage {
    /// True when every shard `0..total` currently has a live owner.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }
}

/// Policy controlling whether a partitioned Bridge (`total > 1`) refuses work
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ShardCoveragePolicy {
    /// Fail closed before claiming if any sibling partition in `0..total` is missing.
    RequireComplete,
    /// Allow claiming this shard's partition even when sibling shards are absent
    #[default]
    AllowIncomplete,
}

impl std::fmt::Display for BridgeShard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::All => f.write_str("all"),
            Self::Partition(partition) => partition.fmt(f),
        }
    }
}

/// Exclusive ownership of one named Bridge worker.
pub trait CommandOwnership: Send + Sync {}

/// Leased command queue.
pub trait CommandQueue: Send + Sync {
    /// Exclusively own `worker` for the returned guard's life, then make its
    fn recover_worker(
        &self,
        worker: &str,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError>;

    /// Acquire exclusive worker ownership for `shard`, failing closed when any
    fn recover_worker_for_shard(
        &self,
        worker: &str,
        shard: BridgeShard,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        match shard {
            BridgeShard::All => self.recover_worker(worker),
            BridgeShard::Partition(partition) => Err(StoreError::Rejected(format!(
                "command queue does not support sharded recovery for partition {partition}"
            ))),
        }
    }

    /// Snapshot live shard coverage across `0..total`, if the queue tracks shard topology.
    fn shard_coverage(&self) -> Result<Option<ShardCoverage>, StoreError> {
        Ok(None)
    }

    /// Record that `worker`, which owns its name ([`Self::recover_worker`]),
    fn record_engine_check(
        &self,
        _worker: &str,
        _running: &[crate::id::ExecutionId],
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Insert a command and its `command.accepted` event atomically. A
    fn submit(
        &self,
        principal: &Principal,
        submission: &Submission,
    ) -> Result<CommandId, StoreError>;

    /// Lease the oldest unfinished command of a session that has no live
    fn claim(&self, worker: &str, ttl: Duration) -> Result<Option<Claimed>, StoreError>;

    /// Lease the oldest unfinished command whose session is owned by `shard`
    fn claim_for_shard(
        &self,
        worker: &str,
        ttl: Duration,
        shard: BridgeShard,
    ) -> Result<Option<Claimed>, StoreError> {
        match shard {
            BridgeShard::All => self.claim(worker, ttl),
            BridgeShard::Partition(partition) => Err(StoreError::Rejected(format!(
                "command queue does not support sharded claiming for partition {partition}"
            ))),
        }
    }

    /// Record the outcome and its `command.finished` event atomically.
    fn finish(&self, claimed: &Claimed, outcome: &Outcome) -> Result<(), StoreError>;

    /// Leave a claimed command unfinished and make it claimable again after
    fn release(&self, claimed: &Claimed, retry_in: Duration) -> Result<(), StoreError> {
        let _ = (claimed, retry_in);
        Ok(())
    }

    /// Extend the current claim's lease by `ttl` while the Bridge is still
    fn renew_lease(&self, claimed: &Claimed, ttl: Duration) -> Result<(), StoreError> {
        let _ = (claimed, ttl);
        Ok(())
    }
}

/// Workspace store refusal or failure.
#[derive(Debug, Clone, Error)]
pub enum WorkspaceError {
    /// The store refused the call with a structured code.
    #[error("workspace refused: {code}: {message}")]
    Refused {
        /// Backend error code, for example `NoCommit`.
        code: String,
        /// Backend message.
        message: String,
    },
    /// The backend could not run or printed an unexpected answer.
    #[error("workspace unavailable: {0}")]
    Unavailable(String),
}

/// The [`WorkspaceError::Refused`] code of a checkpoint of a workspace that
pub const WORKSPACE_STALE: &str = "WorkspaceStale";

/// The [`WorkspaceError::Refused`] code of a merge of main into a workspace
pub const MERGE_WAITS: &str = "MergeWaits";

/// The [`WorkspaceError::Refused`] code of a background mount that was
pub const MOUNT_CANCELLED: &str = "MountCancelled";

/// The [`WorkspaceError::Refused`] code of a delayed/abandoned unmount that
pub const UNMOUNT_IN_USE: &str = "UnmountInUse";

/// What [`WorkspaceStore::hold`] returns: the workspace is held until it is
pub type Hold = Box<dyn std::any::Any + Send>;

/// Result of a workspace commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Commit {
    /// The workspace store published a new commit.
    Created(CommitId),
    /// The workspace had no changes.
    Unchanged,
    /// The branch was gone from the store while its workspace was mounted
    Recreated {
        /// The branch's new head.
        commit: CommitId,
        /// What it was made on, if anything.
        parent: Option<CommitId>,
    },
}

/// Result of [`WorkspaceStore::set_aside`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetAside {
    /// The branch already holds the start's tree: nothing to set aside.
    Unchanged,
    /// `commit`, whose first parent is `kept`, has the start's tree; `kept`
    Created {
        /// Newly recorded clean commit SHA carrying the start's tree.
        commit: CommitId,
        /// Commit SHA holding the dirty or conflicting work set aside.
        kept: CommitId,
        /// Repository-relative paths that differ between `commit` and `kept`.
        files: Vec<String>,
    },
}

/// Result of [`WorkspaceStore::ensure_branch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Branch {
    /// The branch was already there and stays where it is.
    Existing,
    /// The branch was created.
    Created(Fork),
}

/// What a start's `from` names: another agent's branch head, or a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkFrom {
    /// The head of this agent's branch.
    Agent(AgentId),
    /// A full commit id (40 or 64 hex digits).
    Commit(CommitId),
}

impl ForkFrom {
    /// Parse a `from`. Anything but an agent id or a full lowercase commit
    pub fn parse(from: &str) -> Result<Self, WorkspaceError> {
        let refused = || WorkspaceError::Refused {
            code: "BadFrom".to_string(),
            message: format!("from {from:?} is neither an agent id nor a full commit id"),
        };
        if from.starts_with('-') {
            return Err(refused());
        }
        if let Ok(agent) = AgentId::new(from) {
            return Ok(Self::Agent(agent));
        }
        let hex = from
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if hex && matches!(from.len(), 40 | 64) {
            return CommitId::new(from).map(Self::Commit).map_err(|_| refused());
        }
        Err(refused())
    }
}

/// Result of [`WorkspaceStore::merge_main_clean`] and of the mounted-workspace
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BaseMerge {
    /// The branch already contains the source's `main`.
    #[default]
    Current,
    /// `main` was merged in: the workspace directory and then the branch
    Merged {
        /// The merge commit, now the branch head.
        commit: CommitId,
        /// Paths the merge changed in the workspace.
        files: Vec<String>,
    },
    /// `main` conflicts with the branch in `files`. The branch did not move.
    Conflicted {
        /// Conflicting paths.
        files: Vec<String>,
        /// The workspace holds the merge with conflict markers in `files`
        marked: bool,
    },
}

/// Versioned file storage used by the Bridge.
pub trait WorkspaceStore: Send + Sync {
    /// Name of the store, recorded with every artifact.
    fn project(&self) -> &str;

    /// Create `branch` unless it exists: at `from` when given (see
    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError>;

    /// Materialize `branch` where the engine can run. The id names the
    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError>;

    /// Materialize `branch` only while `ready` still wants the mount.
    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        ready().map_err(|why| WorkspaceError::Refused {
            code: MOUNT_CANCELLED.to_string(),
            message: why,
        })?;
        self.mount(branch)
    }

    /// `workspace` as this store names it now ([`Self::mount`]). An id
    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        workspace.clone()
    }

    /// Commit the workspace. No changes is [`Commit::Unchanged`]. A branch
    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError>;

    /// Unmount the workspace. Committed state stays on the branch.
    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError>;

    /// Unmount `workspace` only while `ready` still allows it.
    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        ready()?;
        self.unmount(workspace)
    }

    /// Whether `workspace` is currently mounted in this store. Used when a
    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        let _ = workspace;
        true
    }

    /// Merge `main` into `branch`, which is not mounted, only when the merge
    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        let _ = branch;
        Ok(BaseMerge::Current)
    }

    /// Not called by the Bridge, which merges main only at a start or resume
    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        let _ = workspace;
        Ok(BaseMerge::Current)
    }

    /// [`Self::merge_base`], only while `ready` says the agent is idle (no
    fn merge_base_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<BaseMerge, WorkspaceError> {
        ready().map_err(|why| WorkspaceError::Refused {
            code: MERGE_WAITS.to_string(),
            message: why,
        })?;
        self.merge_base(workspace)
    }

    /// Hold `workspace` against [`Self::merge_base_when`] until the returned
    fn hold(&self, workspace: &WorkspaceId) -> Option<Hold> {
        let _ = workspace;
        None
    }

    /// Set aside the work on `branch` since the commit `start` (a checkpoint
    fn set_aside(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
    ) -> Result<SetAside, WorkspaceError> {
        let _ = (branch, start, message);
        Ok(SetAside::Unchanged)
    }

    /// What the store must tell the agent of the workspace and has not
    fn notices(&self, workspace: &WorkspaceId) -> Vec<String>;

    /// A prompt typed into the agent's engine carried `notices` (as
    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]);

    /// The commit `branch` points at, `None` when the branch does not exist
    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        let _ = branch;
        Ok(None)
    }
}

/// Terminal failure.
#[derive(Debug, Error)]
#[error("terminal failure: {0}")]
pub struct TerminalError(pub String);

/// Optimistic CAS guard passed to [`TerminalHost::send_key_chords`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyGuard {
    /// Require the entire visible screen hash (`TuiSnapshot::guard`) to match.
    FullScreen(ScreenGuard),
    /// Require only the active dialog's anchored content, choices, and
    Dialog(ScreenGuard),
}

impl std::fmt::Display for KeyGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FullScreen(guard) => write!(f, "full:{guard}"),
            Self::Dialog(guard) => write!(f, "dialog:{guard}"),
        }
    }
}

impl KeyGuard {
    /// Verifies that `snapshot` is `StyledVt` (`selection_observable`) and
    pub fn verify(
        self,
        terminal: &str,
        snapshot: Option<&crate::tui::TuiSnapshot>,
    ) -> Result<(), KeySendError> {
        let unobs = |reason: &str| KeySendError::UnobservableSelection {
            terminal: terminal.to_string(),
            reason: reason.to_string(),
        };
        let snapshot =
            snapshot.ok_or_else(|| unobs("terminal has no snapshot for guarded key send"))?;
        if !snapshot.selection_observable() {
            return Err(unobs(
                "guarded key send rejected under PlainTextOnly fidelity",
            ));
        }
        let mismatch = match self {
            Self::FullScreen(expected) => {
                let got = snapshot.guard();
                (got != expected).then(|| format!("full:{got}"))
            }
            Self::Dialog(expected) => match snapshot.dialog_guard() {
                Some(got) if got == expected => None,
                Some(got) => Some(format!("dialog:{got}")),
                None => Some("dialog:none".to_string()),
            },
        };
        if let Some(got) = mismatch {
            return Err(KeySendError::GuardMismatch {
                terminal: terminal.to_string(),
                expected: self,
                got,
            });
        }
        Ok(())
    }
}

/// Typed failure returned by [`TerminalHost::send_key_chords`].
#[derive(Debug, Error)]
pub enum KeySendError {
    /// The guarded screen or dialog state drifted before keys were sent.
    #[error("guard_mismatch: terminal {terminal} screen changed (expected {expected}, got {got})")]
    GuardMismatch {
        /// Terminal that drifted.
        terminal: String,
        /// Guard required by the caller.
        expected: KeyGuard,
        /// Guard observed at send time.
        got: String,
    },
    /// Selection fidelity was unavailable (`PlainTextOnly` or missing snapshot).
    #[error("unobservable_selection: terminal {terminal}: {reason}")]
    UnobservableSelection {
        /// Terminal whose selection state was unobservable.
        terminal: String,
        /// Reason selection observation failed.
        reason: String,
    },
    /// Underlying terminal transport or host failure.
    #[error(transparent)]
    Terminal(#[from] TerminalError),
}

impl KeySendError {
    /// True when retrying after capturing a fresh snapshot may succeed.
    #[must_use]
    pub const fn is_guard_retryable(&self) -> bool {
        matches!(
            self,
            Self::GuardMismatch { .. } | Self::UnobservableSelection { .. }
        )
    }
}

/// Process to start in a new terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Terminal session name.
    pub terminal: TerminalName,
    /// Workspace the process runs in.
    pub workspace: WorkspaceId,
    /// Directory the process starts in, as seen by the terminal host.
    pub cwd: String,
    /// Executable.
    pub program: String,
    /// Arguments, passed without shell interpretation.
    pub arguments: Vec<String>,
    /// Environment of the process.
    pub environment: Vec<(String, String)>,
}

/// One terminal server, told as a process is: its pid and when it started
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TerminalServer {
    /// The server's process id.
    pub pid: u32,
    /// When it started, ms since the epoch (tmux keeps whole seconds).
    pub started_at_ms: i64,
}

/// What [`TerminalHost::server`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSeen {
    /// No terminal server answers: every terminal is gone with it.
    Gone,
    /// A server answers (or the host cannot tell that none does), and is
    Answers(Option<TerminalServer>),
}

/// What a terminal hosts ([`TerminalHost::runner`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runner {
    /// The runner the host started there, alive.
    Running,
    /// No terminal of that name.
    Gone,
    /// A terminal of that name that does not host that runner: why, as the
    Untracked(String),
}

/// The most bytes one [`TerminalHost::read_from`] returns: a file an agent
pub const READ_LIMIT: usize = 8 << 20;

/// Legacy upper bound on subdirectory names returned by [`TerminalHost::list_dirs`].
pub const LIST_DIRS_LIMIT: usize = 64;

/// Default upper bound on directory entries scanned when discovering
pub const DEFAULT_SESSION_SCAN_LIMIT: usize = 4096;

/// What a terminal host that watches agents itself (Herdr) says an agent
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentStatus {
    /// At its prompt, nothing running that the host can see.
    Idle,
    /// A turn runs.
    Working,
    /// A dialog of the agent's waits for an answer.
    Blocked,
    /// The host cannot tell (starting up, an unknown screen).
    Unknown,
}

impl AgentStatus {
    /// The status as Herdr names it (`idle`, `done`, `working`, `blocked`,
    pub fn from_herdr(status: &str) -> Self {
        match status {
            "idle" | "done" => Self::Idle,
            "working" => Self::Working,
            "blocked" => Self::Blocked,
            _ => Self::Unknown,
        }
    }
}

/// One reading of the agent a terminal hosts, as the terminal host's own
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReading {
    /// The agent the host detected in the pane (`claude`, `agy`); `None`
    pub agent: Option<String>,
    /// What it is doing.
    pub status: AgentStatus,
    /// The host's rule that decided the status (`permission_prompt`);
    pub rule: Option<String>,
    /// The rule saw a dialog on screen (Herdr's `visible_blocker`).
    pub blocker_visible: bool,
    /// The native session the agent reported to the host, when it did.
    pub session: Option<String>,
    /// The host's count of the agent's status changes: the same number is
    pub seq: u64,
    /// The version of the detection rules the host read the screen with.
    pub manifest: Option<String>,
}

/// Named interactive terminals.
pub trait TerminalHost: Send + Sync {
    /// Start a detached terminal that runs the launch.
    fn start(&self, launch: &Launch) -> Result<(), TerminalError>;

    /// Hold `text` for the terminal's next [`Self::submit_staged`]. Nothing
    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError>;

    /// Type what [`Self::stage_text`] held, literally, then press Enter. A
    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError>;

    /// Type `text` literally, then press Enter: [`Self::stage_text`], then
    fn submit_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.stage_text(terminal, workspace, text)?;
        self.submit_staged(terminal, workspace)
    }

    /// Press keys one at a time, without a paste. `keys` uses tmux key
    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError>;

    /// Whether the terminal still exists.
    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError>;

    /// Whether the terminal server that holds the terminals is there. A
    fn server_alive(&self) -> bool {
        !matches!(self.server(), ServerSeen::Gone)
    }

    /// The terminal server that answers now, and which one it is: a server
    fn server(&self) -> ServerSeen {
        ServerSeen::Answers(None)
    }

    /// Whether the terminal hosts the runner this host started in it
    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Runner, TerminalError> {
        Ok(if self.is_alive(terminal, workspace)? {
            Runner::Running
        } else {
            Runner::Gone
        })
    }

    /// [`Self::runner`] for a whole fleet in one call, in the order given: a
    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, Runner)>, TerminalError> {
        let mut states = Vec::with_capacity(terminals.len());
        for (terminal, workspace) in terminals {
            states.push((terminal.clone(), self.runner(terminal, workspace)?));
        }
        Ok(states)
    }

    /// Last `lines` lines of the terminal screen, newest last.
    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError>;

    /// Structured [`TuiSnapshot`] of the terminal screen when the host
    fn capture_snapshot(
        &self,
        _terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Option<TuiSnapshot>, TerminalError> {
        Ok(None)
    }

    /// Sends a non-empty [`KeyChordSequence`] in a single batch without inter-key
    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        if let Some(want) = expected_guard {
            let snapshot = self.capture_snapshot(terminal, workspace)?;
            want.verify(&terminal.to_string(), snapshot.as_ref())?;
        }
        let legacy: Vec<String> = keys
            .as_slice()
            .iter()
            .map(KeyChord::to_legacy_tmux_name)
            .collect();
        let refs: Vec<&str> = legacy.iter().map(String::as_str).collect();
        self.send_keys(terminal, workspace, &refs)?;
        Ok(())
    }

    /// The bytes of the file at `path`, as the terminal's process sees it,
    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError>;

    /// Total byte length of the regular file at `path`, or `None` when absent.
    fn file_length(
        &self,
        workspace: &WorkspaceId,
        path: &str,
    ) -> Result<Option<u64>, TerminalError> {
        let mut length = 0_u64;
        loop {
            match self.read_from(workspace, path, length)? {
                None => return Ok((length > 0).then_some(length)),
                Some(bytes) if bytes.is_empty() => return Ok(Some(length)),
                Some(bytes) => {
                    length = length.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                }
            }
        }
    }

    /// The names of the subdirectories of `dir`, as the terminal's process
    fn list_dirs(
        &self,
        _workspace: &WorkspaceId,
        _dir: &str,
    ) -> Result<Vec<String>, TerminalError> {
        Ok(Vec::new())
    }

    /// List plain subdirectories under `dir` newest-first, capped at `limit`
    fn list_dirs_up_to(
        &self,
        workspace: &WorkspaceId,
        dir: &str,
        limit: usize,
    ) -> Result<Vec<String>, TerminalError> {
        let mut names = self.list_dirs(workspace, dir)?;
        names.truncate(limit);
        Ok(names)
    }

    /// Create the file at `path`, as the terminal's process sees it, with
    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError>;

    /// Replace the regular file at `path`, as the terminal's process sees
    fn replace_grown(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        _bytes: &[u8],
        _current: &[u8],
    ) -> Result<bool, TerminalError> {
        Err(TerminalError(format!(
            "this terminal host cannot replace {path}"
        )))
    }

    /// Kill the terminal and its process, and return only once the runner
    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError>;

    /// Whether [`Self::terminate`] waits for processes to exit (a real
    fn terminate_waits(&self) -> bool {
        false
    }

    /// What the host's own agent detection says the terminal's agent is
    fn agent(
        &self,
        _terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Option<AgentReading>, TerminalError> {
        Ok(None)
    }

    /// The terminals whose agent changed since the last call, as the host
    fn agent_changes(&self) -> Vec<TerminalName> {
        Vec::new()
    }
}

/// Why a watch could not be set: the platform has none, the filesystem does
#[derive(Debug, Error)]
#[error("watch: {0}")]
pub struct WatchError(pub String);

/// A change watch on files a running engine writes (its transcript and the
pub trait FileWatch: Send + Sync + std::fmt::Debug {
    /// Watch `path` for `key`: a change to it (a write, a creation, a
    fn watch(&self, key: &str, path: &str) -> Result<(), WatchError>;

    /// Watch nothing more for `key`, and forget every change it reported
    fn unwatch(&self, key: &str);

    /// The keys whose paths changed since the last call, each at most once.
    fn drain(&self) -> Vec<String>;

    /// Wait until this watch may have changes. `Ok(None)` means the adapter
    fn wait(&self, _timeout: Duration) -> Result<Option<bool>, WatchError> {
        Ok(None)
    }
}

/// One engine launch a filesystem view is asked to wrap ([`EngineView`]).
#[derive(Debug, Clone, Copy)]
pub struct ViewedLaunch<'a> {
    /// The engine's driver id (`agy`).
    pub engine: &'a str,
    /// The workspace the engine runs in, bound writable.
    pub workspace: &'a str,
    /// The engine's own home (its transcripts), bound writable. The
    pub engine_home: &'a str,
    /// The agent/worker id, used to derive per-worker isolated storage paths
    pub worker_id: Option<&'a str>,
    /// Host path of `SPAWN_EXIT_FILE`, rewritten inside the view when
    pub exit_file: Option<&'a str>,
}

/// The filesystem view an engine with no deny rules of its own
pub trait EngineView: Send + Sync + std::fmt::Debug {
    /// Its mechanism's name (`bwrap`).
    fn name(&self) -> &'static str;

    /// The canonical workspace path inside the view when the host workspace
    fn canonical_workspace(&self) -> Option<&std::path::Path> {
        None
    }

    /// The words that run a program inside the view for `launch`: the
    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String>;
}

/// Transcript archive failure.
#[derive(Debug, Error)]
#[error("transcript archive: {0}")]
pub struct ArchiveError(pub String);

/// Durable copies of engines' native transcripts, beside the workspace
pub trait TranscriptArchive: Send + Sync {
    /// The length of each copy of the transcript of `native`, oldest first;
    fn copies(&self, agent: &AgentId, native: &str) -> Result<Vec<u64>, ArchiveError>;

    /// At most `limit` bytes of copy `copy` from byte `offset`.
    fn read(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, ArchiveError>;

    /// Append `bytes` to copy `copy`, which must hold exactly `at` bytes (a
    fn append(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        at: u64,
        bytes: &[u8],
    ) -> Result<(), ArchiveError>;

    /// Record where the archive stands with one native session
    fn put_progress(
        &self,
        progress: &crate::transcripts::ArchiveProgress,
        durable: bool,
    ) -> Result<(), ArchiveError>;

    /// Every native session's latest [`Self::put_progress`]. One that
    fn progress(&self) -> Result<Vec<crate::transcripts::ArchiveProgress>, ArchiveError>;

    /// Copy `copy`'s record ([`crate::transcripts::CopySource`], objective
    fn source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
    ) -> Result<Option<crate::transcripts::CopySource>, ArchiveError>;

    /// Replace copy `copy`'s record whole, durably: after each append, so a
    fn put_source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        source: &crate::transcripts::CopySource,
    ) -> Result<(), ArchiveError>;
}

/// The credential mask the transcript archive copies through (objective
pub trait ArchiveMask: Send + Sync {
    /// The mask for this pass, or why it cannot be had (paths only, never
    fn mask(&self) -> Result<std::sync::Arc<crate::mask::Mask>, String>;

    /// Whether `mask`, given by [`Self::mask`], is still the one its
    fn current(&self, mask: &std::sync::Arc<crate::mask::Mask>) -> bool;
}

/// What the host does in a workspace before the Bridge launches an engine
pub trait StartWorkspaceHook: Send + Sync {
    /// Prepare `workspace`, the directory `claimed` mounted, for its
    fn before_launch(&self, claimed: &Claimed, workspace: &std::path::Path) -> Result<(), String>;

    /// Prepare `workspace`, the running execution's, for the input
    fn before_input(&self, _claimed: &Claimed, _workspace: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
}

/// Host resource-envelope admission gate checked before mounting/starting an execution.
pub trait ExecutionAdmission: Send + Sync {
    /// Return `Ok(Some(retry))` to hold `claimed` until room is available, or `Ok(None)` to admit.
    fn check(&self, claimed: &Claimed) -> Result<Option<std::time::Duration>, StoreError>;
}
