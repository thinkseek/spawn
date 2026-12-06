//! In-memory implementations of every port.
//!
//! These backends follow the same rules as the PostgreSQL adapters: a
//! repeated source key is stored once, session sequences are dense and
//! monotonic, and one session never holds two live leases. The shared
//! conformance suite in [`crate::contract`] runs against both.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::command::{Claimed, Outcome, Submission};
use crate::event::{
    Appended, EventKind, EventRecord, Fork, GlobalPosition, NewEvent, SessionSeq, Source,
};
use crate::id::{
    AgentId, BranchName, CommandId, CommitId, ExecutionId, IdempotencyKey, Principal, SessionId,
    TerminalName, WorkspaceId,
};
use crate::port::{
    ArchiveError, BaseMerge, Branch, BridgeShard, CommandOwnership, CommandQueue, Commit, EventLog,
    FileWatch, ForkFrom, Hold, Launch, READ_LIMIT, Runner, ServerSeen, ShardCoverage, StoreError,
    TerminalError, TerminalHost, TranscriptArchive, WatchError, WorkspaceError, WorkspaceStore,
};
use crate::port::{KeyGuard, KeySendError};
use crate::time::{Clock, Timestamp};
use crate::tui::{KeyChord, KeyChordSequence, KeyCode, TuiSnapshot};

/// A command inside the queue.
#[derive(Debug, Clone)]
struct CommandRow {
    id: CommandId,
    principal: Principal,
    key: IdempotencyKey,
    submission: Submission,
    created_at_ms: i64,
    finished: bool,
    lease: Option<Lease>,
}

/// One worker holding one command.
#[derive(Debug, Clone)]
struct Lease {
    worker: String,
    attempt: u32,
    expires: Timestamp,
}

/// A mounted workspace and its uncommitted state.
#[derive(Debug, Clone)]
struct MountState {
    dirty: bool,
    branch: BranchName,
}

/// All in-memory state behind one lock.
#[derive(Debug, Default)]
struct State {
    events: Vec<EventRecord>,
    sequences: HashMap<SessionId, u64>,
    next_position: u64,
    commands: Vec<CommandRow>,
    next_command: u64,
    /// Branch heads.
    heads: HashMap<BranchName, CommitId>,
    /// Every commit the store issued.
    known: HashSet<CommitId>,
    /// Every commit each branch contains (the head and its ancestors), so a
    /// merge the branch already holds is current, like `merge-base
    /// --is-ancestor main head`.
    history: HashMap<BranchName, HashSet<CommitId>>,
    mounts: HashMap<WorkspaceId, MountState>,
    /// Mounts issued so far: each mount's id is new, never one a mounted
    /// or an unmounted workspace had.
    mounts_issued: u64,
    commits: u64,
    /// What `merge_base` answers.
    base_merge: BaseMerge,
    /// Workspace calls in order, for tests of the call order.
    workspace_calls: Vec<String>,
    /// Commits fail while set.
    commit_fails: bool,
    /// What every commit fails saying, while set
    /// ([`MemoryStore::fail_commits_saying`]).
    commit_failure: Option<WorkspaceError>,
    /// How many of the next `submit_staged` calls fail (the keys broke
    /// midway), after their text may have reached the engine; the staged
    /// text stays for a retry.
    submit_failures: u32,
    /// Commits and merges answer `WorkspaceStale` while set.
    stale: bool,
    /// The next append of an `artifact.committed` event fails.
    branch_record_fails: bool,
    /// How many of the next `archive.failed` or `archive.resumed` appends
    /// are stored, then answered with an error.
    archive_answers_lost: u32,
    /// Sessions whose `artifact.committed` and `merge.conflicted` appends
    /// all fail, as a record the log can never take would.
    branch_records_refused: HashSet<SessionId>,
    terminals: HashSet<TerminalName>,
    /// What [`TerminalHost::server`] answers; unset, a host that cannot
    /// tell ([`MemoryStore::set_terminal_server`]).
    terminal_server: Option<ServerSeen>,
    /// Terminals that are there but host no runner ([`MemoryStore::untrack`]),
    /// with what the host saw.
    untracked: HashMap<TerminalName, String>,
    /// Every terminal start, in order.
    launches: Vec<Launch>,
    panes: HashMap<TerminalName, String>,
    /// Optional structured [`TuiSnapshot`] per terminal (cleared when [`MemoryStore::set_pane`] runs).
    snapshots: HashMap<TerminalName, TuiSnapshot>,
    /// Key chord batches sent via [`TerminalHost::send_key_chords`], in order.
    key_chord_batches: Vec<(TerminalName, KeyChordSequence, Option<KeyGuard>)>,
    /// Text staged for a terminal's next submit.
    staged: HashMap<TerminalName, String>,
    /// For every text submitted to a terminal, in order: whether a
    /// workspace was held ([`WorkspaceStore::hold`]) while it was.
    submitted_held: Vec<bool>,
    files: HashMap<String, Vec<u8>>,
    /// Engines that exit at the next liveness check: the file is written
    /// and the terminal closes then, between the Bridge's two reads.
    exits_on_check: HashMap<TerminalName, (String, Vec<u8>)>,
    /// The transcript archive: per agent and native session, its copies.
    transcripts: HashMap<(AgentId, String), Vec<Vec<u8>>>,
    /// The archive's progress records, per (agent, native session).
    archive_progress: BTreeMap<(AgentId, String), crate::transcripts::ArchiveProgress>,
    /// Each copy's record (objective 175), per (agent, native session, copy).
    archive_sources: BTreeMap<(AgentId, String, usize), crate::transcripts::CopySource>,
    /// Agents whose archive refuses every write, as a directory that is not
    /// one would ([`MemoryStore::hold_archive`]).
    archive_held: HashSet<AgentId>,
    /// Engines that write to their workspace as they die: `terminate`
    /// leaves the workspace dirty ([`MemoryStore::write_as_it_dies`]).
    dies_writing: HashSet<TerminalName>,
    /// How many of the next `terminate` calls of a terminal its runner
    /// outlives ([`MemoryStore::outlive_kills`]).
    outlives: HashMap<TerminalName, u32>,
    /// Workspaces unmounted with uncommitted work in them.
    unmounted_dirty: Vec<WorkspaceId>,
    /// Every `terminate` call, failed or not.
    terminates: usize,
}

impl State {
    /// The session's latest execution when it has no end the Bridge wrote:
    /// a start of another is refused, as `spawn_append_trusted` refuses it.
    fn open_execution(&self, session: &SessionId) -> Option<ExecutionId> {
        let (index, started) =
            self.events
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, record)| {
                    let event = &record.event;
                    let started = event.execution_id.as_ref()?;
                    (event.session_id == *session
                        && matches!(event.kind, EventKind::ExecutionStarted { .. }))
                    .then_some((index, started))
                })?;
        let ended = self.events[index + 1..].iter().any(|record| {
            record.event.session_id == *session
                && record.event.source == Source::Bridge
                && record.event.execution_id.as_ref() == Some(started)
                && matches!(record.event.kind, EventKind::ExecutionEnded { .. })
        });
        (!ended).then(|| started.clone())
    }

    /// Whether `event` repeats a stored `(session, source, key)`.
    fn repeats(&self, event: &NewEvent) -> bool {
        event.source_event_id.as_deref().is_some_and(|key| {
            self.events.iter().any(|record| {
                record.event.session_id == event.session_id
                    && record.event.source == event.source
                    && record.event.source_event_id.as_deref() == Some(key)
            })
        })
    }

    fn insert(&mut self, event: NewEvent, now: Timestamp) -> (EventRecord, bool) {
        if let Some(key) = event.source_event_id.as_deref() {
            let repeated = self.events.iter().find(|record| {
                record.event.session_id == event.session_id
                    && record.event.source == event.source
                    && record.event.source_event_id.as_deref() == Some(key)
            });
            if let Some(record) = repeated {
                return (record.clone(), false);
            }
        }
        self.next_position += 1;
        let position = GlobalPosition(self.next_position);
        let sequence = self.sequences.entry(event.session_id.clone()).or_insert(0);
        *sequence += 1;
        let record = EventRecord {
            position,
            session_seq: SessionSeq(*sequence),
            recorded_at: now,
            event,
        };
        self.events.push(record.clone());
        (record, true)
    }
}

/// Memory backend for every port.
pub struct MemoryStore {
    project: String,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    /// Named workers and shard slots owned by live Bridges over this store.
    owners: Arc<Mutex<MemoryOwners>>,
    /// Workspaces held now ([`WorkspaceStore::hold`]).
    held: Arc<AtomicUsize>,
}

/// A hold of a workspace of a [`MemoryStore`], counted until dropped.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct MemoryOwners {
    workers: HashSet<String>,
    /// Per worker, the engine checks it recorded since it last took its
    /// name ([`CommandQueue::record_engine_check`]), oldest first.
    engine_checks: std::collections::HashMap<String, Vec<Vec<ExecutionId>>>,
    live_shards: std::collections::HashMap<String, (u16, u16)>,
    shard_total: Option<u16>,
}

struct MemoryOwnership {
    owners: Arc<Mutex<MemoryOwners>>,
    worker: String,
}

impl CommandOwnership for MemoryOwnership {}

impl Drop for MemoryOwnership {
    fn drop(&mut self) {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.workers.remove(&self.worker);
        owners.live_shards.remove(&self.worker);
    }
}

impl MemoryStore {
    /// Store for one project.
    pub fn new(project: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            project: project.to_string(),
            clock,
            state: Mutex::new(State::default()),
            owners: Arc::new(Mutex::new(MemoryOwners::default())),
            held: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Make every unfinished command immediately claimable. Test helper for
    /// driving a resumable handler without waiting on its retry delays.
    pub fn expire_leases(&self) {
        let mut state = self.lock();
        for row in &mut state.commands {
            if !row.finished
                && let Some(lease) = row.lease.as_mut()
            {
                lease.expires = crate::time::Timestamp(0);
            }
        }
    }

    /// What the terminal server answers from now on
    /// ([`TerminalHost::server`]). Test helper.
    pub fn set_terminal_server(&self, seen: ServerSeen) {
        self.lock().terminal_server = Some(seen);
    }

    /// Replace the visible pane of a terminal. Test helper.
    pub fn set_pane(&self, terminal: &TerminalName, pane: &str) {
        let mut state = self.lock();
        state.snapshots.remove(terminal);
        state.panes.insert(terminal.clone(), pane.to_string());
    }

    /// Install a structured [`TuiSnapshot`] for a terminal (alongside its plain pane text).
    /// Test helper.
    pub fn set_snapshot(&self, terminal: &TerminalName, snapshot: TuiSnapshot) {
        let mut state = self.lock();
        state.panes.insert(terminal.clone(), snapshot.plain_text());
        state.snapshots.insert(terminal.clone(), snapshot);
    }

    /// Recorded [`TerminalHost::send_key_chords`] batches, in order. Test helper.
    pub fn key_chord_batches(&self) -> Vec<(TerminalName, KeyChordSequence, Option<KeyGuard>)> {
        self.lock().key_chord_batches.clone()
    }

    /// Make the engine of `terminal` exit at the next liveness check:
    /// `path` gets `bytes` and the terminal closes in that same moment.
    /// Test helper for the race between reading the exit file and asking
    /// whether the terminal lives.
    pub fn exit_on_next_check(&self, terminal: &TerminalName, path: &str, bytes: &str) {
        self.lock().exits_on_check.insert(
            terminal.clone(),
            (path.to_string(), bytes.as_bytes().to_vec()),
        );
    }

    /// Make `terminal` one that is there but hosts no runner (its runner
    /// died, and a terminal manager restored the session at a shell prompt
    /// after a restart): `runner` answers [`Runner::Untracked`] with
    /// `evidence`; the terminal stays, with its pane, until terminated.
    /// Starts it when it is not there. Test helper.
    pub fn untrack(&self, terminal: &TerminalName, evidence: &str) {
        let mut state = self.lock();
        state.terminals.insert(terminal.clone());
        state.panes.entry(terminal.clone()).or_default();
        state
            .untracked
            .insert(terminal.clone(), evidence.to_string());
    }

    /// Append to a file the terminal host can read, as an engine would.
    /// Test helper.
    pub fn append_file(&self, path: &str, bytes: &str) {
        self.lock()
            .files
            .entry(path.to_string())
            .or_default()
            .extend_from_slice(bytes.as_bytes());
    }

    /// Replace a file the terminal host can read, as an engine that
    /// rewrites or truncates it would. Test helper.
    pub fn replace_file(&self, path: &str, bytes: &[u8]) {
        self.lock().files.insert(path.to_string(), bytes.to_vec());
    }

    /// Forget every copy's record, as a lost `-sources` directory would
    /// (objective 175): copies made before records were kept.
    pub fn forget_copy_sources(&self) {
        self.lock().archive_sources.clear();
    }

    /// Make the transcript archive of `agent` refuse (`true`) or take
    /// (`false`) every read and write, as an archive directory that is a
    /// plain file, or a full disk, would. Test helper.
    pub fn hold_archive(&self, agent: &AgentId, held: bool) {
        let mut state = self.lock();
        if held {
            state.archive_held.insert(agent.clone());
        } else {
            state.archive_held.remove(agent);
        }
    }

    /// Delete a file the terminal host can read, as Claude Code's cleanup
    /// would. Test helper.
    pub fn remove_file(&self, path: &str) {
        self.lock().files.remove(path);
    }

    /// What `merge_base` answers from now on (a merge moves the branch to
    /// its commit). Test helper.
    pub fn set_base_merge(&self, merge: BaseMerge) {
        self.lock().base_merge = merge;
    }

    /// The workspace calls so far, in order: `ensure_branch <branch>
    /// <from or ->`, `mount <branch>`, `commit`, `merge_base`, `unmount`.
    /// Test helper.
    pub fn workspace_calls(&self) -> Vec<String> {
        self.lock().workspace_calls.clone()
    }

    /// For every text submitted to a terminal so far, in order: whether a
    /// workspace was held while it was. Test helper.
    pub fn submitted_held(&self) -> Vec<bool> {
        self.lock().submitted_held.clone()
    }

    /// Every terminal start so far, in order. Test helper.
    pub fn launches(&self) -> Vec<Launch> {
        self.lock().launches.clone()
    }

    /// The engine checks `worker` recorded since it last took its name,
    /// oldest first. Test helper.
    pub fn engine_checks(&self, worker: &str) -> Vec<Vec<ExecutionId>> {
        self.owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .engine_checks
            .get(worker)
            .cloned()
            .unwrap_or_default()
    }

    /// Make the next text submitted to a terminal fail, as a send whose
    /// keys may have gone before it broke. Test helper.
    pub fn fail_next_submit(&self) {
        self.lock().submit_failures = 1;
    }

    /// Make every commit fail (`true`) or work again. Test helper.
    pub fn fail_commits(&self, fail: bool) {
        self.lock().commit_fails = fail;
    }

    /// Make every commit fail with `error` (`Some`), or work again. Test
    /// helper.
    pub fn fail_commits_saying(&self, error: Option<WorkspaceError>) {
        self.lock().commit_failure = error;
    }

    /// Delete `branch` from the store, as a branch deleted under its
    /// mounted workspace is (objective 205): the next commit of a workspace
    /// on it makes it again from the workspace, on the base. Test helper.
    pub fn lose_branch(&self, branch: &BranchName) {
        self.lock().heads.remove(branch);
    }

    /// Make every commit and merge answer `WorkspaceStale` (`true`), as a
    /// store does that kept the workspace's state off its branch, or work
    /// again. Test helper.
    pub fn make_stale(&self, stale: bool) {
        self.lock().stale = stale;
    }

    /// Make the next append of an `artifact.committed`,
    /// `artifact.branch_recreated` or `merge.conflicted` event fail, as a log
    /// that is down would. Test helper.
    pub fn fail_next_branch_record(&self) {
        self.lock().branch_record_fails = true;
    }

    /// Make the next append of an `archive.failed` or `archive.resumed`
    /// event store the event and then answer with an error, as a log whose
    /// answer was lost on the way back would (objective 179). Test helper.
    pub fn lose_next_archive_answer(&self) {
        self.lock().archive_answers_lost += 1;
    }

    /// Make every append of an `artifact.committed` or `merge.conflicted`
    /// event of `session` fail (`true`) or work again. Test helper.
    pub fn refuse_branch_records_of(&self, session: &SessionId, refuse: bool) {
        let mut state = self.lock();
        if refuse {
            state.branch_records_refused.insert(session.clone());
        } else {
            state.branch_records_refused.remove(session);
        }
    }

    /// Make the engine in `terminal` write to its workspace as it dies, as
    /// a stopped engine does between the hang-up and its exit. Test helper.
    pub fn write_as_it_dies(&self, terminal: &TerminalName) {
        self.lock().dies_writing.insert(terminal.clone());
    }

    /// Make the runner in `terminal` outlive the next `kills` terminates:
    /// each fails, the terminal still there. Test helper.
    pub fn outlive_kills(&self, terminal: &TerminalName, kills: u32) {
        self.lock().outlives.insert(terminal.clone(), kills);
    }

    /// How many times `terminate` was called. Test helper.
    pub fn terminates(&self) -> usize {
        self.lock().terminates
    }

    /// The workspaces unmounted with uncommitted work in them: work lost.
    pub fn unmounted_dirty(&self) -> Vec<WorkspaceId> {
        self.lock().unmounted_dirty.clone()
    }

    /// Mark a workspace as holding uncommitted changes. Test helper.
    pub fn mark_dirty(&self, workspace: &WorkspaceId) {
        if let Some(mount) = self.lock().mounts.get_mut(workspace) {
            mount.dirty = true;
        }
    }
}

impl EventLog for MemoryStore {
    fn append(&self, mut event: NewEvent) -> Result<Appended, StoreError> {
        crate::redact::redact_event(&mut event.kind);
        let now = self.clock.now();
        let mut state = self.lock();
        let branch_record = matches!(
            event.kind,
            EventKind::ArtifactCommitted { .. }
                | EventKind::ArtifactBranchRecreated { .. }
                | EventKind::MergeConflicted { .. }
        );
        if state.branch_record_fails && branch_record {
            state.branch_record_fails = false;
            return Err(StoreError::Backend("the log is down".to_string()));
        }
        if branch_record && state.branch_records_refused.contains(&event.session_id) {
            return Err(StoreError::Backend(
                "the log refuses this record".to_string(),
            ));
        }
        if matches!(event.kind, EventKind::ExecutionStarted { .. })
            && !state.repeats(&event)
            && let Some(open) = state.open_execution(&event.session_id)
        {
            return Err(StoreError::Rejected(format!(
                "session {} already runs execution {open}",
                event.session_id
            )));
        }
        let archive_record = matches!(
            event.kind,
            EventKind::ArchiveFailed { .. } | EventKind::ArchiveResumed { .. }
        );
        let (record, inserted) = state.insert(event, now);
        if archive_record && state.archive_answers_lost > 0 {
            state.archive_answers_lost -= 1;
            return Err(StoreError::Backend("the answer was lost".to_string()));
        }
        Ok(Appended { record, inserted })
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        Ok(self
            .lock()
            .events
            .iter()
            .filter(|record| record.position > after)
            .take(limit)
            .cloned()
            .collect())
    }
}

impl CommandQueue for MemoryStore {
    fn recover_worker(
        &self,
        worker: &str,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        self.recover_worker_for_shard(worker, BridgeShard::All)
    }

    fn recover_worker_for_shard(
        &self,
        worker: &str,
        shard: BridgeShard,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        let (index, total) = shard.index_and_total();
        let ownership = {
            let mut owners = self
                .owners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owners.workers.contains(worker) {
                return Err(StoreError::Rejected(format!(
                    "Bridge worker {worker} is still owned by a live process"
                )));
            }
            if let Some(active_total) = owners.shard_total
                && active_total != total
            {
                if owners.live_shards.is_empty() {
                    owners.shard_total = Some(total);
                } else {
                    return Err(StoreError::Rejected(format!(
                        "Bridge shard total {total} conflicts with active shard topology {active_total}"
                    )));
                }
            } else {
                owners.shard_total = Some(total);
            }
            if total > 1
                && owners
                    .live_shards
                    .values()
                    .any(|&(live_index, live_total)| live_total == total && live_index == index)
            {
                return Err(StoreError::Rejected(format!(
                    "Bridge shard {index}/{total} is already owned by a live worker"
                )));
            }
            owners.workers.insert(worker.to_string());
            owners
                .live_shards
                .insert(worker.to_string(), (index, total));
            // Taking the name clears its engine checks.
            owners.engine_checks.insert(worker.to_string(), Vec::new());
            MemoryOwnership {
                owners: self.owners.clone(),
                worker: worker.to_string(),
            }
        };
        let mut state = self.lock();
        let now = self.clock.now();
        let mut recovered = 0;
        for row in &mut state.commands {
            if !row.finished
                && let Some(lease) = row.lease.as_mut()
                && lease.worker == worker
                && lease.expires > now
            {
                lease.expires = now;
                recovered += 1;
            }
        }
        Ok((Box::new(ownership), recovered))
    }

    fn record_engine_check(&self, worker: &str, running: &[ExecutionId]) -> Result<(), StoreError> {
        self.owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .engine_checks
            .entry(worker.to_string())
            .or_default()
            .push(running.to_vec());
        Ok(())
    }

    fn shard_coverage(&self) -> Result<Option<ShardCoverage>, StoreError> {
        let owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(total) = owners.shard_total else {
            return Ok(None);
        };
        let present_set: std::collections::BTreeSet<u16> = owners
            .live_shards
            .values()
            .filter_map(|&(index, shard_total)| (shard_total == total).then_some(index))
            .collect();
        let present: Vec<u16> = present_set.iter().copied().collect();
        let missing: Vec<u16> = (0..total)
            .filter(|idx| !present_set.contains(idx))
            .collect();
        Ok(Some(ShardCoverage {
            total,
            present,
            missing,
        }))
    }

    fn submit(
        &self,
        principal: &Principal,
        submission: &Submission,
    ) -> Result<CommandId, StoreError> {
        let mut state = self.lock();
        if let Some(row) = state
            .commands
            .iter()
            .find(|row| &row.principal == principal && row.key == submission.idempotency_key)
        {
            return Ok(row.id);
        }
        state.next_command += 1;
        let id = CommandId(state.next_command);
        let now = self.clock.now();
        state.commands.push(CommandRow {
            id,
            principal: principal.clone(),
            key: submission.idempotency_key.clone(),
            submission: submission.clone(),
            created_at_ms: now.0,
            finished: false,
            lease: None,
        });
        let event = NewEvent {
            agent_id: submission.agent_id.clone(),
            session_id: submission.session_id.clone(),
            execution_id: None,
            source: Source::Gateway,
            source_event_id: Some(format!("{id}:accepted")),
            kind: EventKind::CommandAccepted { command_id: id },
        };
        state.insert(event, now);
        Ok(id)
    }

    fn claim(&self, worker: &str, ttl: Duration) -> Result<Option<Claimed>, StoreError> {
        self.claim_for_shard(worker, ttl, BridgeShard::All)
    }

    fn claim_for_shard(
        &self,
        worker: &str,
        ttl: Duration,
        shard: BridgeShard,
    ) -> Result<Option<Claimed>, StoreError> {
        let (_, total) = shard.index_and_total();
        {
            let mut owners = self
                .owners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match owners.shard_total {
                Some(active_total) if active_total != total => {
                    return Err(StoreError::Rejected(format!(
                        "Bridge claim shard total {total} conflicts with active shard topology {active_total}"
                    )));
                }
                None => {
                    owners.shard_total = Some(total);
                }
                Some(_) => {}
            }
        }
        let mut state = self.lock();
        let now = self.clock.now();
        let candidate = {
            let commands = &state.commands;
            // An input that waits for its turn holds nothing behind it.
            let waiting = |id: CommandId| {
                state.events.iter().any(|record| {
                    record.event.source == Source::Bridge
                        && matches!(
                            record.event.kind,
                            EventKind::CommandStepped {
                                command_id,
                                step: crate::event::CommandStep::Waiting,
                                ..
                            } if command_id == id
                        )
                })
            };
            commands
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.finished)
                .filter(|(_, row)| shard.owns_session(&row.submission.session_id))
                .filter(|(index, row)| {
                    !commands[..*index].iter().any(|older| {
                        older.submission.session_id == row.submission.session_id
                            && !older.finished
                            && !waiting(older.id)
                    })
                })
                .filter(|(_, row)| row.lease.as_ref().is_none_or(|lease| lease.expires <= now))
                .map(|(index, _)| index)
                .min()
        };
        let Some(index) = candidate else {
            return Ok(None);
        };
        let attempt = state.commands[index]
            .lease
            .as_ref()
            .map_or(1, |lease| lease.attempt + 1);
        let submission = state.commands[index].submission.clone();
        let principal = state.commands[index].principal.as_str().to_string();
        let id = state.commands[index].id;
        let created_at_ms = state.commands[index].created_at_ms;
        state.commands[index].lease = Some(Lease {
            worker: worker.to_string(),
            attempt,
            expires: now.plus(ttl),
        });
        let action = serde_json::to_value(&submission.action)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        Ok(Some(Claimed {
            command_id: id,
            attempt,
            agent_id: submission.agent_id,
            session_id: submission.session_id,
            principal,
            created_at_ms,
            action,
        }))
    }

    fn release(&self, claimed: &Claimed, retry_in: Duration) -> Result<(), StoreError> {
        let mut state = self.lock();
        let now = self.clock.now();
        if let Some(lease) = state
            .commands
            .iter_mut()
            .find(|row| row.id == claimed.command_id && !row.finished)
            .and_then(|row| row.lease.as_mut())
            .filter(|lease| lease.attempt == claimed.attempt)
        {
            lease.expires = now.plus(retry_in);
        }
        Ok(())
    }

    fn renew_lease(&self, claimed: &Claimed, ttl: Duration) -> Result<(), StoreError> {
        let mut state = self.lock();
        let now = self.clock.now();
        let Some(lease) = state
            .commands
            .iter_mut()
            .find(|row| row.id == claimed.command_id && !row.finished)
            .and_then(|row| row.lease.as_mut())
        else {
            return Err(StoreError::LeaseLost {
                command: claimed.command_id,
                attempt: claimed.attempt,
            });
        };
        if lease.attempt != claimed.attempt {
            return Err(StoreError::LeaseLost {
                command: claimed.command_id,
                attempt: claimed.attempt,
            });
        }
        lease.expires = now.plus(ttl);
        Ok(())
    }

    fn finish(&self, claimed: &Claimed, outcome: &Outcome) -> Result<(), StoreError> {
        let mut state = self.lock();
        let (succeeded, error) = match outcome {
            Outcome::Succeeded => (true, None),
            Outcome::Failed(reason) => (false, Some(crate::redact::redact(reason))),
            Outcome::Cancelled(reason) => (
                false,
                Some(format!("cancelled: {}", crate::redact::redact(reason))),
            ),
        };
        let (agent_id, session_id) = {
            let row = state
                .commands
                .iter_mut()
                .find(|row| row.id == claimed.command_id)
                .ok_or_else(|| {
                    StoreError::Backend(format!("unknown command {}", claimed.command_id))
                })?;
            if row.finished {
                return Ok(());
            }
            let attempt = row.lease.as_ref().map_or(0, |lease| lease.attempt);
            if attempt != claimed.attempt {
                return Err(StoreError::LeaseLost {
                    command: claimed.command_id,
                    attempt: claimed.attempt,
                });
            }
            row.finished = true;
            (
                row.submission.agent_id.clone(),
                row.submission.session_id.clone(),
            )
        };
        let event = NewEvent {
            agent_id,
            session_id,
            execution_id: None,
            source: Source::Gateway,
            source_event_id: Some(format!("{}:finished", claimed.command_id)),
            kind: EventKind::CommandFinished {
                command_id: claimed.command_id,
                succeeded,
                error,
            },
        };
        let now = self.clock.now();
        state.insert(event, now);
        Ok(())
    }
}

impl WorkspaceStore for MemoryStore {
    fn project(&self) -> &str {
        &self.project
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        let mut state = self.lock();
        state
            .workspace_calls
            .push(format!("ensure_branch {branch} {}", from.unwrap_or("-")));
        if state.heads.contains_key(branch) {
            return Ok(Branch::Existing);
        }
        let (commit, mut history) = match from.map(ForkFrom::parse).transpose()? {
            None => (base_commit(), HashSet::new()),
            Some(ForkFrom::Agent(agent)) => {
                let fork = BranchName::for_agent(&agent);
                let head =
                    state
                        .heads
                        .get(&fork)
                        .cloned()
                        .ok_or_else(|| WorkspaceError::Refused {
                            code: "NoSuchFrom".to_string(),
                            message: format!("{agent} has no branch"),
                        })?;
                (head, state.history.get(&fork).cloned().unwrap_or_default())
            }
            Some(ForkFrom::Commit(commit)) => {
                if commit != base_commit() && !state.known.contains(&commit) {
                    return Err(WorkspaceError::Refused {
                        code: "NoSuchFrom".to_string(),
                        message: format!("no commit {commit}"),
                    });
                }
                (commit, HashSet::new())
            }
        };
        history.insert(commit.clone());
        state.history.insert(branch.clone(), history);
        state.heads.insert(branch.clone(), commit.clone());
        Ok(Branch::Created(Fork {
            from: from.unwrap_or("main").to_string(),
            commit,
        }))
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        let mut state = self.lock();
        state.workspace_calls.push(format!("mount {branch}"));
        if !state.heads.contains_key(branch) {
            return Err(WorkspaceError::Refused {
                code: "NoSuchBranch".to_string(),
                message: branch.to_string(),
            });
        }
        state.mounts_issued += 1;
        let number = state.mounts_issued;
        let workspace = WorkspaceId::new(format!("{number}:/workspaces/{number}"))
            .map_err(|error| WorkspaceError::Unavailable(error.to_string()))?;
        state.mounts.insert(
            workspace.clone(),
            MountState {
                dirty: false,
                branch: branch.clone(),
            },
        );
        Ok(workspace)
    }

    fn commit(&self, workspace: &WorkspaceId, _message: &str) -> Result<Commit, WorkspaceError> {
        let mut state = self.lock();
        state.workspace_calls.push("commit".to_string());
        if state.commit_fails {
            return Err(WorkspaceError::Unavailable("commit fails".to_string()));
        }
        if let Some(error) = state.commit_failure.clone() {
            return Err(error);
        }
        if state.stale {
            return Err(stale_refusal());
        }
        let Some(mount) = state.mounts.get(workspace) else {
            return Err(WorkspaceError::Refused {
                code: "NoSuchWorkspace".to_string(),
                message: workspace.to_string(),
            });
        };
        let (branch, dirty) = (mount.branch.clone(), mount.dirty);
        // A branch gone from the store is made again from the workspace, on
        // the base, whether or not the workspace changed.
        let lost = !state.heads.contains_key(&branch);
        if !dirty && !lost {
            return Ok(Commit::Unchanged);
        }
        if let Some(mount) = state.mounts.get_mut(workspace) {
            mount.dirty = false;
        }
        state.commits += 1;
        let commit = CommitId::new(format!("{:040x}", state.commits))
            .map_err(|error| WorkspaceError::Unavailable(error.to_string()))?;
        state.known.insert(commit.clone());
        state
            .history
            .entry(branch.clone())
            .or_default()
            .insert(commit.clone());
        state.heads.insert(branch, commit.clone());
        if lost {
            return Ok(Commit::Recreated {
                commit,
                parent: Some(base_commit()),
            });
        }
        Ok(Commit::Created(commit))
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        let mut state = self.lock();
        state.workspace_calls.push("unmount".to_string());
        if state
            .mounts
            .remove(workspace)
            .is_some_and(|mount| mount.dirty)
        {
            state.unmounted_dirty.push(workspace.clone());
        }
        Ok(())
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.lock().mounts.contains_key(workspace)
    }

    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        let mut state = self.lock();
        state.workspace_calls.push("merge_base".to_string());
        if state.stale {
            return Err(stale_refusal());
        }
        let Some(branch) = state
            .mounts
            .get(workspace)
            .map(|mount| mount.branch.clone())
        else {
            return Err(WorkspaceError::Refused {
                code: "NoSuchWorkspace".to_string(),
                message: workspace.to_string(),
            });
        };
        let merge = state.base_merge.clone();
        if let BaseMerge::Merged { commit, .. } = &merge {
            // A merge the branch already holds is current: asked again, it
            // never moves a branch that went on back to the merge.
            let history = state.history.entry(branch.clone()).or_default();
            if !history.insert(commit.clone()) {
                return Ok(BaseMerge::Current);
            }
            state.known.insert(commit.clone());
            state.heads.insert(branch, commit.clone());
        }
        Ok(merge)
    }

    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        let mut state = self.lock();
        state.workspace_calls.push(format!("merge_main {branch}"));
        if !state.heads.contains_key(branch) {
            return Err(WorkspaceError::Refused {
                code: "NoSuchBranch".to_string(),
                message: branch.to_string(),
            });
        }
        match state.base_merge.clone() {
            BaseMerge::Current => Ok(BaseMerge::Current),
            BaseMerge::Merged { commit, files } => {
                // A merge the branch already holds is current.
                let history = state.history.entry(branch.clone()).or_default();
                if !history.insert(commit.clone()) {
                    return Ok(BaseMerge::Current);
                }
                state.known.insert(commit.clone());
                state.heads.insert(branch.clone(), commit.clone());
                Ok(BaseMerge::Merged { commit, files })
            }
            // A conflict leaves the branch as it is.
            BaseMerge::Conflicted { files, .. } => Ok(BaseMerge::Conflicted {
                files,
                marked: false,
            }),
        }
    }

    /// The memory store leaves no file out of a checkpoint.
    fn notices(&self, _workspace: &WorkspaceId) -> Vec<String> {
        Vec::new()
    }

    fn notices_told(&self, _workspace: &WorkspaceId, _notices: &[String]) {}

    fn hold(&self, _workspace: &WorkspaceId) -> Option<Hold> {
        self.held.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Held(Arc::clone(&self.held))))
    }

    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        Ok(self.lock().heads.get(branch).cloned())
    }
}

/// The base commit of every memory branch.
fn base_commit() -> CommitId {
    CommitId::new("b".repeat(40)).unwrap_or_else(|_| unreachable!("a valid label"))
}

impl TerminalHost for MemoryStore {
    fn server(&self) -> ServerSeen {
        self.lock()
            .terminal_server
            .unwrap_or(ServerSeen::Answers(None))
    }

    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        let mut state = self.lock();
        if state.terminals.contains(&launch.terminal) {
            return Err(TerminalError(format!(
                "terminal {} already exists",
                launch.terminal
            )));
        }
        state.terminals.insert(launch.terminal.clone());
        state.launches.push(launch.clone());
        state.panes.entry(launch.terminal.clone()).or_default();
        Ok(())
    }

    fn stage_text(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        // Like a tmux buffer: held by the server, whatever the pane.
        self.lock()
            .staged
            .insert(terminal.clone(), text.to_string());
        Ok(())
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        let mut state = self.lock();
        if !state.terminals.contains(terminal) {
            return Err(TerminalError(format!("terminal {terminal} is gone")));
        }
        if state.submit_failures > 0 {
            state.submit_failures -= 1;
            return Err(TerminalError("send-keys broke midway".to_string()));
        }
        let Some(text) = state.staged.remove(terminal) else {
            return Err(TerminalError(format!("nothing staged for {terminal}")));
        };
        let held = self.held.load(Ordering::SeqCst) > 0;
        state.submitted_held.push(held);
        let pane = state.panes.entry(terminal.clone()).or_default();
        pane.push_str(&text);
        pane.push('\n');
        Ok(())
    }

    fn send_keys(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        let mut state = self.lock();
        if !state.terminals.contains(terminal) {
            return Err(TerminalError(format!("terminal {terminal} is gone")));
        }
        let pane = state.panes.entry(terminal.clone()).or_default();
        for key in keys {
            pane.push_str(if *key == "Enter" { "\n" } else { key });
        }
        Ok(())
    }

    fn is_alive(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        let mut state = self.lock();
        if let Some((path, bytes)) = state.exits_on_check.remove(terminal) {
            state.files.insert(path, bytes);
            state.terminals.remove(terminal);
            state.snapshots.remove(terminal);
        }
        Ok(state.terminals.contains(terminal))
    }

    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Runner, TerminalError> {
        if !self.is_alive(terminal, workspace)? {
            return Ok(Runner::Gone);
        }
        Ok(self
            .lock()
            .untracked
            .get(terminal)
            .map_or(Runner::Running, |evidence| {
                Runner::Untracked(evidence.clone())
            }))
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        let state = self.lock();
        if !state.terminals.contains(terminal) {
            return Err(TerminalError(format!("terminal {terminal} is gone")));
        }
        let pane = state.panes.get(terminal).map_or("", String::as_str);
        let all: Vec<&str> = pane.lines().collect();
        let start = all.len().saturating_sub(lines);
        Ok(all[start..].join("\n"))
    }

    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Option<TuiSnapshot>, TerminalError> {
        let state = self.lock();
        if !state.terminals.contains(terminal) {
            return Err(TerminalError(format!("terminal {terminal} is gone")));
        }
        Ok(state.snapshots.get(terminal).cloned())
    }

    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        let mut state = self.lock();
        if !state.terminals.contains(terminal) {
            return Err(TerminalError(format!("terminal {terminal} is gone")).into());
        }
        if let Some(want) = expected_guard {
            want.verify(&terminal.to_string(), state.snapshots.get(terminal))?;
        }
        let pane = state.panes.entry(terminal.clone()).or_default();
        for chord in keys.as_slice() {
            if *chord == KeyChord::plain(KeyCode::Enter) {
                pane.push('\n');
            } else {
                pane.push_str(&chord.to_legacy_tmux_name());
            }
        }
        state
            .key_chord_batches
            .push((terminal.clone(), keys.clone(), expected_guard));
        Ok(())
    }

    fn read_from(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        let state = self.lock();
        Ok(state.files.get(path).map(|bytes| {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            bytes[start..bytes.len().min(start.saturating_add(READ_LIMIT))].to_vec()
        }))
    }

    fn write_new(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        let mut state = self.lock();
        if state.files.contains_key(path) {
            return Ok(false);
        }
        state.files.insert(path.to_string(), bytes.to_vec());
        Ok(true)
    }

    fn replace_grown(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
        current: &[u8],
    ) -> Result<bool, TerminalError> {
        if bytes.len() < current.len() {
            return Err(TerminalError(format!(
                "replacing {path} would shorten it: {} bytes for {}",
                bytes.len(),
                current.len()
            )));
        }
        let mut state = self.lock();
        match state.files.get_mut(path) {
            Some(held) if held.as_slice() == current => {
                *held = bytes.to_vec();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        let mut state = self.lock();
        state.terminates += 1;
        if let Some(left) = state.outlives.get_mut(terminal).filter(|left| **left > 0) {
            *left -= 1;
            return Err(TerminalError(format!(
                "the runner of {terminal} outlived its kill"
            )));
        }
        if state.terminals.contains(terminal)
            && state.dies_writing.remove(terminal)
            && let Some(mount) = state.mounts.get_mut(workspace)
        {
            mount.dirty = true;
        }
        state.terminals.remove(terminal);
        state.panes.remove(terminal);
        state.snapshots.remove(terminal);
        state.untracked.remove(terminal);
        Ok(())
    }
}

/// What a stale workspace answers ([`crate::port::WORKSPACE_STALE`]).
fn stale_refusal() -> WorkspaceError {
    WorkspaceError::Refused {
        code: crate::port::WORKSPACE_STALE.to_string(),
        message: "kept off the branch".to_string(),
    }
}

impl TranscriptArchive for MemoryStore {
    fn copies(&self, agent: &AgentId, native: &str) -> Result<Vec<u64>, ArchiveError> {
        let state = self.lock();
        if state.archive_held.contains(agent) {
            return Err(ArchiveError(format!("the archive of {agent} is held")));
        }
        Ok(state
            .transcripts
            .get(&(agent.clone(), native.to_string()))
            .map(|copies| {
                copies
                    .iter()
                    .map(|copy| u64::try_from(copy.len()).unwrap_or(u64::MAX))
                    .collect()
            })
            .unwrap_or_default())
    }

    fn read(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, ArchiveError> {
        let state = self.lock();
        let bytes = state
            .transcripts
            .get(&(agent.clone(), native.to_string()))
            .and_then(|copies| copies.get(copy))
            .ok_or_else(|| ArchiveError(format!("no copy {copy} of {native}")))?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        Ok(bytes[start..bytes.len().min(start.saturating_add(limit))].to_vec())
    }

    fn append(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        at: u64,
        bytes: &[u8],
    ) -> Result<(), ArchiveError> {
        let mut state = self.lock();
        if state.archive_held.contains(agent) {
            return Err(ArchiveError(format!("the archive of {agent} is held")));
        }
        let copies = state
            .transcripts
            .entry((agent.clone(), native.to_string()))
            .or_default();
        if copy == copies.len() {
            copies.push(Vec::new());
        }
        let held = copies
            .get_mut(copy)
            .ok_or_else(|| ArchiveError(format!("copy {copy} of {native} is past the next")))?;
        if u64::try_from(held.len()).unwrap_or(u64::MAX) != at {
            return Err(ArchiveError(format!(
                "copy {copy} of {native} holds {} bytes, not {at}",
                held.len()
            )));
        }
        held.extend_from_slice(bytes);
        Ok(())
    }

    fn put_progress(
        &self,
        progress: &crate::transcripts::ArchiveProgress,
        _durable: bool,
    ) -> Result<(), ArchiveError> {
        self.lock().archive_progress.insert(
            (progress.agent.clone(), progress.native.clone()),
            progress.clone(),
        );
        Ok(())
    }

    fn progress(&self) -> Result<Vec<crate::transcripts::ArchiveProgress>, ArchiveError> {
        Ok(self.lock().archive_progress.values().cloned().collect())
    }

    fn source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
    ) -> Result<Option<crate::transcripts::CopySource>, ArchiveError> {
        let state = self.lock();
        if state.archive_held.contains(agent) {
            return Err(ArchiveError(format!("the archive of {agent} is held")));
        }
        Ok(state
            .archive_sources
            .get(&(agent.clone(), native.to_string(), copy))
            .cloned())
    }

    fn put_source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        source: &crate::transcripts::CopySource,
    ) -> Result<(), ArchiveError> {
        let mut state = self.lock();
        if state.archive_held.contains(agent) {
            return Err(ArchiveError(format!("the archive of {agent} is held")));
        }
        let made = state
            .transcripts
            .get(&(agent.clone(), native.to_string()))
            .is_some_and(|copies| copy < copies.len());
        if !made {
            return Err(ArchiveError(format!(
                "no copy {copy} of {native} to record"
            )));
        }
        state
            .archive_sources
            .insert((agent.clone(), native.to_string(), copy), source.clone());
        Ok(())
    }
}

/// What a [`MemoryWatch`] has been told.
#[derive(Debug, Default)]
struct WatchState {
    /// Every `(key, path)` watched.
    watched: Vec<(String, String)>,
    /// Paths whose watch is refused, as a platform with a watch limit or a
    /// filesystem without watches answers.
    refused: HashSet<String>,
    /// Everything is refused when true.
    refuse_all: bool,
    /// Keys with a change no drain took yet.
    pending: HashSet<String>,
}

/// A [`FileWatch`] a test drives by hand: it reports the change of a path
/// when the test says so, and refuses the paths the test names.
///
/// A test that wants today's behaviour (a read on every pass) gives the
/// Bridge no watch at all; one that wants the polling fallback refuses every
/// watch here.
#[derive(Debug, Default)]
pub struct MemoryWatch {
    state: Mutex<WatchState>,
}

impl MemoryWatch {
    /// A watch with nothing watched and nothing refused.
    pub fn new() -> Self {
        Self::default()
    }

    /// A watch that refuses every path, as a platform without watches does.
    pub fn refusing() -> Self {
        let watch = Self::default();
        watch.lock().refuse_all = true;
        watch
    }

    fn lock(&self) -> MutexGuard<'_, WatchState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refuse to watch `path`, as a platform at its watch limit does.
    pub fn refuse(&self, path: &str) {
        self.lock().refused.insert(path.to_string());
    }

    /// Report `path` as changed: every key watching it is due at the next
    /// drain. Test helper.
    pub fn changed(&self, path: &str) {
        let mut state = self.lock();
        let keys: Vec<String> = state
            .watched
            .iter()
            .filter(|(_, watched)| watched == path)
            .map(|(key, _)| key.clone())
            .collect();
        state.pending.extend(keys);
    }

    /// The paths watched under `key`. Test helper.
    pub fn watched(&self, key: &str) -> Vec<String> {
        self.lock()
            .watched
            .iter()
            .filter(|(owner, _)| owner == key)
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// Whether `key` is still watched at all. Test helper.
    pub fn watching(&self, key: &str) -> bool {
        self.lock().watched.iter().any(|(owner, _)| owner == key)
    }
}

impl FileWatch for MemoryWatch {
    fn watch(&self, key: &str, path: &str) -> Result<(), WatchError> {
        let mut state = self.lock();
        if state.refuse_all || state.refused.contains(path) {
            return Err(WatchError(format!("{path}: refused by the test")));
        }
        if !state
            .watched
            .iter()
            .any(|(owner, watched)| owner == key && watched == path)
        {
            state.watched.push((key.to_string(), path.to_string()));
        }
        Ok(())
    }

    fn unwatch(&self, key: &str) {
        let mut state = self.lock();
        state.watched.retain(|(owner, _)| owner != key);
        state.pending.remove(key);
    }

    fn drain(&self) -> Vec<String> {
        let mut state = self.lock();
        let pending = std::mem::take(&mut state.pending);
        pending.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::MemoryStore;
    use crate::id::{BranchName, CommitId};
    use crate::port::{BaseMerge, Commit, WorkspaceStore};
    use crate::time::SystemClock;

    fn store_with(branches: &[&str]) -> MemoryStore {
        let store = MemoryStore::new("shop", Arc::new(SystemClock));
        for branch in branches {
            let branch = BranchName::new(*branch).expect("valid branch");
            store.ensure_branch(&branch, None).expect("branch");
        }
        store
    }

    #[test]
    fn a_remount_never_takes_the_id_of_another_branchs_mount() {
        let store = store_with(&["agent_a", "agent_b", "agent_c"]);
        let branch = |name: &str| BranchName::new(name).expect("valid branch");
        let a = store.mount(&branch("agent_a")).expect("mount a");
        let b = store.mount(&branch("agent_b")).expect("mount b");
        store.unmount(&a).expect("unmount a");
        let c = store.mount(&branch("agent_c")).expect("mount c");
        assert_ne!(c, b, "a new mount has a new id");
        assert_ne!(c, a, "not even the id of an unmounted one");

        // b's work still goes to b's branch, c's to c's.
        store.mark_dirty(&b);
        let Commit::Created(on_b) = store.commit(&b, "b").expect("commit b") else {
            panic!("b is dirty");
        };
        store.mark_dirty(&c);
        let Commit::Created(on_c) = store.commit(&c, "c").expect("commit c") else {
            panic!("c is dirty");
        };
        let heads = &store.lock().heads;
        assert_eq!(heads.get(&branch("agent_b")), Some(&on_b));
        assert_eq!(heads.get(&branch("agent_c")), Some(&on_c));
    }

    #[test]
    fn a_repeated_merge_never_moves_a_branch_back() {
        let store = store_with(&["agent_a"]);
        let branch = BranchName::new("agent_a").expect("valid branch");
        let workspace = store.mount(&branch).expect("mount");
        let merged = CommitId::new("e".repeat(40)).expect("valid commit");
        store.set_base_merge(BaseMerge::Merged {
            commit: merged.clone(),
            files: Vec::new(),
        });
        assert!(matches!(
            store.merge_base(&workspace).expect("merge"),
            BaseMerge::Merged { .. }
        ));
        store.mark_dirty(&workspace);
        let Commit::Created(after) = store.commit(&workspace, "work").expect("commit") else {
            panic!("dirty");
        };
        // The same main again: the branch holds it, so it is current.
        assert_eq!(
            store.merge_base(&workspace).expect("again"),
            BaseMerge::Current
        );
        assert_eq!(store.lock().heads.get(&branch), Some(&after));
    }
}
