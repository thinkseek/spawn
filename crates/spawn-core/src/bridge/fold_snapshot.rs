//! Per-session cold-start fold snapshots (issue `thinkseek/spawn#379` Goal 3,
//! docs/design.md §13 "启动折叠": the fix is "按会话快照").
//!
//! A cold `spawn tick` / `spawn loop` used to fold every session's events
//! from position 0 ([`Bridge::recover_beside`]); the cost grew linearly with
//! the ledger. This module persists, per session, the compacted
//! [`SessionView`] fold together with the greatest event id folded (the
//! watermark) and a format version. On the next cold start the Bridge loads
//! a compatible snapshot, restores the view and folds only the events with
//! `id > last_event_id` on top — the same checkpoint/resume rule as
//! [`crate::control::ReplayState::checkpoint`], at the Bridge session fold.
//!
//! The snapshot is a cache, never truth. Its bytes are one header line,
//! `spawn-session-fold-snapshot <version> <session> <last_event_id>
//! sha256:<hex>`, then the compact JSON of the deterministic
//! [`SessionFoldState`] DTO; `<hex>` is the SHA-256 of that JSON body. A
//! missing row, a bad header, an unknown version, a digest mismatch, an
//! unreadable state or a foreign session makes the Bridge set the snapshot
//! aside and fold the whole session from event 0; the recovery's flush then
//! overwrites the row, healing it.
//!
//! Only the log-fold state is snapshotted. Runtime machinery that has no
//! meaning in a fresh process — the engine driver trait object (re-derived
//! from the session's engine name), the transcript follow's file watch and
//! kill coordination, pass clocks and parse cursors — is rebuilt at the same
//! cold-start defaults a fold from event 0 gives
//! ([`Active::started`](super::active::Active::started)).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::driver::{LineCursor, driver_or_default};
use crate::event::{CheckpointReason, EndCause, GlobalPosition, ModelProfile};
use crate::id::{AgentId, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::node_proto::codec::sha256_hex;
use crate::port::{FoldSnapshotRow, SessionFoldSnapshotStore, StoreError};
use crate::screen::ScreenState;

use super::active::Active;
use super::archive_state::Archiving;
use super::follow::{Binding, CaptureRetry, Follow, Watching};
use super::state::Bridge;
use super::steps_state::{Inputs, Press, Steps, TypingStep};
use super::view::SessionView;

/// The snapshot format version. Bump when the [`SessionFoldState`] encoding
/// changes incompatibly; an older version is refused and the session is
/// re-folded from event 0.
pub const FOLD_SNAPSHOT_VERSION: u32 = 1;

/// The header line's prefix, before the version field.
const HEADER_PREFIX: &str = "spawn-session-fold-snapshot ";

/// Default interval between periodic snapshot flushes in a long-lived loop.
/// The recovery flush and the end of a one-shot `tick` flush dirty sessions
/// immediately; this throttles the resident loop's periodic persistence.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// Why a snapshot envelope was refused. Every refusal means "fold the whole
/// session from event 0 instead".
#[derive(Debug, Clone, PartialEq, Eq)]
enum FoldSnapshotError {
    /// The bytes do not start with the snapshot header line.
    BadHeader,
    /// The header's version is not [`FOLD_SNAPSHOT_VERSION`].
    Version {
        /// The version the blob names.
        found: u32,
        /// The version this build writes and reads.
        expected: u32,
    },
    /// The header names another session than the row it was loaded for.
    WrongSession {
        /// The session the row is keyed by.
        expected: String,
        /// The session the blob names.
        actual: String,
    },
    /// The body does not match the header's digest: damaged bytes.
    DigestMismatch,
    /// The body is not a snapshot state this build can read.
    Body(String),
}

impl std::fmt::Display for FoldSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadHeader => write!(f, "not a spawn-session-fold-snapshot blob"),
            Self::Version { found, expected } => {
                write!(
                    f,
                    "snapshot version {found} is not supported (this build {expected})"
                )
            }
            Self::WrongSession { expected, actual } => {
                write!(f, "snapshot of session {actual:?} loaded for {expected:?}")
            }
            Self::DigestMismatch => {
                write!(f, "snapshot damaged: its body does not match its digest")
            }
            Self::Body(error) => write!(f, "snapshot body refused: {error}"),
        }
    }
}

impl std::error::Error for FoldSnapshotError {}

/// The deterministic, serializable projection of one [`SessionView`]'s
/// log-fold state. Collections are emitted in sorted / key order so equal
/// folds encode to equal bytes (the fingerprint and the digest body).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionFoldState {
    agent_id: AgentId,
    unfinished: Vec<u64>,
    native: Option<String>,
    seen_claude_events: Vec<String>,
    natives: Vec<String>,
    transcript_read: bool,
    model: ModelProfile,
    engine: String,
    model_label: Option<String>,
    active: Option<ActiveFoldState>,
    recorded_head: Option<(String, u64)>,
    latest: Option<(String, u64, bool)>,
    steps: Vec<(u64, StepsFoldState)>,
    last_message: Option<(String, u64)>,
    inputs: InputsFoldState,
    accepted_at: Vec<(u64, u64)>,
    last_effect: Option<u64>,
    last_progress_at_ms: Option<i64>,
}

/// The fold-relevant part of a live [`Active`]; the driver is re-derived
/// from [`SessionFoldState::engine`] on restore and runtime coordination
/// state starts at its cold defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveFoldState {
    execution_id: String,
    workspace: String,
    checkpoint: Option<CheckpointReason>,
    reported_end: Option<(EndCause, Option<i32>, Option<i32>)>,
    unmounting: bool,
    started_at: u64,
    binding: BindingFold,
    screen: Option<(ScreenState, i64)>,
    keyed_seq: Option<u64>,
    end_failures: u32,
    /// The transcript read position the execution started at
    /// (`execution.started.transcript_from`, or 0): exactly the offset a
    /// fold-from-0 cold start gives [`Active`].
    offset: u64,
}

/// [`Binding`] without the JSON-null ambiguity of `Option<Option<String>>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BindingFold {
    /// Not known yet.
    Unbound {},
    /// Known; the native session when bound by the Bridge itself.
    Bound {
        /// The reported native session, when the Bridge bound it.
        native: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StepsFoldState {
    mounted: Option<String>,
    mounts: u32,
    released: bool,
    started: bool,
    typing_at: Option<u64>,
    typed: bool,
    press: PressFold,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PressFold {
    #[default]
    Due,
    Pressing,
    Pressed,
    Aborted,
}

impl From<Press> for PressFold {
    fn from(press: Press) -> Self {
        match press {
            Press::Due => Self::Due,
            Press::Pressing => Self::Pressing,
            Press::Pressed => Self::Pressed,
            Press::Aborted => Self::Aborted,
        }
    }
}

impl From<PressFold> for Press {
    fn from(press: PressFold) -> Self {
        match press {
            PressFold::Due => Press::Due,
            PressFold::Pressing => Press::Pressing,
            PressFold::Pressed => Press::Pressed,
            PressFold::Aborted => Press::Aborted,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct InputsFoldState {
    waiting: Vec<(u64, Option<String>)>,
    ended: Vec<(String, EndCause)>,
    typed: Option<(String, u64, u64)>,
    ready: Option<(String, u64)>,
    turn_end: Option<(String, u64)>,
    command_completed: Vec<(u64, Option<String>)>,
}

impl SessionFoldState {
    /// Project the live view into the deterministic snapshot DTO. The
    /// field-by-field mapping is one cohesive projection of the whole fold
    /// state, so it intentionally exceeds clippy's line threshold.
    #[allow(clippy::too_many_lines)]
    fn from_view(view: &SessionView) -> Self {
        let mut unfinished: Vec<u64> = view.unfinished.iter().map(|command| command.0).collect();
        unfinished.sort_unstable();
        let mut seen_claude_events: Vec<String> = view.seen_claude_events.iter().cloned().collect();
        seen_claude_events.sort();
        let mut natives: Vec<String> = view.natives.iter().cloned().collect();
        natives.sort();
        let mut steps: Vec<(u64, StepsFoldState)> = view
            .steps
            .iter()
            .map(|(command, steps)| {
                (
                    command.0,
                    StepsFoldState {
                        mounted: steps
                            .mounted
                            .as_ref()
                            .map(WorkspaceId::as_str)
                            .map(str::to_owned),
                        mounts: steps.mounts,
                        released: steps.released,
                        started: steps.started,
                        typing_at: steps.typing.typing_at().map(|position| position.0),
                        typed: steps.typing.is_typed(),
                        press: steps.press.into(),
                    },
                )
            })
            .collect();
        steps.sort_by_key(|(command, _)| *command);
        let mut accepted_at: Vec<(u64, u64)> = view
            .accepted_at
            .iter()
            .map(|(command, position)| (command.0, position.0))
            .collect();
        accepted_at.sort_unstable();
        let inputs = &view.inputs;
        let mut waiting: Vec<(u64, Option<String>)> = inputs
            .waiting
            .iter()
            .map(|(command, execution)| {
                (
                    command.0,
                    execution
                        .as_ref()
                        .map(ExecutionId::as_str)
                        .map(str::to_owned),
                )
            })
            .collect();
        waiting.sort_by_key(|(command, _)| *command);
        let mut ended: Vec<(String, EndCause)> = inputs
            .ended
            .iter()
            .map(|(execution, cause)| (execution.as_str().to_owned(), *cause))
            .collect();
        ended.sort_by(|a, b| a.0.cmp(&b.0));
        let mut command_completed: Vec<(u64, Option<String>)> = inputs
            .command_completed
            .iter()
            .map(|(command, execution)| {
                (
                    command.0,
                    execution
                        .as_ref()
                        .map(ExecutionId::as_str)
                        .map(str::to_owned),
                )
            })
            .collect();
        command_completed.sort_by_key(|(command, _)| *command);
        Self {
            agent_id: view.agent_id.clone(),
            unfinished,
            native: view.native.clone(),
            seen_claude_events,
            natives,
            transcript_read: view.transcript_read,
            model: view.model,
            engine: view.engine.clone(),
            model_label: view.model_label.clone(),
            active: view.active.as_ref().map(ActiveFoldState::from_active),
            recorded_head: view
                .recorded_head
                .as_ref()
                .map(|(commit, position)| (commit.as_str().to_owned(), position.0)),
            latest: view.latest.as_ref().map(|(execution, position, ended)| {
                (execution.as_str().to_owned(), position.0, *ended)
            }),
            steps,
            last_message: view
                .last_message
                .as_ref()
                .map(|(execution, position)| (execution.as_str().to_owned(), position.0)),
            inputs: InputsFoldState {
                waiting,
                ended,
                typed: inputs.typed.as_ref().map(|(execution, position, command)| {
                    (execution.as_str().to_owned(), position.0, command.0)
                }),
                ready: inputs
                    .ready
                    .as_ref()
                    .map(|(execution, position)| (execution.as_str().to_owned(), position.0)),
                turn_end: inputs
                    .turn_end
                    .as_ref()
                    .map(|(execution, position)| (execution.as_str().to_owned(), position.0)),
                command_completed,
            },
            accepted_at,
            last_effect: view.last_effect.map(|position| position.0),
            last_progress_at_ms: view.last_progress_at_ms,
        }
    }

    /// Rebuild the live view from the DTO. Identifier validation runs again
    /// (the bytes are untrusted cache data); runtime-only state takes its
    /// cold-start defaults. The field-by-field reconstruction is one
    /// cohesive inverse projection.
    #[allow(clippy::too_many_lines)]
    fn into_view(self) -> Result<SessionView, FoldSnapshotError> {
        let parse_execution = |raw: &str| {
            ExecutionId::new(raw).map_err(|error| FoldSnapshotError::Body(error.to_string()))
        };
        let parse_workspace = |raw: &str| {
            WorkspaceId::new(raw).map_err(|error| FoldSnapshotError::Body(error.to_string()))
        };
        let agent_id = self.agent_id;
        let mut unfinished = HashSet::new();
        for command in self.unfinished {
            unfinished.insert(CommandId(command));
        }
        let seen_claude_events: HashSet<String> = self.seen_claude_events.into_iter().collect();
        let natives: HashSet<String> = self.natives.into_iter().collect();
        let mut steps = HashMap::new();
        for (command, state) in self.steps {
            let mounted = match state.mounted {
                Some(raw) => Some(parse_workspace(&raw)?),
                None => None,
            };
            steps.insert(
                CommandId(command),
                Steps {
                    mounted,
                    mounts: state.mounts,
                    released: state.released,
                    started: state.started,
                    typing: TypingStep::from_parts(
                        state.typing_at.map(GlobalPosition),
                        state.typed,
                    ),
                    press: state.press.into(),
                },
            );
        }
        let mut accepted_at: HashMap<CommandId, GlobalPosition> = HashMap::new();
        for (command, position) in self.accepted_at {
            accepted_at.insert(CommandId(command), GlobalPosition(position));
        }
        let mut waiting = BTreeMap::new();
        for (command, execution) in self.inputs.waiting {
            let execution = match execution {
                Some(raw) => Some(parse_execution(&raw)?),
                None => None,
            };
            waiting.insert(CommandId(command), execution);
        }
        let mut ended = HashMap::new();
        for (execution, cause) in self.inputs.ended {
            ended.insert(parse_execution(&execution)?, cause);
        }
        let typed = match self.inputs.typed {
            Some((execution, position, command)) => Some((
                parse_execution(&execution)?,
                GlobalPosition(position),
                CommandId(command),
            )),
            None => None,
        };
        let ready = match self.inputs.ready {
            Some((execution, position)) => {
                Some((parse_execution(&execution)?, GlobalPosition(position)))
            }
            None => None,
        };
        let turn_end = match self.inputs.turn_end {
            Some((execution, position)) => {
                Some((parse_execution(&execution)?, GlobalPosition(position)))
            }
            None => None,
        };
        let mut command_completed = HashMap::new();
        for (command, execution) in self.inputs.command_completed {
            let execution = match execution {
                Some(raw) => Some(parse_execution(&raw)?),
                None => None,
            };
            command_completed.insert(CommandId(command), execution);
        }
        let recorded_head = match self.recorded_head {
            Some((commit, position)) => Some((
                CommitId::new(commit).map_err(|e| FoldSnapshotError::Body(e.to_string()))?,
                GlobalPosition(position),
            )),
            None => None,
        };
        let latest = match self.latest {
            Some((execution, position, ended)) => Some((
                parse_execution(&execution)?,
                GlobalPosition(position),
                ended,
            )),
            None => None,
        };
        let last_message = match self.last_message {
            Some((execution, position)) => {
                Some((parse_execution(&execution)?, GlobalPosition(position)))
            }
            None => None,
        };
        let active = match self.active {
            Some(state) => Some(state.into_active(&self.engine)?),
            None => None,
        };
        Ok(SessionView {
            agent_id,
            unfinished,
            native: self.native,
            seen_claude_events,
            natives,
            transcript_read: self.transcript_read,
            model: self.model,
            engine: self.engine,
            model_label: self.model_label,
            active,
            recorded_head,
            latest,
            steps,
            last_message,
            inputs: Inputs {
                waiting,
                ended,
                typed,
                ready,
                turn_end,
                command_completed,
            },
            accepted_at,
            last_effect: self.last_effect.map(GlobalPosition),
            last_progress_at_ms: self.last_progress_at_ms,
        })
    }
}

impl ActiveFoldState {
    fn from_active(active: &Active) -> Self {
        Self {
            execution_id: active.execution_id.as_str().to_owned(),
            workspace: active.workspace.as_str().to_owned(),
            checkpoint: active.checkpoint,
            reported_end: active.reported_end,
            unmounting: active.unmounting,
            started_at: active.started_at,
            binding: match &active.follow.binding {
                Binding::Unbound => BindingFold::Unbound {},
                Binding::Bound(native) => BindingFold::Bound {
                    native: native.clone(),
                },
            },
            screen: active.follow.screen,
            keyed_seq: active.follow.keyed_seq,
            end_failures: active.follow.end_failures,
            offset: active.follow.offset,
        }
    }

    fn into_active(self, engine: &str) -> Result<Active, FoldSnapshotError> {
        let execution_id = ExecutionId::new(&self.execution_id)
            .map_err(|error| FoldSnapshotError::Body(error.to_string()))?;
        let workspace = WorkspaceId::new(&self.workspace)
            .map_err(|error| FoldSnapshotError::Body(error.to_string()))?;
        let binding = match self.binding {
            BindingFold::Unbound {} => Binding::Unbound,
            BindingFold::Bound { native } => Binding::Bound(native),
        };
        Ok(Active {
            execution_id,
            workspace,
            // Re-derived from the session's engine, exactly as
            // `Active::started` does when the execution.started record folds.
            driver: driver_or_default(engine),
            checkpoint: self.checkpoint,
            reported_end: self.reported_end,
            unmounting: self.unmounting,
            follow: Follow {
                watch: Watching::default(),
                unread_since: None,
                capture_retry: CaptureRetry::Idle,
                settling: None,
                last_capture: None,
                due_at: None,
                offset: self.offset,
                cursor: LineCursor::default(),
                tail: Vec::new(),
                screen: self.screen,
                seen: None,
                first_seen: None,
                binding,
                scanned_at: None,
                keyed_seq: self.keyed_seq,
                warned: false,
                exit_warned: false,
                end_failures: self.end_failures,
                end_tried_at: None,
                kill_failed_at: None,
                end_error: None,
                killing: None,
                stale: None,
                commit_failed: None,
                version: None,
                evidence: None,
                archiving: Archiving::default(),
            },
            started_at: self.started_at,
            preexisting_natives: HashSet::new(),
        })
    }
}

/// Encode `state` for `session` folded through `last_event_id` into the
/// envelope bytes the store persists.
fn encode_envelope(state: &SessionFoldState, session: &str, last_event_id: u64) -> Vec<u8> {
    let body = serde_json::to_vec(state).expect("the fold state serializes: no floats");
    let digest = sha256_hex(&body);
    let mut bytes = format!(
        "{HEADER_PREFIX}{FOLD_SNAPSHOT_VERSION} {session} {last_event_id} sha256:{digest}\n"
    )
    .into_bytes();
    bytes.extend_from_slice(&body);
    bytes
}

/// A decoded snapshot envelope.
#[derive(Debug)]
struct DecodedSnapshot {
    /// The watermark the fold reached.
    last_event_id: u64,
    /// The restored fold state.
    state: SessionFoldState,
}

/// Parse and verify an envelope loaded for `expected_session`.
fn decode_envelope(
    bytes: &[u8],
    expected_session: &str,
) -> Result<DecodedSnapshot, FoldSnapshotError> {
    let newline = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(FoldSnapshotError::BadHeader)?;
    let header =
        std::str::from_utf8(&bytes[..newline]).map_err(|_| FoldSnapshotError::BadHeader)?;
    let body = &bytes[newline + 1..];
    let fields: Vec<&str> = header
        .strip_prefix(HEADER_PREFIX)
        .ok_or(FoldSnapshotError::BadHeader)?
        .split(' ')
        .collect();
    let [version, session, last_event_id, digest] = fields.as_slice() else {
        return Err(FoldSnapshotError::BadHeader);
    };
    let version: u32 = version.parse().map_err(|_| FoldSnapshotError::BadHeader)?;
    if version != FOLD_SNAPSHOT_VERSION {
        return Err(FoldSnapshotError::Version {
            found: version,
            expected: FOLD_SNAPSHOT_VERSION,
        });
    }
    if *session != expected_session {
        return Err(FoldSnapshotError::WrongSession {
            expected: expected_session.to_owned(),
            actual: (*session).to_owned(),
        });
    }
    let last_event_id: u64 = last_event_id
        .parse()
        .map_err(|_| FoldSnapshotError::BadHeader)?;
    let expected_digest = digest
        .strip_prefix("sha256:")
        .ok_or(FoldSnapshotError::BadHeader)?;
    if expected_digest != sha256_hex(body) {
        return Err(FoldSnapshotError::DigestMismatch);
    }
    let state: SessionFoldState =
        serde_json::from_slice(body).map_err(|error| FoldSnapshotError::Body(error.to_string()))?;
    Ok(DecodedSnapshot {
        last_event_id,
        state,
    })
}

impl Bridge {
    /// Persist per-session fold snapshots to `store` on every cold start and
    /// periodically while the loop runs. Without a store the Bridge folds
    /// exactly as before (all tests and embedders).
    #[must_use]
    pub fn with_fold_snapshot_store(mut self, store: Arc<dyn SessionFoldSnapshotStore>) -> Self {
        self.fold_snapshots = Some(store);
        self
    }

    /// Override the periodic snapshot flush interval (tests and the
    /// `SPAWN_FOLD_SNAPSHOT_FLUSH_MS` wiring).
    #[must_use]
    pub fn with_fold_snapshot_flush_interval(mut self, interval: Duration) -> Self {
        self.fold_flush_interval = interval;
        self
    }

    /// Load every stored snapshot and restore its session view. Invalid rows
    /// are set aside (the recovery folds those sessions from event 0 and
    /// the end-of-recovery flush heals the row); a store read failure
    /// propagates, since the log read that follows would fail the same way.
    pub(super) fn restore_fold_snapshots(&mut self) -> Result<(), StoreError> {
        let Some(store) = self.fold_snapshots.clone() else {
            return Ok(());
        };
        let rows = store.load_fold_snapshots()?;
        for row in rows {
            if row.fold_version != FOLD_SNAPSHOT_VERSION {
                eprintln!(
                    "spawn: fold snapshot for {} refused: version {} (this build {}); \
                     folding the session from event 0",
                    row.session_id, row.fold_version, FOLD_SNAPSHOT_VERSION
                );
                continue;
            }
            let decoded = decode_envelope(&row.payload, &row.session_id).and_then(|decoded| {
                if decoded.last_event_id != row.last_event_id {
                    return Err(FoldSnapshotError::BadHeader);
                }
                decoded.state.into_view()
            });
            let view = match decoded {
                Ok(view) => view,
                Err(error) => {
                    eprintln!(
                        "spawn: fold snapshot for {} refused: {error}; folding the session \
                         from event 0 and refreshing the snapshot",
                        row.session_id
                    );
                    // Replay may end at exactly the damaged row's watermark.
                    if let Err(error) = store.discard_corrupt_fold_snapshot(&row) {
                        eprintln!("spawn: cannot discard damaged snapshot: {error}");
                    }
                    continue;
                }
            };
            let session = match SessionId::new(row.session_id.as_str()) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!(
                        "spawn: fold snapshot for {} refused: {error}; full replay",
                        row.session_id
                    );
                    continue;
                }
            };
            // The recovery flush only needs to send sessions with a tail.
            let watermark = row.last_event_id;
            self.fold_flushed_watermark
                .insert(session.clone(), watermark);
            self.sessions.insert(session.clone(), view);
            self.fold_watermarks.insert(session.clone(), watermark);
            self.session_watermark.insert(session, watermark);
        }
        Ok(())
    }

    /// Whether a record was already folded into a restored snapshot for its
    /// session (`id <= the snapshot watermark`). Such records skip the
    /// Bridge fold; the Observer still receives every batch through the
    /// recovery's `beside` reader.
    pub(super) fn fold_snapshot_covers(&self, record: &crate::event::EventRecord) -> bool {
        self.fold_watermarks
            .get(&record.event.session_id)
            .is_some_and(|watermark| record.position.0 <= *watermark)
    }

    /// Remember the greatest event id folded for a session in this process.
    pub(super) fn note_session_watermark(&mut self, record: &crate::event::EventRecord) {
        let session = record.event.session_id.clone();
        self.session_watermark
            .entry(session)
            .and_modify(|watermark| *watermark = (*watermark).max(record.position.0))
            .or_insert(record.position.0);
    }

    /// Encode and upsert every session whose watermark moved since the last
    /// flush. `periodic` applies the throttle interval (the resident loop);
    /// the recovery and one-shot tick call with `periodic = false` to flush
    /// dirty sessions immediately. Save failures are returned to the caller,
    /// which logs them: a snapshot is a cache and a failed write only costs
    /// the next start's shortcut.
    pub(super) fn flush_fold_snapshots(&mut self, periodic: bool) -> Result<usize, StoreError> {
        let Some(store) = self.fold_snapshots.clone() else {
            return Ok(0);
        };
        let now = self.clock.now().0;
        if periodic {
            let interval_ms =
                u64::try_from(self.fold_flush_interval.as_millis()).unwrap_or(u64::MAX);
            let elapsed = u64::try_from(now.saturating_sub(self.fold_last_flush_ms)).unwrap_or(0);
            if elapsed < interval_ms {
                return Ok(0);
            }
        }
        self.fold_last_flush_ms = now;

        let pending: Vec<(SessionId, u64)> = self
            .sessions
            .keys()
            .map(|session| {
                let watermark = self.session_watermark.get(session).copied().unwrap_or(0);
                (session.clone(), watermark)
            })
            .collect();
        let mut written = 0;
        for (session, watermark) in pending {
            if self
                .fold_flushed_watermark
                .get(&session)
                .is_some_and(|flushed| *flushed >= watermark)
            {
                continue;
            }
            let Some(view) = self.sessions.get(&session) else {
                continue;
            };
            let state = SessionFoldState::from_view(view);
            let payload = encode_envelope(&state, session.as_str(), watermark);
            store.upsert_fold_snapshot(&FoldSnapshotRow {
                session_id: session.as_str().to_owned(),
                fold_version: FOLD_SNAPSHOT_VERSION,
                last_event_id: watermark,
                payload,
            })?;
            self.fold_flushed_watermark.insert(session, watermark);
            written += 1;
        }
        Ok(written)
    }

    /// A deterministic fingerprint of every session's fold state as the
    /// snapshot codec encodes it: two recoveries over the same log — one
    /// from event 0, one from a snapshot plus its tail — must agree. Used by
    /// the equivalence tests and available to diagnostics.
    pub fn fold_fingerprint(&self) -> String {
        let mut entries: Vec<(String, Vec<u8>)> = self
            .sessions
            .iter()
            .map(|(session, view)| {
                let state = SessionFoldState::from_view(view);
                let body = serde_json::to_vec(&state).expect("fold state serializes");
                (session.as_str().to_owned(), body)
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut canonical = Vec::new();
        for (session, body) in &entries {
            canonical.extend_from_slice(&(session.len() as u64).to_le_bytes());
            canonical.extend_from_slice(session.as_bytes());
            canonical.extend_from_slice(&(body.len() as u64).to_le_bytes());
            canonical.extend_from_slice(body);
        }
        sha256_hex(&canonical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventKind, NewEvent, Source};

    fn sample_view() -> SessionView {
        let event = NewEvent {
            agent_id: AgentId::new("agent_codec").expect("agent"),
            session_id: SessionId::new("session_codec").expect("session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: None,
            kind: EventKind::CommandAccepted {
                command_id: CommandId(7),
            },
        };
        SessionView::from_event(&event)
    }

    #[test]
    fn envelope_round_trips_the_fold_state_and_watermark() {
        let view = sample_view();
        let state = SessionFoldState::from_view(&view);
        let bytes = encode_envelope(&state, "session_codec", 42);
        let decoded = decode_envelope(&bytes, "session_codec").expect("decode");
        assert_eq!(decoded.last_event_id, 42);
        let restored = decoded.state.into_view().expect("restore");
        // `from_event` builds the empty view the first event creates; the
        // event's fold effects are covered by the Bridge equivalence tests.
        assert_eq!(restored.agent_id, view.agent_id);
        assert_eq!(restored.engine, view.engine);
        assert!(restored.unfinished.is_empty());
        assert!(restored.active.is_none());
    }

    #[test]
    fn a_foreign_session_is_refused() {
        let view = sample_view();
        let bytes = encode_envelope(&SessionFoldState::from_view(&view), "session_codec", 1);
        let error = decode_envelope(&bytes, "session_other").unwrap_err();
        assert!(matches!(error, FoldSnapshotError::WrongSession { .. }));
    }

    #[test]
    fn a_future_version_is_refused() {
        let blob = b"spawn-session-fold-snapshot 99 session_codec 1 sha256:00\n{}";
        let error = decode_envelope(blob, "session_codec").unwrap_err();
        assert!(matches!(
            error,
            FoldSnapshotError::Version {
                found: 99,
                expected: FOLD_SNAPSHOT_VERSION
            }
        ));
    }

    #[test]
    fn a_bad_header_and_a_damaged_body_are_refused() {
        assert!(matches!(
            decode_envelope(b"not a snapshot\n{}", "s"),
            Err(FoldSnapshotError::BadHeader)
        ));
        // A well-formed header whose digest does not match the body.
        let bad_digest =
            b"spawn-session-fold-snapshot 1 session_codec 1 sha256:0000000000000000000000000000000000000000000000000000000000000000\n{}";
        assert!(matches!(
            decode_envelope(bad_digest, "session_codec"),
            Err(FoldSnapshotError::DigestMismatch)
        ));
        // A valid envelope with one body byte flipped after encoding.
        let view = sample_view();
        let mut bytes = encode_envelope(&SessionFoldState::from_view(&view), "session_codec", 3);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(matches!(
            decode_envelope(&bytes, "session_codec"),
            Err(FoldSnapshotError::DigestMismatch | FoldSnapshotError::Body(_))
        ));
    }
}
